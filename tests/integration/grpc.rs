//! The gRPC services, called with the clients generated from `proto/`.

/// Shown as ignored, so it can be seen that these tests were left out.
#[cfg(grpc_disabled)]
#[test]
#[ignore = "gRPC is not in this build: install protoc"]
fn grpc_is_tested() {}

#[cfg(not(grpc_disabled))]
mod command {
    use anttp::grpc::command_handler::command_proto::{
        CommandState, GetCommandRequest, GetCommandsRequest, GetQueuesRequest, QueueType, SortOrder, Stage,
    };
    use tonic::Code;
    use crate::common::grpc_command_client;
    use crate::server;

    #[tokio::test]
    async fn get_commands_takes_filters() {
        let mut client = grpc_command_client(server()).await;
        let list = client.get_commands(GetCommandsRequest::default()).await.unwrap().into_inner();
        assert_eq!((list.items.len(), list.total, list.limit, list.offset), (0, 0, 100, 0));

        let filters = GetCommandsRequest {
            limit: Some(5000),
            offset: 10,
            order: SortOrder::Asc.into(),
            state: vec![CommandState::Failed.into(), CommandState::Aborted.into()],
            stage: vec![Stage::CheckingPayment.into()],
            queue: vec![QueueType::Keyed.into()],
            updated_since: Some(3),
            ..Default::default()
        };
        let list = client.get_commands(filters).await.unwrap().into_inner();
        // a limit over the maximum is lowered to it
        assert_eq!((list.items.len(), list.total, list.limit, list.offset), (0, 0, 1000, 10));
    }

    #[tokio::test]
    async fn get_commands_refuses_unknown_values() {
        let mut client = grpc_command_client(server()).await;
        for value in [0, 99] {
            for filters in [
                GetCommandsRequest { state: vec![value], ..Default::default() },
                GetCommandsRequest { stage: vec![value], ..Default::default() },
                GetCommandsRequest { queue: vec![value], ..Default::default() },
            ] {
                assert_eq!(client.get_commands(filters.clone()).await.unwrap_err().code(), Code::InvalidArgument, "{:?}", filters);
            }
        }
    }

    #[tokio::test]
    async fn get_command_that_is_not_listed() {
        let mut client = grpc_command_client(server()).await;
        for (id, code) in [("1", Code::NotFound), ("abc", Code::InvalidArgument)] {
            let request = GetCommandRequest { id: id.to_string() };
            assert_eq!(client.get_command(request).await.unwrap_err().code(), code, "{}", id);
        }
    }

    #[tokio::test]
    async fn get_queues_lists_empty_queues() {
        let mut client = grpc_command_client(server()).await;
        let queues = client.get_queues(GetQueuesRequest {}).await.unwrap().into_inner().items;
        let types: Vec<_> = queues.iter().map(|queue| queue.r#type()).collect();
        assert_eq!(types, [QueueType::Bulk, QueueType::Keyed, QueueType::Keyed, QueueType::Keyed, QueueType::Unordered]);
        assert!(queues.iter().all(|queue| queue.capacity == 128 && queue.waiting == 0 && queue.current.is_empty()), "{:?}", queues);
    }
}

#[cfg(not(grpc_disabled))]
mod pointer {
    use anttp::grpc::pointer_handler::pointer_proto::{CreatePointerRequest, GetPointerRequest, Pointer, UpdatePointerRequest};
    use crate::common::{grpc_pointer_client, unique_name};
    use crate::server;

    #[tokio::test]
    async fn pointers_take_an_optional_data_seed() {
        let mut client = grpc_pointer_client(server()).await;
        let name = unique_name("grpc-seed");
        let pointer = Some(Pointer { name: Some(name.clone()), content: "ab".repeat(32), ..Default::default() });
        let store_type = Some("memory".to_string());
        let mut addresses = vec![];
        for data_seed in [None, Some("My-Recipes".to_string())] {
            let created = client.create_pointer(CreatePointerRequest {
                pointer: pointer.clone(), store_type: store_type.clone(), data_seed: data_seed.clone(),
            }).await.unwrap().into_inner().pointer.unwrap();
            let updated = client.update_pointer(UpdatePointerRequest {
                address: name.clone(), pointer: pointer.clone(), store_type: store_type.clone(), data_seed: data_seed.clone(),
            }).await.unwrap().into_inner().pointer.unwrap();
            let fetched = client.get_pointer(GetPointerRequest { address: name.clone(), data_seed })
                .await.unwrap().into_inner().pointer.unwrap();
            assert_eq!(updated.address, created.address);
            assert_eq!(fetched.address, created.address);
            addresses.push(created.address);
        }
        assert_ne!(addresses[0], addresses[1]);

        let personal = client.get_pointer(GetPointerRequest { address: name.clone(), data_seed: Some("personal".to_string()) })
            .await.unwrap().into_inner().pointer.unwrap();
        assert_eq!(personal.address, addresses[0]);

        // not a custom seed, which anyone could guess
        let spaced = GetPointerRequest { address: name.clone(), data_seed: Some("personal ".to_string()) };
        assert_eq!(client.get_pointer(spaced).await.unwrap_err().code(), tonic::Code::InvalidArgument);

        // another seed, so there is no pointer to update, or it can't be looked up if the network is offline
        let mistyped = UpdatePointerRequest { address: name, pointer, store_type, data_seed: Some("my-recipes".to_string()) };
        let code = client.update_pointer(mistyped).await.unwrap_err().code();
        assert!([tonic::Code::NotFound, tonic::Code::Unavailable].contains(&code), "unexpected code [{:?}]", code);
    }
}

#[cfg(not(grpc_disabled))]
mod pnr {
    use anttp::grpc::pnr_handler::pnr_proto::{
        CreatePnrRequest, GetPnrRecordRequest, GetPnrRequest, PnrRecord, PnrRecordType, PnrZone, UpdatePnrRecordRequest, UpdatePnrRequest,
    };
    use crate::common::{grpc_pnr_client, unique_name};
    use crate::server;

    #[tokio::test]
    async fn zones_take_an_optional_data_seed() {
        let mut client = grpc_pnr_client(server()).await;
        let store_type = Some("memory".to_string());
        for seed in [None, Some("my-recipes"), Some("personal")] {
            let data_seed = seed.map(str::to_string);
            let name = unique_name("grpc-pnr");
            let pnr_zone = Some(PnrZone { name: name.clone(), ..Default::default() });
            let record = PnrRecord { address: Some("ab".repeat(32)), ttl: 60, ..Default::default() };
            let created = client.create_pnr(CreatePnrRequest {
                pnr_zone: pnr_zone.clone(), store_type: store_type.clone(), is_immutable: false, data_seed: data_seed.clone(),
            }).await.unwrap().into_inner().pnr_zone.unwrap();
            client.update_pnr(UpdatePnrRequest {
                name: name.clone(), pnr_zone, store_type: store_type.clone(), data_seed: data_seed.clone(),
            }).await.unwrap();
            client.update_pnr_record(UpdatePnrRecordRequest {
                name: name.clone(), record: "www".to_string(), pnr_record: Some(record), store_type: store_type.clone(), data_seed: data_seed.clone(),
            }).await.unwrap();

            // the public namespace is the default
            let data_seed = data_seed.or(Some("resolver".to_string()));
            let fetched = client.get_pnr(GetPnrRequest { name, data_seed, ..Default::default() }).await.unwrap().into_inner().pnr_zone.unwrap();
            assert_eq!(fetched.resolver_address, created.resolver_address);
            assert_eq!(fetched.records.len(), 1);
            assert_eq!(created.resolver_address == created.personal_address, seed == Some("personal"));
        }

        let spaced = GetPnrRequest { name: "any".to_string(), data_seed: Some("personal ".to_string()), ..Default::default() };
        assert_eq!(client.get_pnr(spaced).await.unwrap_err().code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn text_records() {
        let mut client = grpc_pnr_client(server()).await;
        let name = unique_name("grpc-text");
        // over the 4 MiB that messages are limited to by default, but not once it is refused as a zone
        let record = |text: String| PnrRecord { text: Some(text), record_type: PnrRecordType::Txt.into(), ttl: 60, ..Default::default() };
        let create = |record: PnrRecord| CreatePnrRequest {
            pnr_zone: Some(PnrZone { name: name.clone(), records: [("".to_string(), record)].into(), ..Default::default() }),
            store_type: Some("memory".to_string()), ..Default::default()
        };
        let large = client.create_pnr(create(record("a".repeat(5 * 1024 * 1024)))).await.unwrap_err();
        assert_eq!(large.code(), tonic::Code::ResourceExhausted);
        assert!(large.message().contains("PNR zone"), "{}", large.message());

        client.create_pnr(create(record("hello".to_string()))).await.unwrap();
        let update = |record: PnrRecord| UpdatePnrRecordRequest {
            name: name.clone(), record: "empty".to_string(), pnr_record: Some(record), store_type: Some("memory".to_string()), data_seed: None,
        };
        client.update_pnr_record(update(record(String::new()))).await.unwrap();
        for (key, text) in [("", "hello"), ("empty", "")] {
            let request = GetPnrRecordRequest { name: name.clone(), record: key.to_string(), ..Default::default() };
            let fetched = client.get_pnr_record(request).await.unwrap().into_inner().pnr_record.unwrap();
            assert_eq!(fetched, record(text.to_string()));
        }
        let missing = GetPnrRecordRequest { name: name.clone(), record: "missing".to_string(), ..Default::default() };
        assert_eq!(client.get_pnr_record(missing).await.unwrap_err().code(), tonic::Code::NotFound);

        // 1 was the X type
        let address = Some("ab".repeat(32));
        for invalid in [
            PnrRecord { record_type: 1, address: address.clone(), ..Default::default() },
            PnrRecord { record_type: 99, address: address.clone(), ..Default::default() },
            PnrRecord { record_type: PnrRecordType::Txt.into(), ..Default::default() },
            PnrRecord { address, ..record("hello".to_string()) },
            PnrRecord::default(),
        ] {
            assert_eq!(client.update_pnr_record(update(invalid.clone())).await.unwrap_err().code(), tonic::Code::InvalidArgument, "{:?}", invalid);
        }
    }

    #[tokio::test]
    async fn id_records() {
        let mut client = grpc_pnr_client(server()).await;
        let (d0, _) = crate::identity::identity_of_its_own(&crate::api()).await;
        let record = PnrRecord { address: Some(d0.clone()), record_type: PnrRecordType::Id.into(), ttl: 60, ..Default::default() };
        let create = |name: &str, is_immutable: bool| CreatePnrRequest {
            pnr_zone: Some(PnrZone { name: name.to_string(), records: [("".to_string(), record.clone())].into(), ..Default::default() }),
            store_type: Some("memory".to_string()), is_immutable, ..Default::default()
        };
        let mutable = client.create_pnr(create(&unique_name("grpc-id"), false)).await.unwrap_err();
        assert_eq!(mutable.code(), tonic::Code::InvalidArgument);

        let name = unique_name("grpc-id");
        client.create_pnr(create(&name, true)).await.unwrap();
        let request = GetPnrRecordRequest { name: name.clone(), record: String::new(), store_type: Some("memory".to_string()), ..Default::default() };
        let fetched = client.get_pnr_record(request).await.unwrap().into_inner();
        assert_eq!(fetched.pnr_record.unwrap(), record);
        let identity = fetched.identity.unwrap();
        assert_eq!((identity.identity.as_ref(), identity.head.as_ref(), identity.key_status.as_str()), (Some(&d0), Some(&d0), "current"));
    }

    #[tokio::test]
    async fn zones_can_be_signed() {
        // a key has one identity document, so this has a server of its own
        let server = crate::identity::server_with_own_key("grpc-pnr-signed");
        let identity = crate::identity::create_identity(&crate::common::Api::new(&server, "memory")).await;
        let document = identity["document"].as_str().unwrap().to_string();
        let mut client = grpc_pnr_client(&server).await;
        let name = unique_name("grpc-signed");
        let record = PnrRecord { text: Some("hello".to_string()), record_type: PnrRecordType::Txt.into(), ttl: 60, ..Default::default() };
        let pnr_zone = PnrZone { name: name.clone(), records: [("".to_string(), record)].into(), is_signed: Some(true), ..Default::default() };
        let created = client.create_pnr(CreatePnrRequest {
            pnr_zone: Some(pnr_zone), store_type: Some("memory".to_string()), ..Default::default()
        }).await.unwrap().into_inner().pnr_zone.unwrap();
        assert_eq!((created.is_signed, created.version), (Some(true), Some(0)));
        assert_eq!(created.signature.unwrap().document, document);

        for (signer, verified) in [(document.clone(), "true"), ("declared".to_string(), "true"), ("ab".repeat(32), "false")] {
            let request = GetPnrRequest { name: name.clone(), signer_public_key: Some(signer.clone()), store_type: Some("memory".to_string()), ..Default::default() };
            let fetched = client.get_pnr(request).await.unwrap().into_inner().pnr_zone.unwrap();
            let signature = fetched.signature.unwrap();
            assert_eq!((fetched.is_signed, signature.verified.as_deref(), signature.key_status.as_deref()), (Some(true), Some(verified), Some("current")), "{}", signer);

            let request = GetPnrRecordRequest { name: name.clone(), signer_public_key: Some(signer), store_type: Some("memory".to_string()), ..Default::default() };
            let record = client.get_pnr_record(request).await.unwrap().into_inner();
            assert_eq!((record.is_signed, record.signature), (true, Some(signature)));
        }
    }
}


#[cfg(not(grpc_disabled))]
mod crypto {
    use anttp::grpc::crypto_handler::crypto_proto::{Crypto, CryptoRequest, GetPublicKeyRequest};
    use crate::common::grpc_crypto_client;
    use crate::server;

    #[tokio::test]
    async fn sign_then_verify() {
        let mut client = grpc_crypto_client(server()).await;
        let public_key = client.get_public_key(GetPublicKeyRequest {}).await.unwrap().into_inner().public_key;

        let data = Crypto { data: "68656c6c6f20776f726c64".to_string(), ..Default::default() };
        let signed = client.sign(CryptoRequest { public_key: None, crypto: vec![data], store_type: None }).await.unwrap().into_inner().crypto;
        let unverified = Crypto { verified: false, ..signed[0].clone() };
        let request = CryptoRequest { public_key: Some(public_key), crypto: vec![unverified], store_type: None };
        let verified = client.verify(request).await.unwrap().into_inner().crypto;
        assert!(verified[0].verified);
        assert_eq!(verified[0].key_status, None);
    }
}

#[cfg(not(grpc_disabled))]
mod identity {
    use anttp::grpc::crypto_handler::crypto_proto::{Crypto, CryptoRequest};
    use anttp::grpc::identity_handler::identity_proto::{CreateIdentityRequest, GetAppIdentityRequest, ResolveIdentityRequest, RotateIdentityRequest};
    use tonic::Code;
    use crate::common::{grpc_crypto_client, grpc_identity_client, unique_name};
    use crate::server;

    fn memory() -> Option<String> {
        Some("memory".to_string())
    }

    #[tokio::test]
    async fn create_resolve_and_verify() {
        let server = crate::identity::server_with_own_key("identity-create-grpc");
        let mut client = grpc_identity_client(&server).await;
        let request = CreateIdentityRequest { next_seed: Some(unique_name("next-seed")), store_type: memory(), ..Default::default() };
        let created = client.create_identity(request).await.unwrap().into_inner();
        assert_eq!(created.identity.as_ref(), Some(&created.document));

        let request = ResolveIdentityRequest { address: created.document.clone(), store_type: memory() };
        let resolved = client.resolve_identity(request).await.unwrap().into_inner();
        assert_eq!((resolved.key_status.as_str(), resolved.valid), ("current", true));

        let mut crypto = grpc_crypto_client(&server).await;
        let data = Crypto { data: "68656c6c6f20776f726c64".to_string(), ..Default::default() };
        let signed = crypto.sign(CryptoRequest { public_key: None, crypto: vec![data], store_type: None }).await.unwrap().into_inner().crypto;
        let request = CryptoRequest { public_key: Some(created.document.clone()), crypto: vec![Crypto { verified: false, ..signed[0].clone() }], store_type: memory() };
        let verified = crypto.verify(request).await.unwrap().into_inner().crypto;
        assert!(verified[0].verified && !verified[0].pending);
        assert_eq!((verified[0].key_status.as_deref(), verified[0].identity.as_ref()), (Some("current"), Some(&created.document)));

        // the app key is not the next key of the identity it created
        let request = RotateIdentityRequest { address: created.document.clone(), next_seed: Some(unique_name("next-seed")), store_type: memory(), ..Default::default() };
        assert_eq!(client.rotate_identity(request).await.unwrap_err().code(), Code::PermissionDenied);

        let app_identity = client.get_app_identity(GetAppIdentityRequest { store_type: memory() }).await.unwrap().into_inner();
        assert_eq!(app_identity.document, created.document);
        let again = CreateIdentityRequest { next_seed: Some(unique_name("next-seed")), store_type: memory(), ..Default::default() };
        assert_eq!(client.create_identity(again).await.unwrap_err().code(), Code::AlreadyExists);
    }

    #[tokio::test]
    async fn refused_requests() {
        let mut client = grpc_identity_client(server()).await;
        assert_eq!(client.create_identity(CreateIdentityRequest::default()).await.unwrap_err().code(), Code::InvalidArgument);
        let request = ResolveIdentityRequest { address: "not an address".to_string(), store_type: None };
        assert_eq!(client.resolve_identity(request).await.unwrap_err().code(), Code::InvalidArgument);
        assert_eq!(client.get_app_identity(GetAppIdentityRequest { store_type: memory() }).await.unwrap_err().code(), Code::NotFound);
    }

    #[tokio::test]
    async fn rotate() {
        let server = crate::identity::server_with_own_key("identity-rotate-grpc");
        let (d0, _) = crate::identity::identity_rotating_to_app_key(&crate::common::Api::new(&server, "memory")).await;
        let mut client = grpc_identity_client(&server).await;

        let claims = std::collections::HashMap::from([("nickname".to_string(), "rotated".to_string())]);
        let request = RotateIdentityRequest { address: d0.clone(), next_seed: Some(unique_name("next-seed")), claims: claims.clone(),
            compromised: vec![d0.clone()], store_type: memory(), ..Default::default() };
        let rotated = client.rotate_identity(request).await.unwrap().into_inner();
        assert_eq!((rotated.previous.as_ref(), rotated.chain.len(), rotated.claims), (Some(&d0), 2, claims));

        let resolved = client.resolve_identity(ResolveIdentityRequest { address: d0, store_type: memory() }).await.unwrap().into_inner();
        assert_eq!((resolved.key_status.as_str(), resolved.head), ("compromised", Some(rotated.document)));
    }
}

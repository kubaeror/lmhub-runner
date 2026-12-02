//! S3 prefix guard and in-memory round-trip tests.
//!
//! No live network: production clients only get guard tests that fail before
//! any request, while storage behavior is exercised through the fake.

use lmhub_arena::config::{ArenaConfig, SecretString};
use lmhub_arena::s3::{ArenaStore, ArenaStores, MemoryStore, S3Settings, S3Store, StoreError};
use std::collections::BTreeMap;

const RUN: &str = "website_2026-12-01T12-00-00-000Z";
const KEY_RESULT: &str = "arena/website_2026-12-01T12-00-00-000Z/openai/gpt-5.5/result.json";
const KEY_SOURCE: &str = "arena/website_2026-12-01T12-00-00-000Z/openai/gpt-5.5/source.tar.gz";
const KEY_PREVIEW: &str = "arena/website_2026-12-01T12-00-00-000Z/openai/gpt-5.5/preview.tar.gz";

#[tokio::test]
async fn public_store_rejects_non_arena_keys() {
    let stores = ArenaStores::in_memory();
    let public = &stores.public;
    let err = public
        .put(
            "catalog/catalog.json",
            b"{}".to_vec(),
            Some("application/json"),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::InvalidKey { .. }));
    assert!(public.get("catalog/catalog.json").await.is_err());
    assert!(public.delete("catalog/catalog.json").await.is_err());
    assert!(public.list_prefix("catalog/").await.is_err());

    // The public store still accepts its own namespace.
    public
        .put(KEY_RESULT, b"{}".to_vec(), Some("application/json"))
        .await
        .unwrap();
    assert_eq!(public.get(KEY_RESULT).await.unwrap(), Some(b"{}".to_vec()));
}

#[tokio::test]
async fn private_and_preview_stores_round_trip_their_keys() {
    let stores = ArenaStores::in_memory();
    stores
        .private
        .put(KEY_SOURCE, b"tar-bytes".to_vec(), Some("application/gzip"))
        .await
        .unwrap();
    stores
        .private
        .put(
            &format!("arena/{RUN}/openai/gpt-5.5/statistics.json"),
            b"{\"schemaVersion\":2}".to_vec(),
            Some("application/json"),
        )
        .await
        .unwrap();
    stores
        .preview
        .put(
            KEY_PREVIEW,
            b"preview-tar".to_vec(),
            Some("application/gzip"),
        )
        .await
        .unwrap();
    stores
        .preview
        .put(
            &format!("arena/{RUN}/openai/gpt-5.5/preview.json"),
            b"{}".to_vec(),
            Some("application/json"),
        )
        .await
        .unwrap();

    assert_eq!(
        stores.private.get(KEY_SOURCE).await.unwrap(),
        Some(b"tar-bytes".to_vec())
    );
    assert_eq!(
        stores.preview.get(KEY_PREVIEW).await.unwrap(),
        Some(b"preview-tar".to_vec())
    );
    assert_eq!(
        stores
            .private
            .list_prefix(&format!("arena/{RUN}/"))
            .await
            .unwrap(),
        vec![
            format!("arena/{RUN}/openai/gpt-5.5/source.tar.gz"),
            format!("arena/{RUN}/openai/gpt-5.5/statistics.json"),
        ]
    );
    assert_eq!(
        stores.preview.list_prefix("arena/").await.unwrap(),
        vec![
            format!("arena/{RUN}/openai/gpt-5.5/preview.json"),
            format!("arena/{RUN}/openai/gpt-5.5/preview.tar.gz"),
        ]
    );

    // All three stores enforce the same prefix contract.
    assert!(stores
        .private
        .put("source/archive.tar.gz", vec![], None)
        .await
        .is_err());
    assert!(stores
        .preview
        .put("preview/archive.tar.gz", vec![], None)
        .await
        .is_err());
}

#[tokio::test]
async fn memory_store_overwrites_and_deletes_idempotently() {
    let store = MemoryStore::new();
    store.put(KEY_RESULT, b"one".to_vec(), None).await.unwrap();
    store.put(KEY_RESULT, b"two".to_vec(), None).await.unwrap();
    assert_eq!(store.get(KEY_RESULT).await.unwrap(), Some(b"two".to_vec()));
    store.delete(KEY_RESULT).await.unwrap();
    store.delete(KEY_RESULT).await.unwrap();
    assert_eq!(store.get(KEY_RESULT).await.unwrap(), None);
}

#[tokio::test]
async fn production_client_rejects_bad_keys_before_any_request() {
    // Port 1 is never contacted: key validation runs first, which is exactly
    // the security property the guard must guarantee.
    let store = S3Store::from_settings(S3Settings {
        endpoint: Some("http://127.0.0.1:1".into()),
        region: "us-east-1".into(),
        bucket: "lmhub-cache".into(),
        access_key_id: Some("test-key".into()),
        secret_access_key: Some(SecretString::new("test-secret")),
        force_path_style: true,
    });
    let err = store
        .put("catalog/catalog.json", b"{}".to_vec(), None)
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::InvalidKey { .. }));
    assert!(store.list_prefix("catalog/").await.is_err());
}

#[test]
fn stores_can_be_built_from_typed_config_without_secrets() {
    // Missing credentials must not prevent construction (CLI/help/tests).
    let config = ArenaConfig::from_map(&BTreeMap::new());
    let stores = ArenaStores::from_config(&config);
    // Only construction is asserted; no request is made in tests.
    let _ = &stores.public;
    let _ = &stores.private;
    let _ = &stores.preview;
}

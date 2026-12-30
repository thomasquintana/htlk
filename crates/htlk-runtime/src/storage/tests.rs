use super::*;

#[cfg(feature = "s3")]
#[tokio::test]
async fn conditional_s3_provider() {
    use aws_sdk_s3::{
        Client, Config,
        config::{Credentials, Region},
    };
    let Ok(port) = std::env::var("HTLK_TEST_MINIO_PORT") else {
        return;
    };
    let port: u16 = port.parse().unwrap();
    let config = Config::builder()
        .behavior_version_latest()
        .force_path_style(true)
        .endpoint_url(format!("http://127.0.0.1:{port}"))
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new(
            "htlk-test",
            "htlk-disposable",
            None,
            None,
            "test",
        ))
        .build();
    let provider = S3Blobs::new(Client::from_conf(config), "htlk-conformance".into());
    conformance(Arc::new(provider)).await;
}

#[cfg(unix)]
#[tokio::test]
async fn durable_provider_reopens_and_cleans_abandoned_writes() {
    use std::{fs, os::unix::fs::symlink};
    let root = std::env::temp_dir().join(format!("htlk-blobs-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let files = Arc::new(FileBlobs::open(&root).await.unwrap());
    assert_eq!(files.durability(), Durability::Durable);
    conformance(files.clone()).await;
    let name = "X".repeat(128);
    let blobs = Blobs::new(&name, files, 10).unwrap();
    let digest = blobs.put(b"restart".to_vec()).await.unwrap();
    drop(blobs);
    let pending = root.join(".htlk-pending");
    fs::write(&pending, b"partial").unwrap();
    let reopened = Arc::new(FileBlobs::open(&root).await.unwrap());
    assert!(!pending.exists());
    let blobs = Blobs::new(&name, reopened.clone(), 10).unwrap();
    assert_eq!(blobs.get(digest, None).await.unwrap(), b"restart");
    let link = root.join("n61");
    symlink(&root, &link).unwrap();
    assert!(FileBlobs::open(link).await.is_err());
    let invalid = Blobs::new("a", reopened, 10).unwrap();
    assert_eq!(invalid.put(vec![1]).await, Err(BlobError::Invalid));
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn ephemeral_provider() {
    let provider = Arc::new(MemoryBlobs::default());
    assert_eq!(provider.durability(), Durability::Ephemeral);
    conformance(provider).await;
}

async fn conformance(provider: Arc<dyn BlobProvider>) {
    for bad in [
        "",
        ".",
        "..",
        "../key",
        "a/b",
        "x\\z",
        "%00",
        "é",
        &"x".repeat(129),
    ] {
        assert!(matches!(
            Blobs::new(bad, provider.clone(), 10),
            Err(BlobError::Invalid)
        ));
    }
    assert!(Blobs::new("test", provider.clone(), 0).is_err());
    let first = Blobs::new("Test-1_a", provider.clone(), 3).unwrap();
    let second = Blobs::new("test-1_a", provider.clone(), 3).unwrap();
    let digest = hash_bytes(b"abc");
    let key = first.key(digest);
    assert_eq!(key.namespace(), "Test-1_a");
    assert_eq!(key.digest(), digest);
    assert_eq!(
        key.path(),
        "Test-1_a/objects/ba/ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(first.durability(), provider.durability());
    assert_eq!(first.limit(), 3);
    assert_eq!(first.put_stream(&b"abcd"[..]).await, Err(BlobError::Limit));
    assert_eq!(first.put(vec![0; 4]).await, Err(BlobError::Limit));
    assert_eq!(first.length(digest).await, Err(BlobError::Missing));
    assert_eq!(first.put_stream(&b"abc"[..]).await, Ok(digest));
    assert_eq!(first.put(b"abc".to_vec()).await, Ok(digest));
    assert_eq!(second.get(digest, None).await, Err(BlobError::Missing));
    assert_eq!(second.put(b"abc".to_vec()).await, Ok(digest));
    assert_eq!(first.length(digest).await, Ok(3));
    assert_eq!(first.get(digest, Some(4)).await, Err(BlobError::Limit));
    assert_eq!(first.get(digest, Some(2)).await, Err(BlobError::Limit));
    let small = Blobs::new(key.namespace(), provider.clone(), 2).unwrap();
    assert_eq!(small.length(digest).await, Err(BlobError::Limit));
    assert!(provider.create(&key, b"xyz".to_vec()).await.unwrap() == Creation::Existing);
    first.remove(digest).await.unwrap();
    first.remove(digest).await.unwrap();
    assert_eq!(first.get(digest, None).await, Err(BlobError::Missing));
    assert_eq!(second.get(digest, None).await.unwrap(), b"abc");
    second.remove(digest).await.unwrap();
    let empty = first.put(vec![]).await.unwrap();
    assert_eq!(first.get(empty, Some(1)).await, Err(BlobError::Corrupt));
    assert_eq!(first.get(empty, Some(0)).await, Ok(vec![]));
    first.remove(empty).await.unwrap();
    // Inject wrong bytes behind a valid key, including on duplicate upload.
    provider.create(&key, b"xyz".to_vec()).await.unwrap();
    assert_eq!(first.get(digest, None).await, Err(BlobError::Corrupt));
    assert_eq!(first.put(b"abc".to_vec()).await, Err(BlobError::Corrupt));
    first.remove(digest).await.unwrap();
}

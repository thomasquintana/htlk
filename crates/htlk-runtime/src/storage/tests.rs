use super::*;

#[tokio::test]
async fn ranges_follow_half_open_slice_semantics_including_end_of_object() {
    let blobs = Blobs::new("a", Arc::new(MemoryBlobs::default()), 8).unwrap();
    let id = blobs.put(b"abc".to_vec()).await.unwrap();
    for start in 0..=4 {
        for end in 0..=4 {
            let expected = b"abc"
                .get(start..end)
                .map(<[u8]>::to_vec)
                .ok_or(BlobError::Invalid);
            assert_eq!(blobs.range(id, 3, start..end).await, expected);
        }
    }
    assert_eq!(BlobError::Corrupt.to_string(), "object storage: Corrupt");
}

#[cfg(unix)]
#[tokio::test]
async fn final_component_symlinks_cannot_alias_a_valid_blob_in_another_namespace() {
    use std::{fs, os::unix::fs::symlink};
    let root = std::env::temp_dir().join(format!("htlk-alias-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let files = Arc::new(FileBlobs::open(&root).await.unwrap());
    let a = Blobs::new("a", files.clone(), 4).unwrap();
    let b = Blobs::new("b", files, 4).unwrap();
    let digest = a.put(b"abc".to_vec()).await.unwrap();
    b.put(b"abc".to_vec()).await.unwrap();
    b.remove(digest).await.unwrap();
    let name = digest.to_string();
    let tail = std::path::Path::new("o/ba").join(&name[7..]);
    symlink(root.join("n61").join(&tail), root.join("n62").join(&tail)).unwrap();
    assert_eq!(b.length(digest).await, Err(BlobError::Invalid));
    assert_eq!(b.get(digest, None).await, Err(BlobError::Invalid));
    assert_eq!(b.put(b"abc".to_vec()).await, Err(BlobError::Invalid));
    assert_eq!(b.remove(digest).await, Err(BlobError::Invalid));
    assert_eq!(a.get(digest, None).await.unwrap(), b"abc");
    // A previously synchronized shard is not permission to traverse a link.
    let shard = root.join("n61/o/ba");
    fs::rename(&shard, root.join("saved")).unwrap();
    symlink(root.join("saved"), &shard).unwrap();
    assert_eq!(a.put(b"abc".to_vec()).await, Err(BlobError::Invalid));
    assert_eq!(a.get(digest, None).await, Err(BlobError::Invalid));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(feature = "s3")]
#[tokio::test]
async fn pooled_s3_transfers_outlive_individual_worker_systems() {
    let Ok(port) = std::env::var("HTLK_TEST_MINIO_PORT") else {
        return;
    };
    let ns = format!("workers-{}", std::process::id());
    let blobs = Blobs::new(&ns, s3(port.parse().unwrap()), 128).unwrap();
    let process = async |n: u8| {
        let b = blobs.clone();
        tokio::task::spawn_blocking(move || {
            actix::System::new().block_on(async move {
                let id = b.put(vec![n; 128]).await.unwrap();
                assert_eq!(b.get(id, None).await.unwrap(), vec![n; 128]);
                id
            })
        })
        .await
        .unwrap()
    };
    for n in 0..12 {
        let (one, two) = tokio::join!(process(n), process(100 + n));
        assert_eq!(blobs.get(one, None).await.unwrap(), vec![n; 128]);
        assert_eq!(blobs.get(two, None).await.unwrap(), vec![100 + n; 128]);
        blobs.remove(one).await.unwrap();
        blobs.remove(two).await.unwrap();
    }
}

#[cfg(feature = "s3")]
#[tokio::test]
async fn conditional_s3_provider() {
    if let Ok(port) = std::env::var("HTLK_TEST_MINIO_PORT") {
        conformance(s3(port.parse().unwrap())).await;
    }
}

#[cfg(feature = "s3")]
pub(super) fn s3(port: u16) -> Arc<dyn BlobProvider> {
    use aws_sdk_s3::{
        Client, Config,
        config::{Credentials, Region},
    };
    let config = Config::builder()
        .behavior_version_latest()
        .request_checksum_calculation(aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired)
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
    Arc::new(provider)
}

#[cfg(unix)]
#[tokio::test]
async fn local_blob_handles_keep_the_lease_and_swapped_objects_cannot_reopen() {
    use crate::clock::SystemClock;
    use std::fs;
    let root = std::env::temp_dir().join(format!("htlk-swap-{}", getrandom::u64().unwrap()));
    fs::create_dir(&root).unwrap();
    let create = |name| {
        PortableStore::create_local(
            root.join(name),
            "ns",
            Arc::new(SystemClock),
            Default::default(),
        )
    };
    let open = || {
        PortableStore::open_local(
            root.join("a"),
            "ns",
            Arc::new(SystemClock),
            Default::default(),
        )
    };
    let blobs = create("a").await.unwrap().blobs().clone();
    assert!(open().await.is_err());
    drop(blobs);
    drop(open().await.unwrap());
    drop(create("b").await.unwrap());
    fs::rename(root.join("a/objects"), root.join("saved")).unwrap();
    fs::rename(root.join("b/objects"), root.join("a/objects")).unwrap();
    assert!(open().await.is_err());
    fs::rename(root.join("a/objects"), root.join("b/objects")).unwrap();
    fs::rename(root.join("saved"), root.join("a/objects")).unwrap();
    drop(open().await.unwrap());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn local_partition_never_initializes_a_missing_or_conflicting_half() {
    use crate::clock::SystemClock;
    use htlk_executable::cbor::Limits;
    use std::{fs, os::unix::fs::symlink};
    let root = std::env::temp_dir().join(format!("htlk-pair-{}", getrandom::u64().unwrap()));
    let open = |ns| PortableStore::open_local(&root, ns, Arc::new(SystemClock), Limits::default());
    let create = |ns, limits| PortableStore::create_local(&root, ns, Arc::new(SystemClock), limits);
    assert!(open("ns").await.is_err());
    assert!(create("../", Limits::default()).await.is_err());
    for n in [0, usize::MAX] {
        assert!(
            create(
                "ns",
                Limits {
                    max_document_bytes: n,
                    ..Default::default()
                }
            )
            .await
            .is_err()
        );
    }
    assert!(
        create(
            "ns",
            Limits {
                max_depth: 129,
                ..Default::default()
            }
        )
        .await
        .is_err()
    );
    assert!(!root.exists());
    let store = create("ns", Limits::default()).await.unwrap();
    let id = store.blobs().put(vec![2, 7]).await.unwrap();
    assert!(open("ns").await.is_err());
    drop(store);
    assert!(create("ns", Limits::default()).await.is_err());
    assert!(open("wrong").await.is_err());
    let link = root.with_extension("link");
    symlink(&root, &link).unwrap();
    assert!(
        PortableStore::open_local(&link, "ns", Arc::new(SystemClock), Limits::default())
            .await
            .is_err()
    );
    fs::remove_file(link).unwrap();
    let restored = open("ns").await.unwrap();
    assert_eq!(restored.blobs().get(id, None).await.unwrap(), [2, 7]);
    drop(restored);
    fs::rename(root.join("objects"), root.join("saved")).unwrap();
    assert!(open("ns").await.is_err());
    assert!(!root.join("objects").exists());
    fs::rename(root.join("saved"), root.join("objects")).unwrap();
    fs::remove_dir_all(root.join("authority")).unwrap();
    assert!(open("ns").await.is_err());
    assert!(!root.join("authority").exists());
    fs::remove_dir_all(root).unwrap();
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
    concurrent_clients(provider.clone()).await;
    candidate_pages(provider.clone()).await;
    validate_names(&provider);
    verify_objects(provider).await;
}

async fn candidate_pages(provider: Arc<dyn BlobProvider>) {
    let a = Blobs::new("Discovery", provider.clone(), 16).unwrap();
    let b = Blobs::new("discovery", provider, 16).unwrap();
    let other = b.put(vec![0]).await.unwrap();
    let mut ids = vec![];
    for n in 1..=5 {
        ids.push(a.put(vec![n]).await.unwrap());
    }
    ids.sort();
    assert_eq!(a.candidates(None, 0).await, Err(BlobError::Invalid));
    assert_eq!(a.candidates(None, 1001).await, Err(BlobError::Invalid));
    assert_eq!(a.candidates(None, 2).await.unwrap(), ids[..2]);
    a.remove(ids[1]).await.unwrap();
    assert_eq!(a.candidates(Some(ids[1]), 1000).await.unwrap(), ids[2..]);
    assert!(
        a.candidates(ids.last().copied(), 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(b.candidates(None, 1).await.unwrap(), [other]);
    for id in ids {
        a.remove(id).await.unwrap();
    }
    b.remove(other).await.unwrap();
}

#[test]
fn reject_untrusted_listing_continuations() {
    let client = Blobs::new("list", Arc::new(MemoryBlobs::default()), 1).unwrap();
    let [a, b, c, d] = [1, 2, 3, 4].map(|n| Digest::from_bytes([n; 32]));
    let page = BlobPage {
        lower: client.key(a),
        exclusive: true,
        limit: 2,
    };
    for ids in [&[a, b][..], &[b, b], &[c, b], &[b, c, d]] {
        assert_eq!(page.validate(ids), Err(BlobError::Corrupt));
    }
}

fn validate_names(provider: &Arc<dyn BlobProvider>) {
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
}

async fn verify_objects(provider: Arc<dyn BlobProvider>) {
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
    assert_eq!(first.range(digest, 3, 1..2).await, Err(BlobError::Corrupt));
    assert_eq!(first.put(b"abc".to_vec()).await, Err(BlobError::Corrupt));
    first.remove(digest).await.unwrap();
}

async fn concurrent_clients(provider: Arc<dyn BlobProvider>) {
    let client = || Blobs::new("race", provider.clone(), 65536).unwrap();
    let (a, b) = (client(), client());
    let bytes = vec![0x42; 65536];
    let digest = hash_bytes(&bytes);
    assert_eq!(b.range(digest, 1, 0..2).await, Err(BlobError::Invalid));
    let (x, y, read) = tokio::join!(
        a.put(bytes.clone()),
        b.put_stream(&bytes[..]),
        a.get(digest, None)
    );
    assert_eq!(x, Ok(digest));
    assert_eq!(y, Ok(digest));
    if read != Err(BlobError::Missing) {
        assert_eq!(read.unwrap(), bytes);
    }
    assert_eq!(
        b.range(digest, bytes.len(), 1..4).await.unwrap(),
        &bytes[1..4]
    );
    b.remove(digest).await.unwrap();
}

#[tokio::test]
async fn cancellation_before_eof_does_not_publish_a_prefix() {
    use tokio::io::AsyncWriteExt;
    let blobs = Blobs::new("cancel", Arc::new(MemoryBlobs::default()), 16).unwrap();
    let (mut tx, rx) = tokio::io::duplex(1);
    let writer = blobs.clone();
    let task = tokio::spawn(async move { writer.put_stream(rx).await });
    tx.write_all(b"ab").await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    for bytes in [b"a".as_slice(), b"ab"] {
        assert_eq!(
            blobs.get(hash_bytes(bytes), None).await,
            Err(BlobError::Missing)
        );
    }
}

#[cfg(feature = "s3")]
#[tokio::test]
async fn conditional_protocol_and_safe_errors() {
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let blobs = Blobs::new("wire", s3(listener.local_addr().unwrap().port()), 3).unwrap();
    let peer = tokio::spawn(async move {
        for (method, status) in [
            ("PUT", 200),
            ("PUT", 412),
            ("GET", 200),
            ("HEAD", 200),
            ("GET", 200),
            ("DELETE", 204),
            ("HEAD", 404),
            ("GET", 403),
            ("PUT", 403),
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            respond(socket, method, status).await;
        }
    });
    let digest = blobs.put(b"abc".to_vec()).await.unwrap();
    assert_eq!(blobs.put(b"abc".to_vec()).await, Ok(digest));
    assert_eq!(blobs.length(digest).await, Ok(3));
    assert_eq!(blobs.get(digest, Some(1)).await, Err(BlobError::Limit));
    blobs.remove(digest).await.unwrap();
    assert_eq!(blobs.length(digest).await, Err(BlobError::Missing));
    assert_eq!(blobs.get(digest, None).await, Err(BlobError::Unavailable));
    assert_eq!(
        blobs.put(b"abc".to_vec()).await,
        Err(BlobError::Unavailable)
    );
    peer.await.unwrap();
}

#[cfg(feature = "s3")]
async fn respond(mut socket: tokio::net::TcpStream, method: &str, status: u16) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut request = BufReader::new(&mut socket);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(request.read_line(&mut headers).await.unwrap(), 0);
    }
    assert!(headers.starts_with(&format!("{method} /htlk-conformance/wire/objects/ba/")));
    if method == "PUT" {
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("if-none-match: *\r\n")
        );
        let mut payload = [0; 3];
        request.read_exact(&mut payload).await.unwrap();
        assert_eq!(&payload, b"abc");
    }
    let len = if matches!(method, "GET" | "HEAD") && status == 200 {
        3
    } else {
        0
    };
    let body = if len == 3 && method == "GET" {
        "abc"
    } else {
        ""
    };
    let response = format!(
        "HTTP/1.1 {status} test\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}"
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

use super::*;
use htlk_executable::digest::hash_bytes;
use htlk_runtime::{
    identity::{RunId, ScopeInstanceId},
    store::*,
};
use std::{fs, path::PathBuf};

fn fresh() -> PathBuf {
    let root = std::env::temp_dir().join(format!("htlk-offline-{}", getrandom::u64().unwrap()));
    fs::create_dir(&root).unwrap();
    root
}

async fn populate(store: Store) {
    let run = RunId::new("id\0é".into(), &Limits::default()).unwrap();
    store
        .create_run(RunSeed {
            root_scope: ScopeInstanceId::root(&run, &Limits::default()).unwrap(),
            run_id: run.clone(),
            fingerprint: hash_bytes(b"graph"),
            actor: "host".into(),
            causation: "start".into(),
            timestamp_ms: 1,
        })
        .await
        .unwrap();
    let lease = store.acquire(&run, "owner".into(), 2, 100).await.unwrap();
    store
        .commit(
            &lease,
            Transition {
                context: TransitionContext {
                    command_id: "cmd".into(),
                    actor: "host".into(),
                    causation: "case".into(),
                    timestamp_ms: 3,
                },
                writes: vec![RecordWrite {
                    key: RecordKey {
                        family: RecordFamily::Invocation,
                        id: "node".into(),
                    },
                    expected_revision: None,
                    final_record: true,
                    payload: Value::Bytes(vec![0, 255]),
                }],
                next_status: None,
                root: None,
                expected_fingerprint: None,
            },
        )
        .await
        .unwrap();
    store.close().await.unwrap();
}

fn check_archive(source: source::Source, backend: &str, root: &Path) {
    let path = root.join("archive");
    let digest = export(source, backend, &path).unwrap();
    assert!(Archive::create(&path).is_err());
    let bytes = fs::read(&path).unwrap();
    assert_eq!(hash_bytes(&bytes), digest);
    let mut remaining = bytes.as_slice();
    let mut labels = Vec::new();
    while !remaining.is_empty() {
        let n = u32::from_be_bytes(remaining[..4].try_into().unwrap()) as usize;
        let Value::Array(frame) = cbor::decode(&remaining[4..4 + n], &Limits::default()).unwrap()
        else {
            panic!()
        };
        if frame[0] == text("runs") {
            let Value::Map(row) = &frame[1] else {
                panic!()
            };
            assert_eq!(source::id(row).unwrap(), "id\0é");
        }
        labels.push(frame[0].clone());
        remaining = &remaining[4 + n..];
    }
    assert_eq!(labels.iter().filter(|v| **v == text("outbox")).count(), 3);
    assert!(labels.contains(&text("runtime_identity")));
    assert!(
        labels.ends_with(
            &[
                "runs", "journal", "journal", "journal", "records", "commands", "end"
            ]
            .map(text)
        )
    );
}

#[test]
fn sqlite_export_preserves_original_and_requires_a_recognized_layout() {
    let root = fresh();
    let file = root.join("source");
    let path = file.to_str().unwrap();
    assert!(source::Source::open("sqlite", path).is_err());
    assert!(!file.exists());
    actix::System::new().block_on(async {
        populate(Store::open(&file, StoreConfig::default()).await.unwrap()).await;
    });
    let before = fs::read(&file).unwrap();
    check_archive(
        source::Source::open("sqlite", path).unwrap(),
        "sqlite",
        &root,
    );
    assert_eq!(fs::read(&file).unwrap(), before);
    rusqlite::Connection::open(&file)
        .unwrap()
        .pragma_update(None, "user_version", 19)
        .unwrap();
    assert!(source::Source::open("sqlite", path).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn postgres_export_preserves_opaque_identities_and_evidence() {
    let root = fresh();
    let url = std::env::var("HTLK_TEST_POSTGRES_URL").unwrap();
    let mut settings = PostgresConfig::new(&url);
    let schema = format!("offline_{}", getrandom::u64().unwrap());
    settings.schema = schema.clone();
    actix::System::new().block_on(async {
        let db = PostgresStore::initialize(settings, StoreConfig::default())
            .await
            .unwrap();
        populate(db.into()).await;
    });
    check_archive(
        source::Source::connect(&schema, &url).unwrap(),
        "postgres",
        &root,
    );
    let mut db = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    assert_eq!(
        db.query_one(&format!("SELECT count(*) FROM {schema}.journal"), &[])
            .unwrap()
            .get::<_, i64>(0),
        3
    );
    db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .unwrap();
    fs::remove_dir_all(root).unwrap();
}

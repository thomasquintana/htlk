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
    #[cfg(unix)]
    actix::System::new().block_on(async {
        let dest = root.join("converted");
        let pin = import::create(digest, &path, &dest).await.unwrap();
        assert!(import::create(digest, &path, &dest).await.is_err());
        assert_eq!(fs::read(dest.join("evidence")).unwrap(), bytes);
        assert_eq!(import::verify(pin, &dest).await.unwrap(), pin);
        assert!(import::verify(digest, &dest).await.is_err());
        fs::write(dest.join("evidence"), &bytes[..bytes.len() - 1]).unwrap();
        assert!(import::verify(pin, &dest).await.is_err());
        fs::write(dest.join("evidence"), &bytes).unwrap();
        fs::remove_dir_all(dest.join("objects")).unwrap();
        fs::create_dir(dest.join("objects")).unwrap();
        assert!(import::verify(pin, &dest).await.is_err());
    });
    assert!(
        labels.ends_with(
            &[
                "runs", "journal", "journal", "journal", "records", "commands", "end"
            ]
            .map(text)
        )
    );
}

#[cfg(unix)]
#[test]
fn a_correct_file_digest_cannot_authorize_divergent_projections() {
    let root = fresh();
    let file = root.join("source");
    actix::System::new().block_on(async {
        populate(Store::open(&file, StoreConfig::default()).await.unwrap()).await;
        let db = rusqlite::Connection::open(&file).unwrap();
        for (n, sql) in [
            "UPDATE record_heads SET revision=revision+1",
            "UPDATE commands SET request_digest='wrong'",
            "UPDATE runs SET fence=fence+1",
            "DELETE FROM journal WHERE sequence=2",
            "DELETE FROM inspection_headers WHERE sequence=3",
            "UPDATE checkpoint_payloads SET payload=x'00'",
        ]
        .iter()
        .enumerate()
        {
            let backup = root.join(format!("copy{n}"));
            db.execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
                .unwrap();
            let altered = rusqlite::Connection::open(&backup).unwrap();
            altered.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
            assert!(altered.execute(sql, []).unwrap() > 0);
            drop(altered);
            let input = root.join(format!("input{n}"));
            let dest = root.join(format!("import{n}"));
            if let Ok(source) = source::Source::open("sqlite", backup.to_str().unwrap()) {
                let pin = export(source, "sqlite", &input).unwrap();
                assert!(import::create(pin, &input, &dest).await.is_err(), "{sql}");
                assert!(!dest.join("root.cbor").exists());
            } else {
                assert_eq!(n, 3);
            }
        }
    });
    fs::remove_dir_all(root).unwrap();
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

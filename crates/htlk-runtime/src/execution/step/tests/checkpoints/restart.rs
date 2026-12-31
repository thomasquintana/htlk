//! Cross a real process boundary with only the private partition directory.
use super::*;
use crate::storage::{
    BlobError, BlobKey, BlobProvider, BlobSink, Blobs, Creation, Durability, Transfer,
    authority::ExecutionAuthority,
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

struct Interrupt {
    files: Arc<dyn BlobProvider>,
    fail: AtomicBool,
}

impl BlobProvider for Interrupt {
    fn durability(&self) -> Durability {
        self.files.durability()
    }

    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        self.files.create(key, bytes)
    }

    fn shares_log(&self, authority: &ExecutionAuthority) -> bool {
        self.files.shares_log(authority)
    }

    fn flush(&self) -> Transfer<'_, ()> {
        self.files.flush()
    }

    fn prepare<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        let checkpoint = b"htlk.checkpoint";
        if bytes.get(2..2 + checkpoint.len()) == Some(checkpoint)
            && self.fail.swap(false, Ordering::SeqCst)
        {
            return Box::pin(async { Err(BlobError::Unavailable) });
        }
        self.files.prepare(key, bytes)
    }

    fn length<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, u64> {
        self.files.length(key)
    }

    fn read<'a>(&'a self, key: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()> {
        self.files.read(key, sink)
    }

    fn remove<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, ()> {
        self.files.remove(key)
    }
}

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn echo() -> Scope {
    let limits = Limits::default();
    let mut fields = review_scope(&limits).fields().clone();
    let (mut node, _) = review_nodes(&limits);
    node.operation = Operation::Eval(
        Expression::new(
            ExpressionKind::Ref {
                source: ValueReference::Input("request".parse().unwrap()),
                path: vec![],
            },
            &limits,
        )
        .unwrap(),
    );
    node.outputs = ports("value", BuiltinType::Json);
    fields.outputs = ports("result", BuiltinType::Json);
    fields.nodes = vec![Node::new(node, &limits).unwrap()];
    fields
        .edges
        .retain(|edge| matches!(edge.source(), EdgeSource::Input(_)));
    fields.edges.push(Edge::new(
        "result".parse().unwrap(),
        EdgeSource::Output {
            node: "review".parse().unwrap(),
            port: "value".parse().unwrap(),
        },
        EdgeDestination::Output("result".parse().unwrap()),
    ));
    Scope::new(fields, &limits).unwrap()
}

async fn logged() -> (Directory, PortableStore) {
    let dir =
        Directory(std::env::temp_dir().join(format!("htlk-echo-{}", getrandom::u64().unwrap())));
    std::fs::create_dir_all(dir.0.join("objects")).unwrap();
    let (authority, provider) =
        ExecutionAuthority::create_logged(&dir.0, "restart", Arc::new(Clock(1000)))
            .await
            .unwrap();
    let limits = Limits::default();
    let blobs = Blobs::new("restart", provider, limits.max_document_bytes).unwrap();
    let storage = PortableStore::new(authority, blobs, limits).unwrap();
    (dir, storage)
}

#[actix::test]
async fn supervised_start_delivers_one_confirmed_fence_and_only_for_store_wide_execution() {
    use crate::execution::{ExecutionConfig, ExecutionEngine, ExecutionScope};
    for scope in [ExecutionScope::Attached, ExecutionScope::All] {
        let (dir, storage) = logged().await;
        let limits = Limits::default();
        let (registry, bytes) = test_graph(&limits, echo(), vec![], 65536);
        let store =
            SqliteStore::portable(storage.clone(), Default::default(), Default::default()).unwrap();
        let runtime = Arc::new(
            Runtime::new(
                store,
                Arc::new(registry),
                Arc::new(Policy),
                Default::default(),
            )
            .unwrap()
            .with_clock(Arc::new(Clock(1000))),
        );
        let config = ExecutionConfig {
            scope,
            pure_batch_steps: 8,
            max_runs: 2,
            ..Default::default()
        };
        let engine = ExecutionEngine::launch(runtime.clone(), config).unwrap();
        let context = HostContext::new("alice".into(), &limits).unwrap();
        let graph = runtime.register_graph(&context, &bytes, &[]).await.unwrap();
        let input = BTreeMap::from([(
            "request".parse().unwrap(),
            InputValue::Inline(Value::Integer(73)),
        )]);
        let start = || runtime.start_run(&context, graph.fingerprint, &input, "once", None);
        let (first, retry) = tokio::join!(start(), start());
        let first = first.unwrap().run_id;
        assert_eq!(retry.unwrap().run_id, first);
        let head = storage.at_position(&first, 1).await.unwrap().head;
        let initial = storage.open_at(first.clone(), head, 1).await.unwrap();
        let header = initial.state().header();
        let supervised = scope == ExecutionScope::All;
        assert_eq!(
            header.sequence,
            if supervised {
                3
            } else {
                2
            }
        );
        assert_eq!(header.fence, i64::from(supervised));
        assert_eq!(header.owner.is_some(), supervised);
        drop(initial);
        if supervised {
            check_supervised_completion(&storage, first.clone()).await;
        } else {
            assert_eq!(storage.authority().watermark().await.unwrap().1, 1);
        }
        engine.shutdown_and_confirm().await;
        drop(runtime);
        drop(storage);
        let reopened = open(&dir.0, false).await;
        if supervised {
            check_supervised_completion(&reopened, first).await;
        } else {
            assert_eq!(reopened.open(first, 1).await.unwrap().manifest().through, 2);
        }
    }
}

async fn check_supervised_completion(storage: &PortableStore, run: crate::identity::RunId) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while storage.authority().watermark().await.unwrap().1 < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(storage.authority().watermark().await.unwrap().1, 2);
    let view = storage.open(run, 1).await.unwrap();
    assert_eq!(view.manifest().through, 10);
    assert_eq!(view.manifest().status, RunStatus::Succeeded);
    assert_eq!(view.state().header().fence, 1);
    assert_eq!(view.manifest().generation, 2);
    check_boundary(storage, &view).await;
}

#[actix::test]
async fn logged_scope_stops_at_cold_input_and_replays_every_decision_after_terminal_flush() {
    let (dir, storage) = logged().await;
    let (rt, _, lease) = STORAGE
        .scope(
            storage.clone(),
            PARTITION.scope(
                || STORAGE.with(Clone::clone),
                start_graph(echo(), vec![], Value::Integer(73), 65536),
            ),
        )
        .await;
    let run = lease.run_id().clone();
    let before = storage.authority().watermark().await.unwrap().1;
    tick(rt.clone(), lease.clone(), 8).await.unwrap();
    let cut = storage.open(run.clone(), 16).await.unwrap();
    assert_eq!(cut.manifest().through, 6);
    assert!(!cut.manifest().status.is_terminal());
    assert_eq!(
        cut.state()
            .records()
            .filter(|r| r.key.family == RecordFamily::Artifact)
            .count(),
        1
    );
    drop(cut);
    tick(rt.clone(), lease, 8).await.unwrap();
    assert_eq!(storage.authority().watermark().await.unwrap().1, before + 2);
    drop(rt);
    drop(storage);
    let reopened = open(&dir.0, false).await;
    let done = reopened.open(run, 1).await.unwrap();
    assert_eq!(done.manifest().through, 10);
    assert_eq!(done.manifest().status, RunStatus::Succeeded);
    check_boundary(&reopened, &done).await;
}

async fn open(root: &Path, create: bool) -> PortableStore {
    let clock = Arc::new(Clock(1000));
    let objects = root.join("objects");
    let (authority, files) = if create {
        std::fs::create_dir(&objects).unwrap();
        ExecutionAuthority::create_logged(root, "restart", clock).await
    } else {
        ExecutionAuthority::open_logged(root, "restart", clock).await
    }
    .unwrap();
    let provider = Interrupt {
        files,
        fail: AtomicBool::new(create),
    };
    let limits = Limits::default();
    let blobs = Blobs::new("restart", Arc::new(provider), limits.max_document_bytes).unwrap();
    PortableStore::new(authority, blobs, limits).unwrap()
}

async fn park(root: &Path) -> crate::identity::RunId {
    let storage = open(root, true).await;
    let (rt, _, lease, _) = waiting(&storage).await;
    let run = lease.run_id();
    let before = storage.authority().watermark().await.unwrap();
    let sequence = rt.store.run_header(run).await.unwrap().sequence;
    let release = || rt.store.park_run(&lease, 1000, sequence, 1500, false);
    assert_eq!(release().await, Err(StoreError::Closed));
    assert_eq!(storage.authority().watermark().await.unwrap(), before);
    let unchanged = storage.open(run.clone(), 128).await.unwrap();
    assert_eq!(unchanged.manifest().through, sequence);
    assert!(unchanged.manifest().checkpoint.is_none());
    assert_eq!(release().await.unwrap(), Some(sequence + 1));
    let reader = SqliteStore::portable(storage, Default::default(), Default::default()).unwrap();
    let pending = reader.pending_outbox(100).await.unwrap();
    assert_eq!(pending.last().unwrap().sequence, sequence + 1);
    for i in [0, 2] {
        rt.store.acknowledge(&pending[i]).await.unwrap();
    }
    assert_eq!(rt.store.pending_outbox(1).await.unwrap(), pending[1..2]);
    run.clone()
}

async fn finish(root: &Path) {
    let storage = open(root, false).await;
    let limits = Limits::default();
    let (registry, _) = test_graph(&limits, review_scope(&limits), vec![], 65536);
    let store =
        SqliteStore::portable(storage.clone(), Default::default(), Default::default()).unwrap();
    let runs = store.running_runs(None, 2).await.unwrap();
    let [run] = runs.as_slice() else {
        panic!("expected a single run");
    };
    let view = storage.open(run.clone(), 1).await.unwrap();
    let pending = store.pending_outbox(100).await.unwrap();
    assert!(
        pending
            .iter()
            .map(|n| n.sequence)
            .eq((2..=view.manifest().through).filter(|s| *s != 3))
    );
    assert!(pending.iter().all(|n| n.run_id == *run));
    let wait = view
        .state()
        .records()
        .find(|r| r.key.family == RecordFamily::Wait)
        .unwrap()
        .key
        .id
        .parse()
        .unwrap();
    assert_eq!(view.state().eligible_at_ms(), 1500);
    let lease = store
        .acquire(run, "new-process".into(), 1000, 5000)
        .await
        .unwrap();
    assert_eq!(lease.fence(), view.state().header().fence + 1);
    let rt = Arc::new(
        Runtime::new(
            store,
            Arc::new(registry),
            Arc::new(Policy),
            RuntimeConfig::default(),
        )
        .unwrap()
        .with_clock(Arc::new(Clock(1000))),
    );
    recovery::validate(&rt, &lease).await.unwrap();
    let actor = HostContext::new("alice".into(), &limits).unwrap();
    accept_reply(&rt, &actor, &lease, wait).await;
    assert_completed_reply(rt, actor, lease, wait).await;
}

#[tokio::test]
async fn interrupted_upload_then_park_and_resume_in_a_fresh_process() {
    const ROOT: &str = "HTLK_RESTART_TEST_DIRECTORY";
    if let Some(root) = std::env::var_os(ROOT) {
        finish(Path::new(&root)).await;
        return;
    }
    let root = std::env::temp_dir().join(format!(
        "htlk-restart-{}-{}",
        std::process::id(),
        getrandom::u64().unwrap()
    ));
    std::fs::create_dir(&root).unwrap();
    let dir = Directory(root);
    let run = park(&dir.0).await;
    let name = module_path!().split_once("::").unwrap().1;
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(format!(
            "{name}::interrupted_upload_then_park_and_resume_in_a_fresh_process"
        ))
        .env(ROOT, &dir.0)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let verified = open(&dir.0, false).await.open(run, 1).await.unwrap();
    assert_eq!(verified.manifest().status, RunStatus::Succeeded);
    assert_eq!(verified.state().header().fence, 2);
}

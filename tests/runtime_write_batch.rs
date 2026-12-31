//! Observable write and inspection contracts of opt-in local batches.
#[allow(dead_code)]
#[path = "support/e2e.rs"]
mod e2e;
#[allow(dead_code)]
mod support;

use htlk::runtime::{
    Runtime, RuntimeConfig,
    execution::{ExecutionConfig, ExecutionEngine},
    records::RunStatus,
    storage::PortableStore,
    store::{JournalEvent, StoreConfig},
};
use htlk_executable::cbor::Value;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use support::store::TestStore;

#[actix::test]
async fn eval_batches_reduce_writes_and_keep_replayable_decisions() {
    compare_batches(r#"ir_version="0.1" graph test.batch {
      inputs={} outputs={value=integer}
      nodes{ first=eval(integer,7) second=eval(integer,inputs.number){inputs={number=integer}} }
      edges{edge bind{from=first.outputs.value to=second.inputs.number} edge done{from=second.outputs.value to=outputs.value}}
    }"#).await;
}

#[actix::test]
async fn sibling_guard_and_skip_batches_keep_order_and_never_dispatch() {
    compare_batches(
        r#"ir_version="0.1" graph test.siblings {
      inputs={} outputs={value=integer}
      nodes {
        absent=read(mcp.resource("fixture","context://fixed")){when=false}
        never=read(mcp.resource("fixture","context://fixed")){when=status(@absent)=="succeeded"}
        value=eval(integer,7){when=status(@never)=="skipped"}
      }
      edges {edge done{from=value.outputs.value to=outputs.value}}
    }"#,
    )
    .await;
}

async fn compare_batches(source: &str) {
    let relational = exercise(source, false).await;
    assert_eq!(exercise(source, true).await, relational);
}

async fn exercise(source: &str, portable: bool) -> Vec<String> {
    let (compiler, registry) = support::native_compiler_with_timeouts(60_000, 5_000);
    let registry = Arc::new(registry);
    let graph = compiler
        .compile_source(source, &e2e::catalogs("streamable_http"))
        .unwrap();
    let mut baseline = None;
    for steps in [1, 8] {
        let config = StoreConfig::default();
        let storage = portable.then(|| {
            PortableStore::ephemeral(
                "batch",
                Arc::new(htlk::runtime::clock::SystemClock),
                config.limits.clone(),
            )
            .unwrap()
        });
        let store = match &storage {
            Some(partition) => TestStore::portable(partition.clone(), config).unwrap(),
            None => TestStore::in_memory(config).await.unwrap(),
        };
        let runtime = Arc::new(
            Runtime::new(
                store.clone(),
                registry.clone(),
                Arc::new(e2e::Policy),
                RuntimeConfig::default(),
            )
            .unwrap(),
        );
        let caller = e2e::caller();
        runtime
            .register_graph(&caller, &graph.executable_bytes, &[])
            .await
            .unwrap();
        let run = runtime
            .start_run(&caller, graph.fingerprint, &BTreeMap::new(), "batch", None)
            .await
            .unwrap()
            .run_id;
        let start = store.inspection_position().await.unwrap();
        let before = writes(&store, storage.as_ref(), &run).await;
        let engine = ExecutionEngine::launch(
            runtime.clone(),
            ExecutionConfig {
                pure_batch_steps: steps,
                lease_ms: 120_000,
                poll_interval: Duration::from_millis(5),
                ..Default::default()
            },
        )
        .unwrap();
        let view = e2e::terminal(&runtime, &run).await;
        assert_eq!(view.header.status, RunStatus::Succeeded);
        assert_eq!(
            e2e::output(&runtime, &view, "value").await,
            Value::Integer(7)
        );
        engine.shutdown().await.unwrap();
        assert!(
            store
                .records(&run, htlk::runtime::store::RecordFamily::Attempt, None, 100)
                .await
                .unwrap()
                .is_empty()
        );
        e2e::assert_replay(&store, &run).await;
        let end = store.inspection_position().await.unwrap();
        let pin = store
            .open_inspection_snapshot(&run, Some(&end))
            .await
            .unwrap();
        let journal = store.inspection_journal(&pin, 0, 100).await.unwrap();
        assert_eq!(journal.len() as i64, view.header.sequence);
        let events = journal
            .iter()
            .filter(|entry| entry.event == JournalEvent::RecordsCommitted)
            .map(|entry| {
                entry
                    .command_id
                    .as_deref()
                    .unwrap()
                    .split(':')
                    .next()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        let positions = end.number() - start.number();
        let writes = writes(&store, storage.as_ref(), &run).await - before;
        if let Some((ref expected, old_positions, old_writes)) = baseline {
            assert_eq!(&events, expected);
            assert!(positions < old_positions && writes < old_writes);
            let mut previous = 0;
            let mut has_interior = false;
            for number in start.number()..=end.number() {
                let position = store.inspection_position_at(number).await.unwrap();
                let sequence = store
                    .open_inspection_snapshot(&run, Some(&position))
                    .await
                    .unwrap()
                    .header()
                    .sequence;
                has_interior |= previous != 0 && sequence > previous + 1;
                previous = sequence;
            }
            assert!(
                has_interior,
                "logical journal events share a physical position"
            );
        } else {
            if source.contains("test.siblings") {
                assert_eq!(events.iter().filter(|event| *event == "skipped").count(), 2);
            }
            baseline = Some((events, positions, writes));
        }
    }
    baseline.unwrap().0
}

async fn writes(
    store: &TestStore,
    storage: Option<&PortableStore>,
    run: &htlk::runtime::identity::RunId,
) -> u64 {
    if let Some(storage) = storage {
        assert_eq!(store.write_metrics().operations, 0);
        storage
            .open(run.clone(), 100)
            .await
            .unwrap()
            .manifest()
            .generation
            .try_into()
            .unwrap()
    } else {
        store.write_metrics().operations
    }
}

//! Closed-loop execution-file trials. Charge creation, registration and indexing
//! to the start and recycle the connection slot only after confirmed shutdown.
use super::*;
use htlk::runtime::{
    NativeRegistry, execution::ExecutionPool, mcp::NativeMcpAdapter, store::ExecutionDirectory,
};
use std::{path::Path, rc::Rc};

struct Trial {
    config: Config,
    dir: ExecutionDirectory,
    pool: ExecutionPool,
    registry: Arc<NativeRegistry>,
    adapter: Option<Arc<NativeMcpAdapter>>,
    graph: htlk::compiler::CompilationSuccess,
}

struct Sample {
    start: Submission,
    done: Instant,
    opened: Instant,
    registered: Instant,
    indexed: Duration,
    closed: Duration,
    reads: usize,
    headers: usize,
}

impl Trial {
    fn runtime(&self, store: Store) -> Result<Arc<Runtime>> {
        let runtime = Runtime::new(
            store,
            self.registry.clone(),
            Arc::new(e2e::Policy),
            RuntimeConfig {
                max_cached_executables: self.config.cache,
                ..Default::default()
            },
        )?;
        Ok(Arc::new(match &self.adapter {
            Some(peer) => runtime.with_mcp(peer.clone()),
            None => runtime,
        }))
    }

    async fn one(&self, index: usize, planned: Instant) -> Result<Sample> {
        let caller = e2e::caller();
        let key = format!("performance-{index}");
        let input = self.config.workload.input(index);
        let sent = Instant::now();
        let store = self
            .dir
            .for_start(&caller, self.graph.fingerprint, &key)
            .await?;
        let opened = Instant::now();
        let runtime = self.runtime(store.clone())?;
        runtime
            .register_graph(&caller, &self.graph.executable_bytes, &[])
            .await?;
        let registered = Instant::now();
        let engine = self.pool.launch(runtime.clone())?;
        let admit = async {
            let run = runtime
                .start_run(&caller, self.graph.fingerprint, &input, &key, None)
                .await?
                .run_id;
            let accepted = Instant::now();
            self.dir.index(&store, &run).await?;
            Ok::<_, Box<dyn Error>>((run, accepted, Instant::now()))
        };
        let mut observer = Observer {
            cursor: 0,
            reads: 0,
            header_reads: 0,
            roots: BTreeMap::new(),
        };
        let slots = Semaphore::new(0);
        let observe = observer.observe(
            &store,
            std::slice::from_ref(&runtime),
            &self.config,
            &slots,
            1,
        );
        let result = tokio::try_join!(admit, observe);
        let close = Instant::now();
        engine.shutdown_and_confirm().await;
        store.close().await?;
        let ((run, accepted, ack), completed) = result?;
        Ok(Sample {
            done: (*completed.get(&run).ok_or("wrong execution observed")?).max(ack),
            start: Submission {
                index,
                planned,
                sent,
                ack,
                run,
            },
            opened,
            registered,
            indexed: ack.duration_since(accepted),
            closed: close.elapsed(),
            reads: observer.reads,
            headers: observer.header_reads,
        })
    }

    async fn batch(self: &Rc<Self>, offset: usize, count: usize) -> Result<Vec<Sample>> {
        let mut tasks = JoinSet::new();
        let mut results = Vec::with_capacity(count);
        for index in offset..offset + count {
            if tasks.len() == self.config.concurrency {
                let finished = tasks.join_next().await.ok_or("missing task")?;
                results.push(finished??);
            }
            let trial = self.clone();
            let planned = Instant::now();
            tasks.spawn_local(async move { trial.one(index, planned).await });
        }
        while let Some(task) = tasks.join_next().await {
            results.push(task??);
        }
        results.sort_by_key(|s| s.start.index);
        Ok(results)
    }

    async fn check(&self, begin: Instant, samples: &[Sample]) -> Result<()> {
        let mut seen = BTreeSet::new();
        for s in samples {
            if !seen.insert(&s.start.run) {
                return Err("duplicate execution".into());
            }
            let store = self.dir.reopen(&s.start.run).await?;
            let runtime = self.runtime(store.clone())?;
            if report_run(&store, &s.start, begin, s.done).await? != self.graph.fingerprint {
                return Err("wrong graph".into());
            }
            verify(
                &runtime,
                &store,
                &self.config,
                std::slice::from_ref(&s.start),
                1,
            )
            .await?;
            store.close().await?;
            for (name, elapsed) in [
                ("create_file", s.opened.duration_since(s.start.sent)),
                ("register_file", s.registered.duration_since(s.opened)),
                ("index_file", s.indexed),
                ("close_file", s.closed),
            ] {
                println!("sample,{name},{},1", micros(elapsed));
            }
        }
        Ok(())
    }
}

async fn readers(
    path: &Path,
    count: usize,
    active: tokio::sync::watch::Receiver<bool>,
) -> Result<JoinSet<Result<usize>>> {
    let mut tasks = JoinSet::new();
    for _ in 0..count {
        let reader = ExecutionDirectory::open(path, Default::default(), 1).await?;
        let mut active = active.clone();
        tasks.spawn_local(async move {
            let mut pages = 0;
            while !*active.borrow() {
                reader.runs(None, 32).await?;
                pages += 1;
                tokio::select! { _ = active.changed() => {}, _ = sleep(Duration::from_millis(20)) => {} }
            }
            reader.close().await?;
            Ok(pages)
        });
    }
    Ok(tasks)
}

pub(super) async fn measure(config: Config, path: &Path) -> Result<()> {
    if config.runs == 0
        || config.rate != 0
        || config.mix_nodes != 0
        || config.coordinators != 1
        || config.recovery_samples != 0
        || config.concurrency > config.max_runs.min(256)
    {
        return Err(
            "execution requires closed-loop single-shape trials within the connection budget"
                .into(),
        );
    }
    let peer = config.workload.peer();
    let catalogs = peer
        .as_ref()
        .map_or_else(support::catalogs, |peer| e2e::catalogs(peer.transport));
    let (compiler, registry) =
        support::native_compiler_with_timeouts(config.graph_timeout_ms(), 5_000);
    let source = config.workload.source();
    let graph = compiler.compile_source(&source, &catalogs)?;
    workload::compiler_samples(
        &compiler,
        &registry,
        &source,
        &catalogs,
        &graph,
        config.micro_samples,
    )?;
    let trial = Rc::new(Trial {
        dir: ExecutionDirectory::open(path, Default::default(), config.concurrency).await?,
        pool: ExecutionPool::new(config.engine_config())?,
        registry: Arc::new(registry),
        adapter: peer.as_ref().map(e2e::Peer::adapter),
        graph,
        config,
    });
    let cfg = &trial.config;
    let budget = Duration::from_secs(cfg.timeout_s);
    timeout(budget, trial.batch(0, cfg.warmup)).await??;
    let (stop, active) = tokio::sync::watch::channel(false);
    let mut readers = readers(path, cfg.readers, active).await?;
    let begin = Instant::now();
    let samples = timeout(budget, trial.batch(cfg.warmup.max(1), cfg.runs)).await??;
    let drained = Instant::now();
    let end = samples
        .iter()
        .map(|s| s.done)
        .max()
        .ok_or("no completion")?;
    let _ = stop.send(true);
    let mut pages = 0;
    while let Some(task) = readers.join_next().await {
        pages += task??;
    }
    println!("metadata,elapsed_us,{}", micros(end.duration_since(begin)));
    println!(
        "metadata,final_close_us,{}",
        micros(drained.duration_since(end))
    );
    println!("metadata,mixed_reader_pages,{pages}");
    println!(
        "metadata,feed_reads,{}",
        samples.iter().map(|s| s.reads).sum::<usize>()
    );
    println!(
        "metadata,header_reads,{}",
        samples.iter().map(|s| s.headers).sum::<usize>()
    );
    trial.check(begin, &samples).await?;
    let count = cfg.runs + cfg.warmup;
    if let Some(peer) = peer {
        let calls = peer.calls().len();
        if calls != count {
            return Err("unexpected MCP dispatch count".into());
        }
        println!("metadata,mcp_calls,{calls}");
    }
    let rebuild = Instant::now();
    if trial.dir.rebuild().await? != count {
        return Err("catalog rebuild lost executions".into());
    }
    println!("metadata,rebuild_us,{}", micros(rebuild.elapsed()));
    trial.dir.clone().close().await?;
    let mut bytes = 0;
    for entry in std::fs::read_dir(path)? {
        bytes += entry?.metadata()?.len();
    }
    println!("metadata,sqlite_growth_bytes,{bytes}");
    Ok(())
}

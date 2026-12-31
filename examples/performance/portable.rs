//! Keep provider measurements outside the runtime and use the same workload
//! and result checks for both authority implementations.
use crate::{Result, Store, StoreConfig};
use htlk::runtime::{
    clock::SystemClock,
    storage::{
        BlobKey, BlobProvider, BlobSink, Blobs, Creation, Durability, PortableStore, Transfer,
        authority::ExecutionAuthority,
    },
};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

mod samples;

pub struct Partition {
    authority: ExecutionAuthority,
    meter: Arc<Meter>,
    root: Option<PathBuf>,
}

impl Partition {
    pub async fn new(backend: &str, path: &Path, id: &str) -> Result<Option<Self>> {
        let (authority, provider, root) = match backend {
            "filesystem" => {
                let (control, provider) = local(path, id).await?;
                (control, provider, Some(path.to_owned()))
            },
            "s3" => {
                let provider = s3()?;
                println!("metadata,postgres_schema,{id}");
                (shared(id, true).await?, provider, None)
            },
            _ => return Ok(None),
        };
        let meter = Arc::new(Meter {
            provider,
            counters: Default::default(),
        });
        Ok(Some(Self { authority, meter, root }))
    }

    pub async fn open(&self, initialize: bool) -> Result<Store> {
        let authority = if initialize || self.root.is_some() {
            self.authority.clone()
        } else {
            shared(self.authority.namespace(), false).await?
        };
        Ok(Store::portable(
            self.storage(authority)?,
            Default::default(),
            Default::default(),
        )?)
    }

    fn storage(&self, authority: ExecutionAuthority) -> Result<PortableStore> {
        let config = StoreConfig::default();
        let blobs = Blobs::new(
            authority.namespace(),
            self.meter.clone(),
            config.limits.max_document_bytes,
        )?;
        Ok(PortableStore::new(authority, blobs, config.limits)?)
    }

    pub async fn report(&self) -> Result<()> {
        if self.root.is_some() {
            let started = std::time::Instant::now();
            self.meter.flush().await?;
            println!(
                "metadata,materialization_drain_us,{}",
                started.elapsed().as_micros()
            );
        }
        let (serial, position) = self.authority.watermark().await?;
        println!("metadata,authority_publications,{serial}");
        println!("metadata,run_publications,{position}");
        let c = &self.meter.counters;
        for (name, value) in [
            ("put", &c.put),
            ("head", &c.head),
            ("get", &c.get),
            ("uploaded", &c.uploaded),
            ("downloaded", &c.downloaded),
            ("growth", &c.growth),
            ("objects", &c.objects),
            ("checkpoint_bytes", &c.checkpoint),
            ("journal_bytes", &c.journal),
        ] {
            println!("metadata,provider_{name},{}", value.load(Relaxed));
        }
        Ok(())
    }
}

impl Drop for Partition {
    fn drop(&mut self) {
        if let Some(path) = &self.root {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[cfg(unix)]
async fn local(path: &Path, id: &str) -> Result<(ExecutionAuthority, Arc<dyn BlobProvider>)> {
    std::fs::create_dir(path)?;
    let objects = path.join("objects");
    std::fs::create_dir(&objects)?;
    Ok(ExecutionAuthority::create_logged(path, id, Arc::new(SystemClock)).await?)
}

#[cfg(not(unix))]
async fn local(_: &Path, _: &str) -> Result<(ExecutionAuthority, Arc<dyn BlobProvider>)> {
    Err("filesystem fixtures require Unix".into())
}

async fn shared(id: &str, create: bool) -> Result<ExecutionAuthority> {
    let url = std::env::var("HTLK_PERF_POSTGRES_URL")?;
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
    tokio::spawn(async move { connection.await.expect("disposable authority connection") });
    if create {
        client.batch_execute(&format!("CREATE SCHEMA {id}")).await?;
    }
    client
        .batch_execute(&format!("SET search_path TO {id}"))
        .await?;
    let clock = Arc::new(SystemClock);
    Ok(if create {
        ExecutionAuthority::create_postgres(client, id, clock).await?
    } else {
        ExecutionAuthority::open_postgres(client, id, clock).await?
    })
}

#[cfg(feature = "s3")]
fn s3() -> Result<Arc<dyn BlobProvider>> {
    use aws_sdk_s3::{
        Client, Config,
        config::{Credentials, Region, RequestChecksumCalculation},
    };
    let port = std::env::var("HTLK_TEST_MINIO_PORT")?.parse::<u16>()?;
    let config = Config::builder()
        .behavior_version_latest()
        .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
        .force_path_style(true)
        .endpoint_url(format!("http://127.0.0.1:{port}"))
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new(
            "htlk-test",
            "htlk-disposable",
            None,
            None,
            "fixture",
        ))
        .build();
    Ok(Arc::new(htlk::runtime::storage::S3Blobs::new(
        Client::from_conf(config),
        "htlk-conformance".into(),
    )))
}

#[cfg(not(feature = "s3"))]
fn s3() -> Result<Arc<dyn BlobProvider>> {
    Err("enable the s3 feature".into())
}

struct Meter {
    provider: Arc<dyn BlobProvider>,
    counters: Counters,
}

#[derive(Default)]
struct Counters {
    put: AtomicU64,
    head: AtomicU64,
    get: AtomicU64,
    uploaded: AtomicU64,
    downloaded: AtomicU64,
    growth: AtomicU64,
    objects: AtomicU64,
    checkpoint: AtomicU64,
    journal: AtomicU64,
}

impl Meter {
    fn put<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>, staged: bool) -> Transfer<'a, Creation> {
        Box::pin(async move {
            let c = &self.counters;
            let size = bytes.len() as u64;
            c.put.fetch_add(1, Relaxed);
            c.uploaded.fetch_add(size, Relaxed);
            let body = bytes.get(2..).unwrap_or_default();
            let checkpoint =
                body.starts_with(b"htlk.chunk") || body.starts_with(b"htlk.checkpoint");
            let journal = body.starts_with(b"htlk.journal");
            let created = if staged {
                self.provider.prepare(key, bytes).await?
            } else {
                self.provider.create(key, bytes).await?
            };
            if matches!(created, Creation::Created) {
                c.growth.fetch_add(size, Relaxed);
                c.objects.fetch_add(1, Relaxed);
                if checkpoint {
                    c.checkpoint.fetch_add(size, Relaxed);
                }
                if journal {
                    c.journal.fetch_add(size, Relaxed);
                }
            }
            Ok(created)
        })
    }
}

impl BlobProvider for Meter {
    fn shares_log(&self, authority: &ExecutionAuthority) -> bool {
        self.provider.shares_log(authority)
    }

    fn durability(&self) -> Durability {
        self.provider.durability()
    }

    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        self.put(key, bytes, false)
    }

    fn prepare<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        self.put(key, bytes, true)
    }

    fn flush(&self) -> Transfer<'_, ()> {
        self.provider.flush()
    }

    fn length<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, u64> {
        self.counters.head.fetch_add(1, Relaxed);
        self.provider.length(key)
    }

    fn read<'a>(&'a self, key: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()> {
        Box::pin(async move {
            self.counters.get.fetch_add(1, Relaxed);
            let before = sink.remaining();
            let result = self.provider.read(key, sink).await;
            self.counters
                .downloaded
                .fetch_add((before - sink.remaining()) as u64, Relaxed);
            result
        })
    }

    fn remove<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, ()> {
        self.provider.remove(key)
    }
}

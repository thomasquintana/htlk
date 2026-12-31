//! Import into a fresh private archive, never an execution partition. Preserve
//! the export unchanged alongside indexed portable segments. Publish root last.
use super::{File, Limits, Map, Path, Result, VERSION, Value, Write, cbor, check, source, text};
use htlk_executable::digest::{Digest, hash_bytes};
use htlk_runtime::{
    identity::RunId,
    storage::{
        Blobs, FileBlobs,
        codec::{Index, IndexKey, Stream},
    },
};
use sha2::{Digest as _, Sha256};
use std::{
    fs,
    io::{self, BufReader, Read},
    os::unix::fs::DirBuilderExt,
    sync::Arc,
};

mod journal;
mod rows;
use rows::{Row, bytes, number, string};

const ROOT: &str = "htlk.archive/0.1";
const NAME: &str = "evidence";

pub(super) async fn create(pin: Digest, input: &Path, root: &Path) -> Result<Digest> {
    let mut original = File::open(input)?;
    check(original.metadata()?.is_file())?;
    fs::DirBuilder::new().mode(0o700).create(root)?;
    let mut evidence = File::create_new(root.join(NAME))?;
    io::copy(&mut original, &mut evidence)?;
    evidence.sync_all()?;
    drop(evidence);
    check(file_pin(root)? == pin)?;
    fs::create_dir(root.join("objects"))?;
    let archive = open(root).await?;
    let runs = archive.scan(root, pin, None).await?;
    let head = Value::Array(vec![
        text(ROOT),
        text(&pin.to_string()),
        runs.map_or(Value::Null, |id| text(&id.to_string())),
    ]);
    let body = cbor::encode(&head, &archive.limits)?;
    let digest = hash_bytes(&body);
    let mut seal = File::create_new(root.join("root.cbor"))?;
    seal.write_all(&body)?;
    seal.sync_all()?;
    File::open(root)?.sync_all()?;
    File::open(
        root.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?
    .sync_all()?;
    verify(digest, root).await
}

pub(super) async fn verify(pin: Digest, root: &Path) -> Result<Digest> {
    let mut body = Vec::new();
    File::open(root.join("root.cbor"))?
        .take(1025)
        .read_to_end(&mut body)?;
    check(body.len() <= 1024 && hash_bytes(&body) == pin)?;
    let Value::Array(parts) = cbor::decode(&body, &Limits::default())? else {
        return Err("root".into());
    };
    let [Value::Text(kind), Value::Text(source), runs] = parts.as_slice() else {
        return Err("root".into());
    };
    check(kind == ROOT)?;
    let runs = match runs {
        Value::Null => None,
        Value::Text(id) => Some(id.parse()?),
        _ => return Err("run index".into()),
    };
    let evidence = source.parse()?;
    check(file_pin(root)? == evidence)?;
    open(root).await?.scan(root, evidence, Some(runs)).await?;
    Ok(pin)
}

fn file_pin(root: &Path) -> Result<Digest> {
    let mut hash = Sha256::new();
    let mut input = File::open(root.join(NAME))?;
    let mut buf = [0; 8192];
    loop {
        let size = input.read(&mut buf)?;
        if size == 0 {
            break;
        }
        hash.update(&buf[..size]);
    }
    Ok(Digest::from_bytes(hash.finalize().into()))
}

struct Archive {
    limits: Limits,
    blobs: Blobs,
}

async fn open(root: &Path) -> Result<Archive> {
    let limits = Limits::default();
    let files = FileBlobs::open(root.join("objects")).await?;
    let blobs = Blobs::new("archive", Arc::new(files), limits.max_document_bytes)?;
    Ok(Archive { limits, blobs })
}

struct Frames {
    input: BufReader<File>,
    count: i64,
    hash: Sha256,
}

impl Frames {
    fn next(&mut self) -> Result<Vec<Value>> {
        let mut word = [0; 4];
        self.input.read_exact(&mut word)?;
        let n = u32::from_be_bytes(word) as usize;
        let limits = Limits::default();
        check(n <= limits.max_document_bytes)?;
        let mut body = vec![0; n];
        self.input.read_exact(&mut body)?;
        self.hash.update(word);
        self.hash.update(&body);
        self.count = self.count.checked_add(1).ok_or("frame limit")?;
        let Value::Array(data) = cbor::decode(&body, &limits)? else {
            return Err("frame".into());
        };
        Ok(data)
    }

    fn finish(mut self, last: &[Value], pin: Digest) -> Result<()> {
        check(last == [text("end"), Value::Integer(self.count - 1)])?;
        check(self.input.read(&mut [0])? == 0)?;
        check(Digest::from_bytes(self.hash.finalize().into()) == pin)
    }
}

impl Archive {
    fn stream(&self, id: &str) -> Result<Stream> {
        Ok(Stream {
            namespace: "archive".into(),
            run: RunId::new(id.to_owned(), &self.limits)?,
        })
    }

    async fn scan(
        &self,
        root: &Path,
        pin: Digest,
        expected: Option<Option<Digest>>,
    ) -> Result<Option<Digest>> {
        let mut frames = Frames {
            input: BufReader::new(File::open(root.join(NAME))?),
            count: 0,
            hash: Sha256::new(),
        };
        let index_stream = self.stream("archive-index")?;
        let directory = Index::new(&index_stream, &self.blobs, &self.limits, 64, 32)?;
        let mut previous = None;
        let mut tables = frames.tables(&self.blobs, &directory, expected).await?;
        let mut runs = tables.objects;
        let mut frame = frames.next()?;
        while let [Value::Text(kind), Value::Map(row)] = frame.as_slice() {
            check(kind == "runs")?;
            let id = source::id(row)?;
            check(previous.as_deref().is_none_or(|prior: &str| prior < id))?;
            let key = IndexKey::Evidence("run", id);
            let selected = match expected {
                None => None,
                Some(index) => Some(
                    directory
                        .get(index.ok_or("empty index")?, key)
                        .await?
                        .ok_or("missing manifest")?,
                ),
            };
            let (manifest, next) = self.run(&mut frames, row, &mut tables, selected).await?;
            if expected.is_none() {
                runs = Some(
                    directory
                        .insert(runs, IndexKey::Evidence("run", id), manifest)
                        .await?,
                );
            }
            previous = Some(id.to_owned());
            frame = next;
        }
        frames.finish(&frame, pin)?;
        check(tables.runs == 0 && tables.boundaries == 0)?;
        check(
            expected
                .is_none_or(|v| v.is_some() == (previous.is_some() || tables.objects.is_some())),
        )?;
        Ok(runs)
    }
}

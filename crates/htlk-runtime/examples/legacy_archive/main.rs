//! Offline, non-executing export of a stopped HTLK store. Input is an isolated
//! backup, never the writer's live partition. Only the digest is public output.
use htlk_executable::{
    cbor::{self, Limits, Map, Value},
    digest::Digest,
};
use sha2::{Digest as _, Sha256};
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

#[cfg(unix)]
mod import;
mod source;
#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const VERSION: &str = "htlk.offline/0.1";

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(pin) => {
            println!("{pin}");
            std::process::ExitCode::SUCCESS
        },
        Err(_) => {
            // Driver errors can contain credentials or protected record data.
            eprintln!(
                "Offline archive failed; discard incomplete output. See docs/execution-storage.md for export, import and verification."
            );
            std::process::ExitCode::FAILURE
        },
    }
}

fn run(args: &[String]) -> Result<Digest> {
    #[cfg(unix)]
    match args {
        [op, pin, input, root] if op == "import" => {
            return actix::System::new().block_on(import::create(
                pin.parse()?,
                Path::new(input),
                Path::new(root),
            ));
        },
        [op, pin, root] if op == "verify" => {
            return actix::System::new().block_on(import::verify(pin.parse()?, Path::new(root)));
        },
        _ => {},
    }
    let [operation, flag, backend, input, output] = args else {
        return Err("arguments".into());
    };
    check(operation == "export" && flag == "--quiescent")?;
    export(
        source::Source::open(backend, input)?,
        backend,
        Path::new(output),
    )
}

fn export(mut source: source::Source, backend: &str, output: &Path) -> Result<Digest> {
    let mut archive = Archive::create(output)?;
    archive.frame(Value::Array(vec![text(VERSION), text(backend)]))?;
    source.export(&mut archive)?;
    archive.finish()
}

fn check(ok: bool) -> Result<()> {
    ok.then_some(())
        .ok_or_else(|| "inconsistent offline archive".into())
}

fn text(s: &str) -> Value {
    Value::Text(s.to_owned())
}

struct Archive {
    writer: BufWriter<File>,
    hash: Sha256,
    count: i64,
}

impl Archive {
    fn create(path: &Path) -> Result<Self> {
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        Ok(Self {
            writer: BufWriter::new(options.open(path)?),
            hash: Sha256::new(),
            count: 0,
        })
    }

    fn frame(&mut self, value: Value) -> Result<()> {
        let bytes = cbor::encode(&value, &Limits::default())?;
        let size = u32::try_from(bytes.len())?.to_be_bytes();
        for part in [size.as_slice(), bytes.as_slice()] {
            self.writer.write_all(part)?;
            self.hash.update(part);
        }
        self.count = self.count.checked_add(1).ok_or("frame limit")?;
        Ok(())
    }

    fn row(&mut self, kind: &str, row: Map) -> Result<()> {
        self.frame(Value::Array(vec![text(kind), Value::Map(row)]))
    }

    fn finish(mut self) -> Result<Digest> {
        self.frame(Value::Array(vec![text("end"), Value::Integer(self.count)]))?;
        self.writer.flush()?;
        self.writer.get_ref().sync_all()?;
        Ok(Digest::from_bytes(self.hash.finalize().into()))
    }
}

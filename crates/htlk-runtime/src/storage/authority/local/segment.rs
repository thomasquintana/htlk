//! The link commits to both the control record and the exact redo bytes.
//! Compaction replaces only the tail, so subsequent links remain valid.
use super::*;
use crate::storage::codec::bytes;
use std::collections::BTreeMap;

pub(super) type Bodies = BTreeMap<Digest, Arc<[u8]>>;
pub(super) const MAX_BYTES: usize = 8 << 20;
pub(super) const MAX_COUNT: usize = 8192;

pub(super) struct Segment {
    pub descriptor: Vec<u8>,
    pub control: Vec<u8>,
    pub redo: Option<Digest>,
}

fn limits() -> Limits {
    Limits {
        max_document_bytes: Limits::default().max_document_bytes + 256,
        ..Default::default()
    }
}

pub(super) fn encode(bodies: &Bodies) -> Result<Option<Vec<u8>>> {
    if bodies.is_empty() {
        return Ok(None);
    }
    require(bodies.len() <= MAX_COUNT)?;
    let items = bodies.values().map(|data| Value::Bytes(data.to_vec()));
    let value = Value::Array(vec![text("htlk.redo/0.1"), Value::Array(items.collect())]);
    Ok(Some(cbor::encode(&value, &Limits::default())?))
}

fn marker(id: Option<Digest>) -> Result<Vec<u8>> {
    let value = Value::Array(vec![text("htlk.materialized/0.1"), reference(id)]);
    Ok(cbor::encode(&value, &Limits::default())?)
}

impl Segment {
    pub fn new(control: Vec<u8>, tail: Option<&[u8]>) -> Result<Self> {
        let redo = tail.map(hash_bytes);
        let descriptor = cbor::encode(
            &Value::Array(vec![
                text("htlk.local/0.1"),
                Value::Bytes(control.clone()),
                reference(redo),
            ]),
            &limits(),
        )?;
        Ok(Self {
            descriptor,
            control,
            redo,
        })
    }

    pub fn frame(&self, tail: Option<&[u8]>) -> Result<Vec<u8>> {
        let size = u32::try_from(self.descriptor.len()).map_err(StoreError::corrupt)?;
        let mut frame = size.to_be_bytes().to_vec();
        frame.extend_from_slice(&self.descriptor);
        match tail {
            Some(data) => frame.extend_from_slice(data),
            None => frame.extend_from_slice(&marker(self.redo)?),
        }
        Ok(frame)
    }

    // Feed readers stop after the descriptor, even before materialization.
    pub fn open(path: &Path) -> Result<(Self, File)> {
        require(path.symlink_metadata().map_err(io_error)?.is_file())?;
        let mut file = File::open(path).map_err(io_error)?;
        let mut size = [0; 4];
        file.read_exact(&mut size).map_err(StoreError::corrupt)?;
        let size = u32::from_be_bytes(size) as usize;
        require(size <= limits().max_document_bytes)?;
        let mut descriptor = vec![0; size];
        file.read_exact(&mut descriptor)
            .map_err(StoreError::corrupt)?;
        Ok((Self::decode(descriptor)?, file))
    }

    fn decode(descriptor: Vec<u8>) -> Result<Self> {
        let value = cbor::decode(&descriptor, &limits())?;
        let [kind, data, id] = fields(&value)?;
        require(kind == &text("htlk.local/0.1"))?;
        let control = bytes(data)?.to_vec();
        let redo = optional(id, digest)?;
        Ok(Self {
            descriptor,
            control,
            redo,
        })
    }

    pub fn recover(&self, file: File) -> Result<Bodies> {
        let mut data = Vec::new();
        let limit = Limits::default().max_document_bytes;
        file.take(limit as u64 + 1)
            .read_to_end(&mut data)
            .map_err(io_error)?;
        require(data.len() <= limit)?;
        if data == marker(self.redo)? {
            return Ok(Bodies::new());
        }
        require(Some(hash_bytes(&data)) == self.redo)?;
        Self::objects(&data)
    }

    fn objects(data: &[u8]) -> Result<Bodies> {
        let value = cbor::decode(data, &Limits::default())?;
        let [kind, Value::Array(items)] = fields(&value)? else {
            return Err(StoreError::Corrupt);
        };
        require(kind == &text("htlk.redo/0.1") && (1..=MAX_COUNT).contains(&items.len()))?;
        let mut bodies = Bodies::new();
        let mut remaining = MAX_BYTES;
        for value in items {
            let body = bytes(value)?;
            remaining = remaining
                .checked_sub(body.len())
                .ok_or(StoreError::Corrupt)?;
            let id = hash_bytes(body);
            require(bodies.last_key_value().is_none_or(|(last, _)| *last < id))?;
            bodies.insert(id, Arc::from(body));
        }
        Ok(bodies)
    }
}

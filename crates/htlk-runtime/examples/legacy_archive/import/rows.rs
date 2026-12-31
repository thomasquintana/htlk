use super::*;
use htlk_executable::ExecutableEnvelope;

pub(super) struct Inventory {
    pub namespace: String,
    pub runs: i64,
    pub boundaries: i64,
    pub position: i64,
    pub objects: Option<Digest>,
}

impl Frames {
    pub(super) async fn tables(
        &mut self,
        blobs: &Blobs,
        index: &Index<'_>,
        expected: Option<Option<Digest>>,
    ) -> Result<Inventory> {
        let header = self.next()?;
        let [Value::Text(version), Value::Text(backend)] = header.as_slice() else {
            return Err("header".into());
        };
        check(version == VERSION)?;
        let mut names = source::TABLES.to_vec();
        match backend.as_str() {
            "sqlite" => names.push("sqlite_sequence"),
            "postgres" => {
                names.extend(source::PG_TABLES);
                names.extend(source::SEQUENCES);
            },
            _ => return Err("backend".into()),
        }
        let mut inventory = Inventory {
            namespace: String::new(),
            runs: 0,
            boundaries: 0,
            position: 0,
            objects: None,
        };
        for name in names {
            let count = self
                .table(name, &mut inventory, blobs, index, expected)
                .await?;
            match name {
                "runtime_identity" | "inspection_clock" | "htlk_metadata" => check(count == 1)?,
                "inspection_runs" => inventory.runs = count,
                "inspection_headers" => inventory.boundaries = count,
                _ => {},
            }
        }
        check(!inventory.namespace.is_empty() && inventory.position >= 0)?;
        Ok(inventory)
    }

    async fn table(
        &mut self,
        name: &str,
        inventory: &mut Inventory,
        blobs: &Blobs,
        index: &Index<'_>,
        expected: Option<Option<Digest>>,
    ) -> Result<i64> {
        let mut count = 0;
        loop {
            let frame = self.next()?;
            if frame == [text("table"), text(name), Value::Integer(count)] {
                return Ok(count);
            }
            let [Value::Text(kind), Value::Map(row)] = frame.as_slice() else {
                return Err("missing row".into());
            };
            check(kind == name)?;
            match name {
                "runtime_identity" => inventory.namespace = string(row, "namespace")?.to_owned(),
                "inspection_clock" => inventory.position = number(row, "position")?,
                "graphs" => {
                    let graph =
                        ExecutableEnvelope::decode(bytes(row, "envelope")?, &Limits::default())?;
                    check(graph.fingerprint().to_string() == string(row, "fingerprint")?)?;
                    inventory
                        .object(
                            blobs,
                            index,
                            expected,
                            IndexKey::Origin(graph.fingerprint()),
                            bytes(row, "envelope")?,
                        )
                        .await?;
                },
                "checkpoint_payloads" => content(row, "payload", "payload_digest")?,
                "value_blobs" => {
                    content(row, "value_bytes", "blob_digest")?;
                    inventory
                        .object(
                            blobs,
                            index,
                            expected,
                            IndexKey::Evidence("value", string(row, "blob_digest")?),
                            bytes(row, "value_bytes")?,
                        )
                        .await?;
                },
                "graph_provenance" => content(row, "payload", "provenance_digest")?,
                "late_responses" => content(row, "payload", "content_digest")?,
                _ => {},
            }
            count += 1;
        }
    }
}

impl Inventory {
    async fn object(
        &mut self,
        blobs: &Blobs,
        index: &Index<'_>,
        expected: Option<Option<Digest>>,
        key: IndexKey<'_>,
        raw: &[u8],
    ) -> Result<()> {
        self.objects = Some(match expected {
            None => {
                let id = blobs.put(raw.to_vec()).await?;
                index.insert(self.objects, key, id).await?
            },
            Some(root) => {
                let root = root.ok_or("missing inventory")?;
                let id = index.get(root, key).await?.ok_or("missing object")?;
                check(blobs.get(id, Some(raw.len())).await? == raw)?;
                root
            },
        });
        Ok(())
    }
}

pub(super) type Row = Map;

pub(super) fn string<'a>(row: &'a Row, name: &str) -> Result<&'a str> {
    match row.get(name) {
        Some(Value::Text(value)) => Ok(value),
        Some(Value::Bytes(value)) => Ok(std::str::from_utf8(value)?),
        _ => Err("missing text".into()),
    }
}

pub(super) fn number(row: &Row, name: &str) -> Result<i64> {
    let Some(Value::Integer(value)) = row.get(name) else {
        return Err("missing integer".into());
    };
    Ok(*value)
}

pub(super) fn bytes<'a>(row: &'a Row, name: &str) -> Result<&'a [u8]> {
    let Some(Value::Bytes(value)) = row.get(name) else {
        return Err("missing bytes".into());
    };
    Ok(value)
}

pub(super) fn optional<'a>(row: &'a Row, name: &str) -> Result<Option<&'a str>> {
    if row.get(name) == Some(&Value::Null) {
        Ok(None)
    } else {
        Ok(Some(string(row, name)?))
    }
}

pub(super) fn content(row: &Row, name: &str, digest: &str) -> Result<()> {
    let raw = bytes(row, name)?;
    check(hash_bytes(raw).to_string() == string(row, digest)?)?;
    cbor::decode(raw, &Limits::default())?;
    Ok(())
}

//! A read-only transaction over an isolated source copy. Stream native SQL
//! integer, text, binary and null fields without lossy JSON conversion.
use super::{Archive, Map, Result, Value, check};
use postgres::{Client, fallible_iterator::FallibleIterator, types::Type};
use rusqlite::{Connection, OpenFlags, types::ValueRef};

// Runs and their decisions, current record heads and command identities are
// grouped separately below. Preserve all remaining evidence, even when it
// cannot be interpreted by the currently linked implementation.
pub(super) const TABLES: &[&str] = &[
    "runtime_identity",
    "inspection_clock",
    "graphs",
    "graph_provenance",
    "host_receipts",
    "value_blobs",
    "artifact_producers",
    "checkpoint_payloads",
    "outbox",
    "late_responses",
    "inspection_commits",
    "inspection_runs",
    "inspection_headers",
    "inspection_record_keys",
    "inspection_changes",
    "mcp_owners",
    "mcp_epochs",
    "mcp_interactions",
    "mcp_events",
    "mcp_receipts",
    "mcp_late_results",
    "mcp_url_interactions",
    "mcp_url_required_errors",
    "mcp_url_required_links",
    "mcp_url_receipts",
    "mcp_resource_subscriptions",
    "mcp_subscription_consumers",
    "mcp_subscription_operations",
    "mcp_received_tasks",
    "mcp_received_task_cancel_receipts",
    "mcp_remote_tasks",
];
pub(super) const PG_TABLES: &[&str] = &["htlk_metadata", "htlk_opaque_keys"];
pub(super) const SEQUENCES: &[&str] = &[
    "inspection_runs_run_number_seq",
    "inspection_record_keys_record_number_seq",
    "inspection_changes_change_id_seq",
    "mcp_epochs_epoch_seq",
    "mcp_events_sequence_seq",
];
const PG_LAYOUT: &str = "sha256:a11ac3fbe672de5b5af7e70090cdda09ed989476ffc596112c70dfc8ca41c3f2";
const RUN_TABLES: [(&str, &str); 3] = [
    (
        "journal",
        "SELECT j.*, h.position AS boundary_position FROM journal j LEFT JOIN inspection_runs r ON j.run_id=r.run_id LEFT JOIN inspection_headers h ON h.run_number=r.run_number AND h.sequence=j.sequence WHERE j.run_id=$1 ORDER BY j.sequence",
    ),
    (
        "records",
        "SELECT * FROM records WHERE run_id=$1 ORDER BY family, record_id",
    ),
    (
        "commands",
        "SELECT * FROM commands WHERE run_id=$1 ORDER BY command_id",
    ),
];

pub(super) enum Source {
    Sqlite(Connection),
    Postgres(Box<Client>),
}

impl Source {
    pub(super) fn open(backend: &str, input: &str) -> Result<Self> {
        match backend {
            "sqlite" => Self::sqlite(input),
            "postgres" => Self::connect(input, &std::env::var("HTLK_ARCHIVE_POSTGRES_URL")?),
            _ => Err("unknown layout".into()),
        }
    }

    fn sqlite(path: &str) -> Result<Self> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; BEGIN")?;
        let number = |sql| db.query_row::<i64, _, _>(sql, [], |r| r.get(0));
        check(
            number("PRAGMA application_id")? == 0x48544c4b && number("PRAGMA user_version")? == 20,
        )?;
        check(db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))? == "ok")?;
        check(number("SELECT count(*) FROM pragma_foreign_key_check")? == 0)?;
        Ok(Self::Sqlite(db))
    }

    pub(super) fn connect(schema: &str, url: &str) -> Result<Self> {
        check(
            (1..=63).contains(&schema.len())
                && schema
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_'),
        )?;
        let mut config: postgres::Config = url.parse()?;
        if config.get_ssl_mode() != postgres::config::SslMode::Disable {
            config.ssl_mode(postgres::config::SslMode::Require);
        }
        let tls = postgres_native_tls::MakeTlsConnector::new(native_tls::TlsConnector::new()?);
        let mut db = config.connect(tls)?;
        db.batch_execute(&format!("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL search_path=pg_catalog,\"{schema}\"; SET LOCAL row_security=off"))?;
        let metadata = db.query_one(
            "SELECT application,version,layout_digest FROM htlk_metadata",
            &[],
        )?;
        check(
            metadata.try_get::<_, &str>(0)? == "htlk.runtime.postgres"
                && metadata.try_get::<_, i64>(1)? == 7
                && metadata.try_get::<_, &str>(2)? == PG_LAYOUT,
        )?;
        Ok(Self::Postgres(Box::new(db)))
    }

    pub(super) fn export(&mut self, out: &mut Archive) -> Result<()> {
        for table in TABLES {
            self.copy(table, &format!("SELECT * FROM {table}"), out)?;
        }
        match self {
            Self::Sqlite(_) => {
                self.copy("sqlite_sequence", "SELECT * FROM sqlite_sequence", out)?
            },
            Self::Postgres(_) => {
                for table in PG_TABLES {
                    self.copy(table, &format!("SELECT * FROM {table}"), out)?;
                }
                for seq in SEQUENCES {
                    self.copy(
                        seq,
                        &format!(
                            "SELECT last_value,is_called::int::bigint AS is_called FROM {seq}"
                        ),
                        out,
                    )?;
                }
            },
        }
        self.runs(out)
    }

    fn copy(&mut self, table: &str, sql: &str, out: &mut Archive) -> Result<()> {
        let mut count = 0_i64;
        self.visit(sql, None, |row| {
            count = count.checked_add(1).ok_or("row limit")?;
            out.row(table, row)
        })?;
        out.frame(Value::Array(vec![
            super::text("table"),
            super::text(table),
            Value::Integer(count),
        ]))
    }

    fn runs(&mut self, out: &mut Archive) -> Result<()> {
        let mut cursor: Option<String> = None;
        loop {
            let sql = if cursor.is_none() {
                "SELECT * FROM runs ORDER BY run_id LIMIT 1"
            } else {
                "SELECT * FROM runs WHERE run_id>$1 ORDER BY run_id LIMIT 1"
            };
            let mut found = None;
            self.visit(sql, cursor.as_deref(), |row| {
                found = Some(id(&row)?.to_owned());
                out.row("runs", row)
            })?;
            let Some(run) = found else {
                break;
            };
            check(cursor.as_ref().is_none_or(|old| old < &run))?;
            for (table, sql) in RUN_TABLES {
                self.visit(sql, Some(&run), |row| {
                    check(id(&row)? == run)?;
                    out.row(table, row)
                })?;
            }
            cursor = Some(run);
        }
        Ok(())
    }

    fn visit(
        &mut self,
        sql: &str,
        run: Option<&str>,
        mut emit: impl FnMut(Map) -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Sqlite(db) => {
                let mut statement = db.prepare(sql)?;
                let mut rows = statement.query(rusqlite::params_from_iter(run))?;
                while let Some(row) = rows.next()? {
                    let mut fields = Vec::new();
                    for (i, name) in row.as_ref().column_names().enumerate() {
                        let value = match row.get_ref(i)? {
                            ValueRef::Null => Value::Null,
                            ValueRef::Integer(n) => Value::Integer(n),
                            ValueRef::Blob(b) => Value::Bytes(b.to_owned()),
                            ValueRef::Text(b) => Value::Text(std::str::from_utf8(b)?.to_owned()),
                            ValueRef::Real(_) => return Err("unsupported value".into()),
                        };
                        fields.push((name.to_owned(), value));
                    }
                    emit(Map::try_from_entries(fields)?)?;
                }
            },
            Self::Postgres(db) => {
                let mut rows = db.query_raw(sql, run.into_iter().map(str::as_bytes))?;
                while let Some(row) = rows.next()? {
                    let mut fields = Vec::new();
                    for (i, column) in row.columns().iter().enumerate() {
                        let value = match *column.type_() {
                            Type::INT8 => row.try_get::<_, Option<i64>>(i)?.map(Value::Integer),
                            Type::TEXT => row.try_get::<_, Option<String>>(i)?.map(Value::Text),
                            Type::BYTEA => row.try_get::<_, Option<Vec<u8>>>(i)?.map(Value::Bytes),
                            _ => return Err("unsupported value".into()),
                        };
                        fields.push((column.name().to_owned(), value.unwrap_or(Value::Null)));
                    }
                    emit(Map::try_from_entries(fields)?)?;
                }
            },
        }
        Ok(())
    }
}

pub(super) fn id(row: &Map) -> Result<&str> {
    match row.get("run_id") {
        Some(Value::Text(s)) => Ok(s),
        Some(Value::Bytes(b)) => Ok(std::str::from_utf8(b)?),
        _ => Err("missing run".into()),
    }
}

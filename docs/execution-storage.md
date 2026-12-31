# Portable execution storage: design decisions

This describes the target architecture. For the currently supported SQL stores,
see [runtime internals](runtime-internals.md#storage-operation-inventory).

## Experimental SQLite file per execution

With `sqlite` enabled, `store::ExecutionDirectory` opens an existing private
local directory. Each execution has its own SQLite database, WAL and writer.
The execution file contains its graph registration, artifacts, checkpoints,
receipts, journal, inspection history, leases and run-owned MCP state. This
prototype reuses the current SQL tables and bounded in-memory batching.
It requests `synchronous=FULL` and `fullfsync=ON` on execution connections.
Use `Store::open_full_sync` for the equivalent multi-run SQLite settings.

1. Call `for_start` with the host context, fingerprint and idempotency key.
   This trusted routing operation hashes the receipt scope, never the inputs.
   Register the executable on the returned store and use the regular runtime
   admission API with the same arguments. Admission checks authorization,
   binds the request digest and commits the run in that file alone.
2. Use one `execution::ExecutionPool` across the file-specific runtimes. It
   shares `workers` calculation threads and limits active engines to `max_runs`,
   with one coordinator per engine. Use `shutdown_and_confirm` before closing
   each store; this waits for its work without stopping unrelated engines.
3. Call `index` with the resulting store and run ID. `catalog.sqlite` contains
   only run IDs and file addresses. Indexing failure does not undo admission.
   Reconcile uncertain admission with the original arguments, never a new key.
   Even after receipt expiry, a file cannot admit a second run.
4. Page through `runs` for discovery. `reopen` checks the actual run before
   returning the store. Normal acquisition and recovery still apply. Each
   file has its own inspection positions and outbox offsets.
5. On restart, stop admission and `rebuild` the catalog before discovery.
   A crash between admission and indexing is recoverable by this scan.
   Close idle stores to release the directory's bounded execution slots.

Use one stable root for the whole idempotency domain. No transaction spans
files. Inputs must be local to the execution; do not share artifact handles,
owner ledgers or quotas across files. File loss is outside this prototype's
recovery model. Never remove an execution file or separate it from its WAL.
Backups and cross-host failover are deferred.

## Split the data by who can change it

| Data | Writer | Read path |
| --- | --- | --- |
| Proposed pure decisions and values | Fenced coordinator, in bounded memory | Only the same private proposal |
| Executables, provenance, values, journal batches, checkpoints, indexes and manifests | Immutable object writer | Authorized selection by exact object identity, optionally cached |
| Current heads, time, ownership, eligibility, receipts, reference arbitration and change positions | Transactional authority | Current read or pinned committed position |
| Searchable registration and run summaries, reporting totals, archive references | Optional asynchronous catalog consumer | Discovery with an explicit progress position |

The authority decides which immutable objects constitute a committed execution.
Publication first stores the dependencies, then atomically changes their accepted
references. Never hold a database transaction across an upload or provider call.
At acceptance, recheck the expected generation and all mutable predicates, including
time, authority, budgets, revision, producer and retention constraints. Compound
changes share one acceptance point. An ambiguous commit requires reconciliation
of the original identity before any effectful progress.

The catalog cannot contain graph contexts, journal bodies, raw errors, human
replies, provider payloads or artifact values. Only explicitly selected summaries
cross that boundary. Its outage delays reporting. Losing access to the authority
instead stops progress at required barriers, even when both roles share a server.

### Optional reporting

Reporting is off unless the host starts a `storage::catalog::CatalogWorker`.
Use a dedicated reporting database connection with a private schema and search
path. Initialize `PostgresCatalog::create` once, or use `PostgresCatalog::open`
to reconnect. Use the authority namespace and a stable, distinct consumer digest.
Drive `step` for a finite batch or run `run` on a separate task with a stop
channel. A failed delivery stops the consumer; reconnect and restart it.

`htlk_catalog_runs` stores opaque run keys, graph fingerprints, lifecycle,
committed counts, time, position and manifest/checkpoint references.
`htlk_catalog_registrations` stores fingerprints, inventory references and
source counts. Read `htlk_catalog_totals` for per-graph lifecycle counts and
`htlk_catalog_progress` for the reporting watermark. Compare its serial with
the authority serial, not the inspection position. A rebuild uses an empty
schema and replays the outbox from the beginning, even if the old consumer
had acknowledged later serials. Switch reporting readers after catch-up.

## Provider selection

Use a host-supplied immutable byte interface. Require bounded put, get, metadata
and deletion; range access, listing and conditional writes are optimizations.
Object identities are scoped to the storage namespace, not a bucket URL or a
local path. A provider with neither conditional create nor trustworthy immutability
needs an adapter that enforces those guarantees. A listing is never proof of
acceptance. Memory-only implementations support ephemeral tests.

For the Rust adapter, [Apache `object_store` 0.14.3](https://docs.rs/object_store/0.14.3/object_store/)
supports streaming responses, ranges, multipart uploads and create-only puts.
Its Rust 1.95 minimum fits the baseline Rust 1.98 toolchain and its dual
MIT/Apache-2.0 license fits the workspace. Its required `chrono` dependency
fails the workspace advisory gate ([RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html)).
Instead, `BlobProvider` accepts application implementations directly. The
optional `s3` feature accepts a configured AWS Rust SDK client and bucket.
The host supplies endpoint, credentials, retry and timeout settings. Qualify
create-only behavior and exact-byte readback per provider. Bound chunks before
allocation, abort incomplete uploads on failure, cap concurrent transfers and
translate errors without exposing provider paths or payloads.

For a filesystem deployment use a private local root and a single exclusive
authority owner. The [local adapter](https://docs.rs/object_store/0.14.3/object_store/local/struct.LocalFileSystem.html)
disables `fsync` by default and its directory synchronization is Unix-specific.
Durable operation requires qualifying file and directory synchronization, atomic
publication and restart after interruption on the selected filesystem. A successful
buffered write alone is insufficient. Multiple hosts should use a shared qualified
blob store and a PostgreSQL authority for compact transactional facts. Neither
configuration needs relational execution payloads.

## Compatibility and recovery

Keep a fixed routing assignment for each atomic workload, including retries,
callbacks and references. Local recovery requires the original authority and
all committed dependencies. Moving the objects alone is suitable for a verified
read-only export, not a transfer of execution authority. A controlled handoff
must quiesce the source and establish a higher fence before resumption.

Never open legacy SQL as a portable store or infer compatibility from `0.1`.
An explicit offline conversion needs a consistent cut of the
[non-journal evidence](runtime-internals.md#what-run-replay-does-not-restore),
content verification, and independent replay comparison. Preserve original
stores, fingerprints, deadlines, usage, uncertainty and protection. If an exact
implementation is unavailable, historical inspection may still be possible
but execution must fail closed. Do not switch writers while a conversion is
unverified.

### Archive a stopped SQL partition

Stop admission, schedulers, delivery workers and callback receivers. Drain work
with the original runtime or keep its authority offline for later reconciliation.
Take a consistent backup, including SQLite WAL state or PostgreSQL sequences.
Keep both the original and the compatible runtime. Run the following commands
on an isolated, restored copy in a private directory. `--quiescent` records
the operator's prerequisite; a read transaction cannot stop other writers.

```sh
cargo build --locked -p htlk-runtime --example legacy_archive --features sqlite,postgres
tool=target/debug/examples/legacy_archive
cut=$("$tool" export --quiescent sqlite backup.db cut.cbor)
```

For PostgreSQL, supply the read-only connection in `HTLK_ARCHIVE_POSTGRES_URL`
and use `postgres schema_name` instead of `sqlite backup.db`. The exporter
requires SQLite application `HTLK` version 20 or the exact PostgreSQL layout 7.
It streams one row at a time, including MCP and inspection tables. Each frame
is a four-byte big-endian length and a deterministic CBOR array, limited to
16 MiB including the row's wrapper. Preserve the printed digest independently
of the file. The archive contains protected data, including historical replies.

On Unix, import to a **new** directory and independently verify the result:

```sh
pin=$("$tool" import "$cut" cut.cbor history)
"$tool" verify "$pin" history
```

Check each exit status. Keep the root digest in trusted storage. On failure,
discard only the incomplete destination and investigate the source, limits
and supplied pins. Never pass the destination to an execution or collection
service. The archive contains the unchanged `evidence` file, immutable objects
and `root.cbor`. Its index uses stream `archive-index` in namespace `archive`,
with evidence keys `run` and `value` and executable origin keys. Each run
manifest selects a journal index preserving the original transaction boundaries.
Verification reads each segment back, replays it without dispatch, and compares
headers, fences, eligibility, records, revisions and command receipts. It checks
executable fingerprints and retained artifact values. Evidence outside replay
is byte-preserved, not reissued as live claims or permissions.

Start **new** work on a fresh partition with newly admitted executables and
distinct routing. Keep old request keys, pending calls and retries routed to
their original authority. The archive grants no lease and does not make an
uncertain operation safe to retry.

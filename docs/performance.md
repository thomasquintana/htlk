# Performance evaluation

The [release-mode driver](../examples/performance/main.rs) runs actual compiler,
runtime, and durable storage paths. The [campaign runner](../tools/performance.py)
runs one trial at a time and keeps raw CSV, stderr, per-trial JSON, and a context
file. Keep results per backend and hardware configuration.

## Reproduce a campaign

For a focused inspection comparison, run
`cargo test --release --locked --test runtime_native_inspection compare_native_and_direct_reads -- --nocapture`.
This uses one completed producer, one pin and the same grants for the direct
Inspector and the authored history, provenance and artifact examples. Direct
times cover each query or indicated group. Workflow times include start,
execution, durable publication and terminal polling (10 ms interval), excluding
compilation, registration and result verification. Output sizes count encoded
public values; journal sizes count canonical payloads, not database overhead.
Writes count acknowledged worker calls. The three self reads use separate runs.
Compare repeated trials on an idle machine; these are not latency assertions.

On macOS or Linux, use Python 3.11+, Rust, and Node.js for the local MCP
fixtures. For PostgreSQL, start a disposable database reachable only on loopback:

```console
docker run --rm -d --name htlk-perf --publish 127.0.0.1:55432:5432 --env POSTGRES_PASSWORD=htlk-perf --env POSTGRES_DB=htlk_perf postgres:18
export HTLK_PERF_POSTGRES_URL='host=127.0.0.1 port=55432 user=postgres password=htlk-perf dbname=htlk_perf sslmode=disable'
cargo build --locked --release --all-features --example performance
python3 tools/performance.py --suite smoke --trials 1 --output target/perf-smoke --postgres-container htlk-perf
python3 tools/performance.py --suite baseline --trials 3 --output target/perf-baseline --postgres-container htlk-perf
```

Use `--backend sqlite` to run without a database server, or `--backend postgres`
to test a dedicated deployment. Each trial initializes a fresh SQLite file or
PostgreSQL schema. SQLite scratch files are removed at exit. Removing the disposable
container removes the PostgreSQL test schemas. The optional `--postgres-container`
queries PostgreSQL statistics through `docker exec`; those statistics require an
otherwise idle database. The tool does not log the connection string.

For portable execution, use `--backend filesystem` on Unix or `--backend s3`
for the disposable loopback MinIO fixture (`HTLK_TEST_MINIO_PORT`, bucket
`htlk-conformance`, test credentials `htlk-test` / `htlk-disposable`) and
the PostgreSQL authority above. `--backend portable` runs both with the same
workload settings as their SQLite and PostgreSQL counterparts. Each trial uses
a new namespace; discard the fixture after the campaign. Use `--cases guards_8`
for eight skipped nodes and eight status-dependent evaluations. Use
`--pure-batch-steps 8` to exercise dependent decisions between barriers.

`run_publications` counts accepted physical run boundaries; compare with
logical journal lengths. Provider counters cover the whole process through
verification, including warm-up. PUT, HEAD and GET count provider calls before
SDK retries. Uploaded and downloaded bytes count object bodies; growth counts
only newly created bodies. Checkpoint and journal bytes classify those bodies
by the wire tags used in these fixtures. Control metadata, filesystem block
rounding, replication and transport headers are excluded.

With `--storage-samples N` (1–30), after taking those counters the portable
driver reopens up to N completed runs, re-exports their terminal checkpoints
and checks their roots, restored records and start receipts. Re-export includes
duplicate verification. Artifact samples resolve the same selected fixture
artifact with cold, warm and disabled decoded caches. The final CSV field on
these three sample types counts GETs, including index navigation. The driver
then drains the accumulated reporting lag in groups of 32 using a cursor-only
test sink, measuring projection and durable acknowledgment without a reporting
database. Process CPU and peak RSS include these diagnostics; workload latency
and provider counters exclude them.

The baseline sweeps worker and coordinator contention, scheduler polling, mixed
history reads, chain and fan-out/join shapes, loop feedback, host replies, distinct
16 KiB artifacts, fixed-rate arrivals, and native MCP transport with and without
a fixed peer delay. MCP workloads use the independent local Node peer and validate one
dispatch per run. The extended suite adds larger shapes, longer history, cache and
observer sensitivity, an empty-engine polling check, and shutdown/reopen at a
durable wait. Select cases with
`--cases` and use `--runs` to shorten a smoke/profile trial or extend an arrival-rate
trial. An overloaded trial can fail with the graph's ordinary execution deadline;
the runner records the failure, continues the sweep, and exits nonzero.

To run one workload with custom settings:

```console
target/release/examples/performance --help
target/release/examples/performance --backend sqlite --shape chain --nodes 8 --runs 256 --concurrency 16
target/release/examples/performance --backend postgres --runs 120 --rate 2 --observe-ms 10
```

## How to interpret the measurements

- **Latency** is wall time from planned arrival to first observation of a durable
  terminal header. A separate connection reads one bounded committed change feed
  and checks candidate root headers. This includes observation delay and actual
  storage contention. The journal timestamps give approximate initialization-to-lease
  and lease-to-terminal splits, not exact commit timing. The run CSV contains, in
  order: index, planned/sent/acknowledged/observed microseconds relative to the trial,
  both journal phase durations in milliseconds, and final journal sequence.
- **Scaling** uses both a fixed number of outstanding requests (closed loop) and
  fixed-rate arrivals that keep arriving while work is queued (open loop). Compare
  backlog at mid-offer and end-of-offer, completions/sec during the offer, and drain
  time. A short trial brackets saturation; establish a sustained service rate with
  longer repeated trials and a tail-latency/error budget. At very high rates, check
  `submit_lag_us` to detect a load generator falling behind its own schedule.
- **Correctness** is checked after the timed window: distinct run IDs, expected
  artifact values for every measured run, sampled bounded journal replay matching
  committed state, and idempotent start retries. The recovery case records lease
  wait, reopen-to-higher-fence, and reopen-to-success separately. It verifies that
  a fresh runtime accepts the same durable wait identity and publishes the expected
  reply. The existing crash campaigns qualify forced process failures.
- **Efficiency**: CPU and peak RSS cover the entire HTLK driver process, including
  warm-up, compile samples, observer, and verification. Operating-system child
  accounting can include reaped peer processes; it does not include the database
  server. SQLite growth is the net checkpointed file size.
  PostgreSQL schema bytes include tables, indexes, and bootstrap pages; WAL and
  transaction counters cover the whole isolated database process window. Watch
  both persisted size and WAL, since retained bytes and write traffic answer
  different questions. These are not allocator attribution or timed-phase CPU metrics.
- **Inspection** measures a pinned 32-header page and selected snapshot open after
  warm-up and at the end, and repeats the early pin after history grows. Replay is
  sampled separately; the mixed workload has independent discovery consumers.
  Compare pages with the same row counts when attributing historical-size effects.

Use repeated trials rather than one warm-up and one point estimate. Keep the
production durability settings, record storage/VM placement and PostgreSQL settings,
and vary observer frequency separately before assigning observed latency to the
engine. For a database profile, start the disposable PostgreSQL container with
`-c shared_preload_libraries=pg_stat_statements -c track_io_timing=on`, install the
`pg_stat_statements` extension in `htlk_perf`, then add `--postgres-statements`.
The runner resets statement counters before that trial. The server executor times
include lock waits during timed statements but do not capture all client/server
round trips. For runtime CPU attribution, attach a sampling profiler to the release
driver during a long trial and inspect the database process separately.

## PostgreSQL horizontal capacity

Use [the capacity runner](../tools/postgres_capacity.py) on a dedicated,
disposable PostgreSQL deployment. Keep production-like storage, network latency,
and durability settings. Build the release example as above and start with one
primary, then repeat against separate primaries if shared resources become the
limit. For example, with `HTLK_PERF_POSTGRES_URL` set as above:

```console
python3 tools/postgres_capacity.py --output target/capacity-balanced --sizes 1,2,4 --rates 2,4,8 --seconds 60 --trials 3 --p95-ms 1000 --parked-runs 24 --stats-container htlk-perf
```

- `shared`: one driver and execution engine, with the other processes running
  independent engines on the same schema. Admissions originate in the driver;
  the other engines discover work through normal reconciliation.
- `partitioned`: one driver and execution engine per schema on a single primary.
- `distributed`: the same independent schemas placed round-robin across separate
  primaries. Set one DSN environment variable per primary and pass each name with
  `--postgres-url-env`. Add `--topology distributed` and use sizes of at least two.
  If collecting stats, pass one `--stats-container` or `--stats-service` per DSN in
  the same order. A stats service is a libpq service pointing at the same database,
  with privileges to see benchmark sessions' activity (such as `pg_read_all_stats`).

The default sweep compares `shared` and `partitioned`. Run again with
`--hot-share 70` and a new output directory to route 70% of arrivals to one
partition, without changing the total arrival rate or graph mix. Tune `--mix-nodes`,
`--payload-bytes`, `--readers`, and `--parked-runs` to approximate your workload.
Supply the target `--p95-ms` and increase the offer window near saturation. With
parked runs, the offer and drain windows together are limited to 180 seconds to
leave room for setup and reply verification before saved deadlines. The example
uses synthetic workflows and runs all HTLK processes on the load-generator host.

`capacity.json` gives the highest **tested** aggregate arrival rate at which every
repeat, and every partition in each repeat, passed. A pass requires p95 time from
planned arrival to observed completion within budget, midpoint-to-end backlog
growth within `--max-backlog-growth`, and p95 submission lag within
`--max-submit-lag-ms`. Inspect raw samples when the generator falls behind, the
rate grid is coarse, or a cold partition has too few samples for a meaningful
tail estimate. A timed-out or otherwise invalid trial is `failed`; a verified
trial that misses a target is `over_slo`. The runner returns nonzero for failed
trials and still writes the report.

Each trial retains process CSVs and a `result.json` with per-partition and
aggregate goodput during the offer, backlog, drain time, and admission round-trip
latency (client-observed; includes runtime overhead). Optional PostgreSQL
diagnostics add sampled inspection-clock and other waits plus counter deltas
around offer and drain. Activity samples are point-in-time counts, not durations;
short waits can be missed. Counters can lag, WAL bytes cover the whole primary,
and database I/O timing requires `track_io_timing`. Compare the same profiling
settings across trials.

The `publication` totals aggregate acknowledged PostgreSQL publications across
all execution processes. Acquisition time includes the lock query round trip;
hold time starts when that query returns and ends at the guarded commit response.
These are client-observed averages, not exact server-side lock intervals.
Projection statement counts include the lock query but exclude COMMIT and driver
prepares. Setup and output/replay verification sit outside the measured workload.
The runner leaves its generated `htlk_perf_cap_*` schemas in the disposable
databases; remove those databases when finished.

## Execution storage baseline: `8f3c445`

Release build on Apple M4 Max, Rust 1.98.0, local SQLite files and PostgreSQL
18.7 in Docker on loopback. Run the setup above with statement profiling enabled,
then use a new output directory:

```console
python3 tools/performance.py --suite baseline --cases serial,chain_8,artifact_16k --runs 12 --trials 3 --output target/storage-baseline --postgres-container htlk-perf --postgres-statements
```

Each cell is the median of three trials. Each trial measures 12 arrivals after
8 SQLite or 4 PostgreSQL warm-ups. `serial` uses one outstanding request;
the other cases allow 16 on SQLite and 2 on PostgreSQL. Compare changes within
each configuration. The p95 is the maximum of 12 observations, not a tail SLO.

| Backend / case | Runs/s | p95 ms | Write calls/run | Write calls/node | Median journal entries/run | Stored checkpoint bytes/run |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SQLite serial | 82.45 | 12.76 | 10.05 | 10.05 | 10 | 8,024 |
| SQLite chain_8 | 63.59 | 188.70 | 38.05 | 4.76 | 38 | 32,757 |
| SQLite artifact_16k | 261.09 | 45.94 | 10.05 | 10.05 | 10 | 7,858 |
| PostgreSQL serial | 6.14 | 178.23 | 10.06 | 10.06 | 10 | 8,024 |
| PostgreSQL chain_8 | 1.29 | 3,130.84 | 38.06 | 4.76 | 38 | 32,912 |
| PostgreSQL artifact_16k | 6.58 | 365.91 | 10.06 | 10.06 | 10 | 8,013 |

| PostgreSQL case | Statement calls/run | Statement calls/node | Journal payload bytes/run | Value blob bytes/run |
| --- | ---: | ---: | ---: | ---: |
| serial | 782.94 | 782.94 | 10,252 | 17 |
| chain_8 | 2,414.19 | 301.77 | 41,605 | 17 |
| artifact_16k | 786.88 | 786.88 | 10,252 | 16,387 |

Divide `write_operations`, `checkpoint_stored_bytes` and PostgreSQL
`postgres_statements.total_calls` by all runs including warm-up, then divide
calls by 8 for the chain's per-node figure. Write calls count row-changing
operations on execution handles, not SQL statements. Statement totals include
the observer, setup, verification and profiling queries. Neither normalized
measure isolates a node or counts network round trips. For byte counts, use
the trial's `postgres_schema` as the search path before removing the container:

```sql
SELECT (SELECT count(*) FROM runs) AS runs,
       (SELECT sum(octet_length(payload)) FROM journal) AS journal_bytes,
       (SELECT sum(octet_length(value_bytes)) FROM value_blobs) AS value_bytes;
```

These are logical payload sizes, excluding indexes and WAL. The chain forwards
the same input; immutable value bytes are shared across producers. Increasing
the payload changes value storage without duplicating it inside every event.

## Portable execution comparison: `c661bd0`

On the same M4 Max, macOS 26.6.2 and Rust 1.98.0, the following comparison
used APFS, PostgreSQL 18.7 with synchronous commit, and loopback MinIO with
temporary memory-backed data. This measures the S3 protocol and shared
authority on one host. It does not measure production object durability or
WAN latency. Reporting was off. Both sides used the same release binary,
two workers and **eight** pure steps per batch. To repeat the primary sweep,
run the baseline command above with `--pure-batch-steps 8`, once with
`--backend both` and once with `--backend portable`, in separate directories.
Warm-up counts and concurrency match the baseline within each backend pair.

| Backend | Workload | Runs/s | p50 ms | p95 ms | SQL calls/run | Run publications/run |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| SQLite | serial | 81.75 | 12.2 | 13.2 | — | — |
| Filesystem | serial | 3.99 | 246.1 | 268.1 | 0 | 8 |
| SQLite | chain_8 | 116.86 | 90.3 | 102.7 | — | — |
| Filesystem | chain_8 | 2.54 | 4,524.0 | 4,729.7 | 0 | 11 |
| SQLite | artifact_16k | 260.93 | 45.9 | 46.0 | — | — |
| Filesystem | artifact_16k | 4.20 | 2,680.4 | 2,860.9 | 0 | 8 |
| PostgreSQL | serial | 7.48 | 131.1 | 149.2 | 741 | — |
| S3 + PostgreSQL | serial | 5.73 | 174.3 | 197.0 | 269 | 8 |
| PostgreSQL | chain_8 | 3.68 | 535.5 | 562.5 | 1,345 | — |
| S3 + PostgreSQL | chain_8 | 5.27 | 372.6 | 418.0 | 335 | 11 |
| PostgreSQL | artifact_16k | 7.95 | 251.4 | 274.0 | 737 | — |
| S3 + PostgreSQL | artifact_16k | 9.39 | 208.2 | 238.8 | 256 | 8 |

Each cell is the median of three 12-arrival trials. SQL calls use the
whole-process PostgreSQL counters above. Dashes indicate unmeasured values;
worker write calls and physical run publications are different counters.
The eight-node chain kept all 38 decisions and needed 11 portable run
publications. With both engines batching, the shared authority reduced SQL
calls by 75% and improved chain throughput by 43%. The serial single-node
case was slower. The local filesystem was substantially slower than SQLite
on every shape, even with grouped device flushes. Its explicit file,
directory and authority synchronization and many small objects make this
a poor substitution for SQLite where local throughput is the constraint.

For the additional shapes use `--cases guards_8,wide_8,loop_3,wait,http_0ms,mixed_reads`
with `--runs 4 --trials 1 --pure-batch-steps 8`. The cells below are **runs/s**
from individual short correctness trials. `mixed_reads` uses two additional
readers; `http_0ms` exercises MCP with zero configured peer delay.

| Workload | SQLite | Filesystem | PostgreSQL | S3 + PostgreSQL |
| --- | ---: | ---: | ---: | ---: |
| guards_8 | 89.09 | 1.71 | 2.55 | 2.84 |
| wide_8 | 70.63 | 1.37 | 1.84 | 1.96 |
| loop_3 | 71.88 | 1.18 | 1.80 | 2.33 |
| wait | 130.05 | 2.73 | 4.13 | 3.93 |
| http_0ms | 114.77 | 1.96 | 3.43 | 4.34 |
| mixed_reads | 174.67 | 4.52 | 7.74 | 7.32 |

All 60 trials completed verification. These short measurements include
observer contention and some concurrent development activity on the host.
Repeat with an isolated load generator before sizing a deployment.

### Resource costs and offline checks

These are medians from the same primary trials. Normalize whole-process
counts, bytes and CPU by all starts including warm-up. RSS is the process
peak in MiB. Independent medians can differ slightly from sums of rounded
components. Reads include the observer and verification; traffic here is
not a count of requests during a pure evaluation.

| Backend / workload | GET / HEAD / PUT | Received / sent KiB | Growth KiB | Journal / checkpoint KiB | CPU ms | RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Filesystem serial | 203 / 6 / 77 | 457 / 89 | 89 | 14.8 / 8.2 | 107 | 28.1 |
| Filesystem chain_8 | 418 / 9 / 213 | 1,140 / 321 | 321 | 54.7 / 31.7 | 201 | 32.3 |
| Filesystem artifact_16k | 231 / 6 / 77 | 643 / 121 | 105 | 14.8 / 8.2 | 89 | 28.9 |
| S3 serial | 199 / 6 / 77 | 456 / 89 | 89 | 14.8 / 8.2 | 92 | 35.8 |
| S3 chain_8 | 314 / 9 / 213 | 779 / 321 | 321 | 54.7 / 31.7 | 113 | 37.8 |
| S3 artifact_16k | 186 / 6 / 77 | 568 / 121 | 105 | 14.8 / 8.2 | 52 | 35.3 |

For comparison, chain CPU and peak RSS were 32 ms and 34.7 MiB with SQLite,
65 ms and 29.2 MiB with PostgreSQL. The portable chain created about 203
objects/run, including historical indexes and inventories. Fewer physical
publications do not imply fewer object operations.

Four additional trials used `--backend portable --cases chain_8,artifact_16k
--runs 6 --trials 1 --pure-batch-steps 8 --storage-samples 6`. Each terminal
re-export matched its committed digest. Times below are medians in ms, except
the last column, which shows the initial backlog in publications and the
total drain time in ms. The sink stored only its contiguous cursor.

| Backend / workload | Re-export | Decode | Checked reopen | Journal replay | Cold / warm / disabled | Backlog / drain |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Filesystem chain_8 | 10.30 | 0.22 | 0.70 | 2.67 | 0.25 / 0.13 / 0.22 | 155 / 1,521 |
| Filesystem artifact_16k | 10.24 | 0.16 | 0.54 | 1.46 | 0.27 / 0.10 / 0.23 | 113 / 961 |
| S3 chain_8 | 7.56 | 1.43 | 7.22 | 31.86 | 4.13 / 2.41 / 4.23 | 111 / 285 |
| S3 artifact_16k | 7.50 | 1.42 | 5.29 | 17.96 | 3.77 / 1.91 / 3.73 | 81 / 203 |

Every warm read saved two GETs: four became two on the chain and three
became one on the artifact workload. Selection and live retention checks
still apply. Opening the same early chain pin before and after history grew
took 0.18 and 0.17 ms locally, 4.06 and 4.16 ms on the shared partition
(eight samples per point). These small samples check the read paths, not
long-term storage growth or a latency guarantee.

### Qualification and cutover

The [paired correctness campaigns](testing.md#portable-execution-qualification)
exercise cases the timing trials cannot establish. With storage closed, the
resident reducer completed a producer and its dependent evaluation privately.
With storage available, single-step and batched executions agreed on decision
order, skipped dispatches and outputs. Abrupt filesystem worker termination
preserved the accepted response and left the unanswered unsafe intent
uncertain. The peer observed one call in each case. Two portable coordinators
recovered the same run for each duplicate start key. Inspection rejected
unauthorized reads and the change feed retained its pinned prefix on reopen.

### Optimized comparison: `70eadca`

**Keep SQL execution available.** The optimized shared path beat both the
original and newly paired PostgreSQL results on throughput and p95 for all
nine workloads. The local path missed both targets on all nine. Retirement
requires both measures to pass. Keep the original store and its compatible
runtime available for existing work.

The rerun used the same host, backend settings, workloads and sample counts
as `c661bd0`. To reproduce, use `--suite extended` with the explicit case
lists, run counts, trials, backends and batch size above. All 60 trials used
one clean release binary. Checks against the raw rows recomputed goodput and
nearest-rank planned-to-observed p95, including admission and queueing. Each
cell below is **runs/s / p95 ms**. The first three rows are medians of three
trials per metric. The other rows are single four-arrival trials; p95 is the
maximum in each short trial.

| Workload | SQLite | Filesystem | PostgreSQL | S3 + PostgreSQL |
| --- | ---: | ---: | ---: | ---: |
| serial | 81.78 / 13.2 | 7.79 / 140.8 | 7.79 / 142.9 | 11.25 / 113.1 |
| chain_8 | 118.93 / 100.9 | 4.99 / 2,405.2 | 3.73 / 552.2 | 10.08 / 226.1 |
| artifact_16k | 261.15 / 45.9 | 8.70 / 1,379.5 | 8.11 / 264.4 | 17.36 / 133.4 |
| guards_8 | 69.70 / 57.4 | 3.23 / 1,239.5 | 2.54 / 791.0 | 6.53 / 330.8 |
| wide_8 | 71.86 / 55.7 | 2.29 / 1,744.4 | 1.86 / 1,082.4 | 4.64 / 444.7 |
| loop_3 | 59.45 / 67.3 | 2.01 / 1,985.5 | 1.76 / 1,155.8 | 4.01 / 509.3 |
| wait | 120.38 / 33.2 | 5.79 / 690.7 | 4.56 / 522.0 | 8.69 / 242.3 |
| http_0ms | 85.20 / 46.9 | 3.83 / 1,043.2 | 3.58 / 1,117.6 | 7.89 / 507.2 |
| mixed_reads | 173.30 / 23.1 | 8.88 / 450.6 | 7.36 / 543.5 | 16.42 / 243.6 |

Independent uploads now overlap in groups of at most eight. Recent committed
dependencies can skip a colliding create after verifying the stored bytes.
Resident runs and inspection metadata are reused only at matching heads.
The shared chain still had 38 decisions and 11 run publications. GETs fell
from 314 to 159 per run. With combined authority writes, SQL calls averaged
286 per run versus 1,345 on paired PostgreSQL. Shared serial trial p95s were
113.1, 152.3 and 102.0 ms. The median clears the target, but individual
trials still vary. An earlier optimization run (`7ae7665`) included a
6,136 ms shared chain outlier and missed the shared serial p95 target.

Local commits group waiting writers and reuse synchronized directories.
The local chain nearly doubled throughput, but its p95 was still about 24
times SQLite's. Serial execution has no other arrival to share the cost of
its eight run publications. Each requires durable dependencies before the
authority pointer change and a durable pointer before acknowledgment.

To isolate those costs on this APFS volume, repeat the following sequence
50 times with two preopened files in one directory. Time four consecutive
4 KiB overwrites at offset zero, alternating files and changing the contents
each time. After each write, call POSIX `fsync` on the file and `F_FULLFSYNC`
on the directory. The four writes model just start and completion, excluding
graph execution, object creation and rename. The minimum was 15.87 ms,
median 16.00 ms and p95 18.03 ms. Even the minimum exceeded the paired
13.2 ms serial p95. Substituting directory `fsync` gave 0.16 ms median but
does not request the same device flush. SQLite used WAL `synchronous=FULL`
without enabling Apple's separate `fullfsync` pragma. These timings describe
the tested device and protocol, not a lower bound on other storage systems.

### Paired local log: `5039754`

The paired log improved local throughput on every workload, but **none of
the nine local workloads met the retirement gate**. Shared execution beat
both the original and paired PostgreSQL results on throughput and p95 for
all nine. Keep SQL execution available.

These 60 trials repeat the `70eadca` comparison with the same settings,
host and aggregation. Each cell is **runs/s / p95 ms**. Raw CSV checks
recomputed throughput and nearest-rank latency, and checked logical decision
and run publication counts for every primary trial.

| Workload | SQLite | Paired log | PostgreSQL | S3 + PostgreSQL |
| --- | ---: | ---: | ---: | ---: |
| serial | 81.21 / 13.2 | 31.96 / 44.1 | 7.69 / 145.8 | 11.41 / 101.2 |
| chain_8 | 130.13 / 92.2 | 24.13 / 497.3 | 3.73 / 547.5 | 9.86 / 255.2 |
| artifact_16k | 259.32 / 46.2 | 62.34 / 192.5 | 7.96 / 271.9 | 16.47 / 134.5 |
| guards_8 | 71.06 / 56.3 | 13.49 / 296.6 | 2.60 / 792.6 | 6.89 / 320.6 |
| wide_8 | 71.08 / 56.3 | 17.54 / 228.1 | 1.88 / 1,096.8 | 4.72 / 436.3 |
| loop_3 | 58.98 / 67.8 | 4.21 / 950.0 | 1.76 / 1,150.1 | 3.35 / 735.0 |
| wait | 120.09 / 33.3 | 15.23 / 262.7 | 4.57 / 652.6 | 9.28 / 252.2 |
| http_0ms | 88.36 / 45.3 | 14.97 / 267.1 | 3.46 / 1,155.1 | 7.78 / 514.1 |
| mixed_reads | 187.34 / 21.3 | 48.01 / 83.3 | 7.23 / 553.0 | 17.71 / 225.8 |

The filesystem benchmark now commits prepared bytes and authority together
with one full device flush per group. Serial and artifact runs retained ten
logical decisions in four publications each. The chain retained 38 decisions
in seven publications. Shared counts stayed at eight and eleven publications,
respectively. The serial run still crosses four separate barriers: start,
acquisition, the cut before a cold input read, and terminal publication.
Even the four-flush device probe above exceeded the serial target before
including execution and scheduling.

Acknowledgment waits for durable redo. Copying the bytes to individual
immutable objects continues in the background. The separately timed final
drain (`materialization_drain_us`) took a median 283 ms for serial, 988 ms
for the chain and 338 ms for the artifact workload **per trial**, outside
the completion interval. These short trials do not establish sustained
throughput once the bounded redo buffer fills.

### Combined local publications: `e72f079`

**Keep SQL execution available.** Serial throughput rose 91% and p95 fell
50% from `5039754`, but all nine local workloads still missed both SQLite
targets. Shared execution beat PostgreSQL on both measures in all nine cases.
Those conclusions hold against both the original and newly paired SQL runs.

The same 60-trial comparison used one clean release binary and the same
host, backends, workloads and eight-step limit. Cells show **runs/s / p95 ms**.
The first three rows report medians of three trials per metric. The remaining
rows each have one four-arrival trial, so p95 is the slowest arrival.

| Workload | SQLite | Combined local | PostgreSQL | S3 + PostgreSQL |
| --- | ---: | ---: | ---: | ---: |
| serial | 80.78 / 13.2 | 61.03 / 22.0 | 7.75 / 143.3 | 11.54 / 99.8 |
| chain_8 | 117.14 / 102.4 | 24.97 / 480.6 | 3.75 / 555.4 | 10.21 / 237.5 |
| artifact_16k | 269.71 / 44.5 | 110.27 / 108.8 | 8.02 / 272.7 | 17.77 / 122.5 |
| guards_8 | 69.11 / 57.9 | 15.41 / 259.5 | 2.49 / 813.1 | 6.61 / 335.4 |
| wide_8 | 71.59 / 55.9 | 17.42 / 229.6 | 1.87 / 1,077.2 | 4.69 / 439.2 |
| loop_3 | 59.02 / 67.8 | 7.05 / 567.7 | 1.77 / 1,147.8 | 4.30 / 492.8 |
| wait | 124.14 / 32.2 | 20.11 / 198.9 | 4.72 / 512.5 | 8.63 / 232.7 |
| http_0ms | 86.63 / 46.2 | 15.37 / 260.2 | 3.59 / 1,114.4 | 8.56 / 467.1 |
| mixed_reads | 174.35 / 22.9 | 91.53 / 43.7 | 7.25 / 551.4 | 17.55 / 227.9 |

For eligible starts, the first publication now includes the lease. The first
draft can reuse confirmed inline bytes after authorization, avoiding a write
before a cold read. The raw rows confirmed ten logical decisions in **two**
local publications for serial and artifact, down from four. The 38-decision
chain still required five execution batches after admission, down from seven
total publications to six. Shared publication counts stayed at 8, 11 and 8
for serial, chain and artifact. Each local group still waits for a full
device flush before acknowledgment.

Serial p95 ranged from 22.0 to 22.7 ms across trials. The chain improved
only 3.5% in throughput. It still created about 170 immutable objects per
run, including indexes and inventories, and median growth rose from 244 to
255 KiB per run. The median **final background drain per trial** was 219 ms
for serial, 987 ms for the chain and 248 ms for artifact. Drain is measured
separately from completion latency. The chain's drain was almost unchanged
from `5039754`; reducing publication count alone did little to reduce the
remaining object writes.

### One SQLite file per execution

The `execution` driver measures the opt-in `ExecutionDirectory` with a fixed
shared calculation pool. Compare `sqlite-full` for the same requested macOS
device flushes and `sqlite` for the original settings. Build once with
`cargo build --release --locked --features sqlite,postgres --example performance`.
No network database or object service is needed. Use a fresh output directory
per backend:

```sh
python3.12 tools/performance.py --backend execution --pure-batch-steps 8 \
  --cases serial,chain_8,artifact_16k,guards_8,wide_8,loop_3,wait,http_0ms,mixed_reads,parallel \
  --trials 3 --runs 32 --output target/per-execution
```

Use closed-loop arrivals within the connection and pool limits. Each arrival
creates a new file, registers the compiled executable, launches a supervisor,
starts the run and indexes its receipt. The observer reads that file's change
feed on the same connection. Mixed readers page through the catalog; the
multi-run baseline pages through inspection headers. Observed completion
includes indexing. Slot reuse waits for engine shutdown and file close; the
last close is reported separately. File setup, registration, indexing and
close samples are wall times and may overlap across runs.

After timing, the driver reopens every measured file by run ID, checks its
output, replays its journal and retries the original request. It verifies
the dispatch count and rebuilds the catalog. File growth includes warmup
files and the whole catalog; ordinary SQLite growth excludes its initial
empty schema. This compares deployment costs, not just graph computation.

#### Execution-file results: `80dc7c6`

**Keep the single database as the default.** With matching full device flush
requests, the isolated files delivered lower throughput on all ten workloads.
They reduced median p95 slightly on `wide_8` and `loop_3` only. Neither
workload met both targets. No S3, MinIO or PostgreSQL service participated.

One clean release binary on APFS (Apple M4 Max, macOS 26.6.2, Rust 1.98.0)
ran three rounds, rotating which backend went first. Each trial had eight
warmups and 32 measured executions with two calculation workers and up to
eight pure steps per batch. Concurrency was one for serial, four for HTTP
and sixteen otherwise. Cells show the medians of **runs/s / p95 ms** across
the three trials. The two right columns both request `fullfsync=ON`. The
original SQLite column uses `synchronous=FULL` without that additional
macOS setting; comparing only against it would conflate two changes.

| Workload | Original SQLite | Single DB, full flush | Per execution, full flush |
| --- | ---: | ---: | ---: |
| serial | 82.61 / 13.4 | 16.79 / 71.4 | 7.91 / 123.2 |
| parallel | 285.40 / 56.2 | 18.96 / 986.2 | 12.58 / 1228.3 |
| chain_8 | 118.45 / 136.1 | 12.78 / 1406.3 | 9.36 / 1671.0 |
| artifact_16k | 258.08 / 58.7 | 19.35 / 1002.0 | 11.95 / 1325.3 |
| guards_8 | 78.78 / 204.0 | 8.60 / 2006.4 | 7.34 / 2116.0 |
| wide_8 | 58.75 / 286.2 | 6.30 / 2728.9 | 5.84 / 2712.9 |
| loop_3 | 61.61 / 265.7 | 5.60 / 3019.6 | 5.28 / 2977.9 |
| wait | 140.71 / 120.0 | 11.92 / 1392.7 | 11.03 / 1393.5 |
| http_0ms | 87.08 / 47.2 | 9.13 / 483.3 | 6.78 / 605.9 |
| mixed_reads | 284.75 / 57.2 | 18.94 / 1018.5 | 12.50 / 1229.8 |

In the serial trials the median file setup took **36.46 ms**, runtime setup
and registration 14.69 ms, indexing 0.46 ms and shutdown/close 8.82 ms
(median of trial medians). Rebuilding all 40 routes took 25.36 ms outside
the timed window. Serial disk growth after close was **428.6 KiB/run**
including the catalog, versus 44.3 KiB/run of incremental growth in the
shared file. The isolated prototype creates the full current schema and
registers the executable for every run. These results do not establish
the cost of a compact schema or of reusing files across runs.

## Local baseline: `a3c751a`, 2026-11-19

Release profile, Rust 1.98.0, Apple M4 Max (14 cores, 36 GiB), macOS 26.6.2.
SQLite used a file on the local APFS volume with WAL and `synchronous=FULL`.
PostgreSQL 18.6 ran inside Docker Desktop (ARM64), reached over a localhost
published port, with `fsync`, `synchronous_commit`, and `full_page_writes` on and
128 MiB of shared buffers. These results characterize this deployment; repeat on
the intended PostgreSQL host/network before setting production limits. Latencies
are completion-observation times, rounded. The tabulated samples exclude warm-up.

### Durable one-node execution

| Backend | Load and scheduler | Runs | Runs/s | p50 | p95 | p99 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| SQLite | 1 outstanding, 2 workers | 256 | 44.6 | 23 ms | 35 ms | 37 ms |
| SQLite | 16 outstanding, 2 workers | 512 | 134.2 | 122 ms | 179 ms | 187 ms |
| SQLite | 16 outstanding, 4 workers | 512 | 144.4 | 111 ms | 177 ms | 177 ms |
| SQLite | 16 outstanding, 2 coordinators | 512 | 123.5 | 99 ms | 334 ms | 411 ms |
| SQLite | 16 outstanding, 2 ms polling | 512 | 109.8 | 156 ms | 211 ms | 222 ms |
| PostgreSQL | 1 outstanding, 2 workers | 24 | 2.68 | 370 ms | 400 ms | 405 ms |
| PostgreSQL | 16 outstanding, 2 workers | 48 | 0.64 | 24.74 s | 25.62 s | 25.72 s |
| PostgreSQL | 16 outstanding, 2 ms polling | 48 | 0.58 | 27.68 s | 27.96 s | 28.30 s |
| PostgreSQL | 16 outstanding, 2 coordinators | 48 | 1.43 | 8.46 s | 20.46 s | 21.21 s |

In these trials, raising concurrency to 16 helped SQLite throughput and hurt
PostgreSQL throughput. Reducing the scheduler interval from 20 ms to 2 ms hurt
loaded goodput on both. With two PostgreSQL discovery readers added at 16 outstanding,
an execution deadline expired; repeat that result under controlled background load
before assigning the entire effect to the readers. The PostgreSQL eight-node chain
and eight-way fan-out also exceeded their 60-second graph deadline in trials with
up to 12 outstanding runs. Three-run follow-ups at two outstanding completed, with
observed maxima of 5.47 s for the chain and 8.91 s for the fan-out. Small PostgreSQL
samples make the reported p99 an observed maximum, not a robust estimate of
production tails.
Two follow-up SQLite trials gave 44.2–45.8 runs/s at one outstanding and
141.2–143.5 runs/s at 16 outstanding. A separate PostgreSQL serial profile measured
2.62 runs/s.

### Fixed-rate capacity and resource costs

| Backend | Offered runs/s | Completions/s during offer | Backlog at midpoint → end | p95 | Drain |
| --- | ---: | ---: | ---: | ---: | ---: |
| SQLite | 50 | ~50 | 1 → 1 | 25 ms | 0.02 s |
| SQLite | 75 | 74–75 | 3 → 2–4 | 38 ms | 0.03–0.04 s |
| SQLite | 100 | 98–99 | 3 → 5–9 | 41–70 ms | 0.04–0.06 s |
| SQLite | 125 | 100–102 | 5 → 115–127 | 1.27–1.46 s | 1.26–1.39 s |
| SQLite | 150 | ~96 | 54 → 272 | 4.55 s | 3.69 s |
| SQLite | 300 | ~71 | 475 → 1,145 | 26.27 s | 26.00 s |
| SQLite | 600 | Trial failed on an execution deadline | — | — | — |
| PostgreSQL | 2 | 2.0 | 1 → 1 | 386 ms | 0.35 s |
| PostgreSQL | 4 | 0.8 | 6 → 13 | 10.75 s | 9.96 s |

The SQLite 75–125 rates were each repeated twice over five-second offer windows.
Backlog stayed small around 75–100 runs/s and grew substantially at 125 runs/s.
The PostgreSQL rate points were 16-run trials: 2 runs/s stayed on pace, while
4 runs/s saturated this setup. Neither result establishes a sustained production
capacity or latency SLO.

The 512-run SQLite workload retained 24.0 MiB including eight warm-up runs
(about 47 KiB per total run) and the driver used 4.64 CPU seconds and peaked at
30.8 MiB RSS. The 48-run PostgreSQL workload (plus four warm-up runs) had a
4.52 MiB schema including bootstrap overhead, 8.31 MiB of WAL over the process
window, and 47,476 database commits (including observer, control, and verification
transactions). The driver used 7.86 CPU seconds and peaked at 24.5 MiB RSS;
that excludes PostgreSQL server CPU and memory. The serial PostgreSQL trial had
6,155 commits for 24 runs plus four warm-up runs. These counters are for the whole
process window, so the difference is evidence of transaction amplification rather
than an exact count for the execution step alone.

### Compiler, history, and workflow shape

Warm medians on the host were 0.33 ms for the one-node source, 0.83 ms for an
eight-node chain, and 1.14 ms for the eight-way/join source. The worked decision
brief compiled in 7.71 ms standalone and 7.82 ms from its equivalent bundle
(including bundle parsing). One-node canonical document encoding took 13 µs;
independent executable verification took 9.52 ms and first registration took
10.28 ms on SQLite and about 21 ms on PostgreSQL. These are separate operations.

At 16 outstanding, the SQLite eight-node chain achieved 29.9 runs/s (777 ms p95),
an eight-way fan-out plus join achieved 17.4 runs/s (1.53 s p95), and a three-step
guarded loop achieved 25.1 runs/s (903 ms p95). The SQLite 16 KiB artifact case
grew to 16.4 MiB for 264 total runs (about 64 KiB/run); it should be compared with
the 16-byte case by storage footprint, since the two short throughput trials had
different run counts and storage conditions. In the parallel one-node cases,
median 32-header historical discovery took 0.24 ms on SQLite and 10.46 ms on
PostgreSQL, opening one pinned header took 0.02 ms and 1.28 ms respectively,
and one-run journal read plus replay took 0.12 ms and 2.63 ms.

The SQLite native MCP trials completed and verified 24 measured calls per
transport and delay setting. Without added peer delay, HTTP JSON and SSE both
had about 69 ms p95 and 65–66 runs/s at four outstanding. The 20 ms peer delay
increased p95 to 115 ms for HTTP JSON and 124 ms for SSE. The local stdio case
was slower (231 ms p95 without added delay); it includes starting a Node process
for each fresh run session. These measurements cover a single call per run over
a local fixture, not provider latency or long-lived session reuse.

Across three restart samples per backend, the median reopen-to-higher-fence was
13 ms on SQLite and 59 ms on PostgreSQL. Reopen-to-success through the preserved
wait was 49 ms and 374 ms respectively. With the deliberately short two-second
lease, the median separate lease wait was 2.00 s and 1.74 s respectively.
Production restart downtime also depends on the previous owner's lease expiry.

### SQLite history scaling

The 4,096-run, 16-outstanding SQLite trial averaged 23.2 runs/s and 1.38 s p95.
In successive groups of 1,024 observed completions it sustained 86.6, 32.8,
19.2, and 12.8 runs/s. It added 194 MiB to the checkpointed database, while
driver peak RSS was 29.0 MiB. The median 32-header discovery page was 0.24 ms,
close to the 512-run result. Re-reading the original eight-header pin went from
70 to 75 µs median. Execution slowed materially while those bounded reads held up.

A five-second process sample late in the trial found the busiest SQLite store
stack in `PreparedTransition::apply → check_references → expired`. The expiry
check filters `records` by `family` and `record_id`, while the SQLite primary key
leads with `run_id`. An independent SQLite 3.50.4 probe copied 49,248 generated
records from the benchmark. For a missing tombstone, the median lookup was
2.62 ms with a table scan and under 1 µs with a partial index on
`record_id WHERE family='tombstone'`. This validates the query-plan change in
isolation; it is not an end-to-end speedup estimate for HTLK's bundled SQLite.

With the SQLite indexes and the shared first-page scheduling probe, a repeat of
the 4,096-run case on the same host achieved **229.3 runs/s** (87.9 ms p95).
The four completion groups sustained 238.6, 210.5, 230.7 and 239.9 runs/s. This
single follow-up compares the combined changes, not the isolated index cost.

### Bottleneck priorities

1. **Reduce PostgreSQL round trips per unit of durable work.** Each store operation
   starts a transaction, acquires the schema advisory lock, and closes the
   transaction. It does that for reads as well. A separate 18-second activity
   sample around the 2 ms polling trial observed 35 advisory-lock waits and one
   WAL sync wait among 362 backend observations. The sample confirms contention;
   it does not attribute every millisecond. Profile cursor setup and the scheduler's
   repeated header/scope/invocation reads before changing the scope of the lock.
   In a separate `pg_stat_statements` profile of eight runs (plus four warm-up),
   PostgreSQL recorded 33,415 statements in the whole process window. The
   advisory-lock query alone was called 5,463 times and took 1.61 of 1.83 summed
   server executor seconds. The same workload with at most four active runs
   completed at 1.94 vs. 1.14 runs/s and reduced p95 from 7.00 s to 4.12 s.
2. **Reduce polling work as active runs grow.** Coalesce supervisory and deadline
   reads and test a lower coordinated-run limit. Evaluate a deadline-aware wake-up
   and targeted indexed due-work reads, preserving commit-time deadline checks and
   fenced recovery. Faster polling alone was counterproductive under load.
   With zero runs and no observer, the engine issued about 250 advisory-lock
   queries over five seconds at 20 ms polling versus 2,061 at 2 ms.
3. **Index SQLite's expiry lookup.** Re-run the 4,096-run trial with the candidate
   partial index and qualify the private-layout change. Keep the transaction-local
   expiry and duplicate/corruption checks. Measure the remaining write cost before
   changing historical projections; the pinned discovery measurements do not
   explain the observed execution slowdown.

## Mixed-workload qualification

Reproduce the release trial with `--suite extended --cases mixed` on each
backend. The workload offers one-node runs interleaved with chains and fan-out
joins, alongside two inspection consumers and a population of runs that have
already durably parked. Before resuming twelve sampled waits, it verifies that
every parked run has the same header and fence as before the measured arrivals.
Sampled replies must publish the expected output under a higher fence.

| Backend | Measured runs | Nodes in chain / fan-out width | Parked runs | Offered → completed runs/s | Peak backlog | p95 / p99 | Parked reply p95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SQLite | 512 | 24 | 256 | 40 → 39.93 | 7 | 75.7 / 96.6 ms | 14.0 ms |
| PostgreSQL 18 | 24 | 8 | 48 | 3 → 1.37 | 14 | 12.97 / 13.45 s | 227 ms |

Both trials completed and verified all measured runs. The local PostgreSQL
deployment accumulated 13 pending runs by the end of the offer and drained in
9.81 s. The SQLite trial checkpointed about 104 MiB of additional storage and
the driver peaked at 34.0 MiB RSS. The PostgreSQL trial recorded 27,405 commits
and 11.8 MiB of WAL over the entire process window (including setup, verification,
and readers), with 26.0 MiB driver RSS excluding the database server. These are
diagnostic trials at different offered loads and graph sizes, not a comparison
at equal load or a production SLO. PostgreSQL's small sample makes p99 the sample
maximum; reducing shared publication and database round trips remains important
for throughput on this deployment.

## Write reduction campaign

The mixed release workload above was repeated on each backend at each step of
the change. Use `--suite extended --cases mixed --trials 1` for the default
execution configuration and add `--pure-batch-steps 8` to reproduce the batched
trial. The final test kept the offered rates, graph sizes, parked population, and
inspection readers fixed for each backend.

| Runtime change | SQLite write operations | SQLite affected rows | PostgreSQL write operations | PostgreSQL affected rows | PostgreSQL WAL |
| --- | ---: | ---: | ---: | ---: | ---: |
| Instrumented baseline | 74,505 | 409,429 | 5,180 | 20,886 | 19.1 MiB |
| Read-only clock probes and ID blocks | 20,634 | 354,782 | 1,111 | 16,734 | 12.2 MiB |
| Plus batched pure eval | 10,884 | 364,077 | 874 | 16,986 | 13.8 MiB |
| Plus shared payloads and consolidated projections | 10,884 | 276,750 | 874 | 14,075 | 9.7 MiB |

Write operations are successful calls on execution handles that affected at least
one row, including parking, warm-up, replies and verification after engine launch.
Affected rows are driver counts and may account for triggers differently. WAL
is measured across the disposable PostgreSQL database for the entire process.
The final tallies normalize to 21.3 write operations per measured SQLite run and
36.4 per measured PostgreSQL run, down from 145.5 and 215.8. With 3,520 and 69
authored eval occurrences respectively in the measured runs, this is 3.09 and
12.67 operations per occurrence, down from 21.17 and 75.07. These ratios include
the surrounding workload in the numerator; they are not isolated node costs.

Shared checkpoint storage retained 18.12 MB against 25.05 MB of live and history
payload references on SQLite, and 0.81 MB against 1.20 MB on PostgreSQL. The gap
measures payload bytes eliminated relative to materializing each reference; it
excludes journals, indexes, digest keys and artifacts.

SQLite kept up with 40 arrivals/s in all four trials. PostgreSQL still built a
backlog at 3 arrivals/s: the final trial completed 1.21 runs/s with 13.87 s p95,
versus 1.26 runs/s with 14.16 s p95 at baseline. These single local trials show
less write traffic; they do not establish a throughput improvement. Repeat with
the intended workload and storage placement before choosing a batching limit.
The final PostgreSQL result includes the advisory-lock fix that prevents
receipt-only retries from generating WAL under synchronous replication.

### Guard-heavy recorded workflow

A paired offline replay of retail Task 104 (ALMA graph revision 060) used the
same NLT host, Linux amd64 container, recorded provider traffic, and
`pure_batch_steps=8` for both builds. The control used HTLK `e6fa8c1`; the
treatment used `6843653` with sibling batching, inspection-key reuse, and grouped
run-header, receipt and outbox writes.

| Measurement | Control | Treatment |
| --- | ---: | ---: |
| Cumulative SQLite WAL bytes | 762,584,832 | 559,125,304 |
| WAL sync calls | 5,127 | 3,225 |
| Published inspection positions | 4,704 | 2,900 |
| Retained guard records | 4,799 | 4,799 |
| Wall time | 73.10 s | 60.09 s |

Both runs matched 24 model calls, 19 retail calls, 11 customer waits and the
final report. WAL traffic fell 26.7%, and inspection positions fell 38.4%.
The WAL counter measures application writes to the WAL file, excluding database
checkpoint and device writes. These are single paired trials of one SQLite
workflow, not a PostgreSQL capacity estimate.

### Compact runtime rows on SQLite and PostgreSQL

A follow-up replayed the same Task 104 trace with `pure_batch_steps=8` against
`3d5e6ef` and `8dd45d6`. The recorded peers, waits, and final-report checks were
the same on both backends. The PostgreSQL pair used an isolated copy of the NLT
host selecting native PostgreSQL 16.15 on a dedicated Docker server. Each run
used a fresh schema on the direct Docker network and started after a checkpoint.
PostgreSQL WAL is the insert-LSN delta across the replay, including setup;
SQLite WAL is the counter described above.

| Measurement | SQLite control | SQLite compact | PostgreSQL control | PostgreSQL compact |
| --- | ---: | ---: | ---: | ---: |
| WAL bytes | 555,442,024 | 509,878,592 | 78,770,176 | 77,681,384 |
| Outbox rows | 7,101 | 2,819 | 7,479 | 3,447 |
| Command-table rows | 7,065 | 1,254 | 7,067 | 1,254 |
| Record history plus change-feed rows | 30,465 | 16,622 | 30,860 | 17,251 |
| Wall time | 57.68 s | 55.34 s | 700.48 s | 1,032.11 s |

All four replays matched 24 model calls, 19 retail calls, 11 customer waits, and
the final report. WAL fell 8.2% on SQLite and 1.4% on PostgreSQL. The compact
PostgreSQL replay took 47% longer in this single pair. These runs had no draining
outbox consumer; they measure write volume for one workflow and do not establish
a throughput improvement, the cause of the elapsed-time difference, or behavior
under concurrent load.

## Scheduler and artifact transaction campaign

Three release trials per case compared `a421dce` (control) with `beeb3ff` on
the M4 Max host and a dedicated PostgreSQL 18.6 Docker container. Both builds
used the default batching setting and local commit durability, with identical
arrivals, readers, and warm-up. The table reports medians of the three trials.
Throughput counts all completed runs over the measured window; backlog is
measured at the end of the offer.

| Backend and workload | Completed runs/s | Completion p95 | End backlog | Successful write operations |
| --- | ---: | ---: | ---: | ---: |
| SQLite, 75/s fixed rate | 75.03 → 74.95 | 16.58 → 16.69 ms | 1 → 1 | 4,225 → 3,842 |
| SQLite, 40/s mixed | 39.91 → 39.94 | 82.58 → 77.20 ms | 2 → 2 | 20,634 → 19,857 |
| PostgreSQL, 2/s fixed rate | 2.04 → 2.06 | 319.82 → 193.36 ms | 1 → 1 | 309 → 281 |
| PostgreSQL, 3/s mixed | 1.32 → 2.96 | 12.80 → 1.14 s | 14 → 2 | 1,112 → 1,031 |

PostgreSQL mixed trials fell from 25,245 to 8,406 commits (67%) and from
145,667 to 84,697 statement calls (42%) per process window, with all 24 offered
runs completing in every trial. WAL moved from 9.74 to 9.33 MiB. The five-second
empty-engine probe count went from 250 to 20 (92%) in sampled trials; SQLite
uses the same supervisor and its exact probe count was not collected. The
mixed parked-reply p95 moved from 254 to 188 ms on PostgreSQL and from 15.0 to
16.0 ms on SQLite. Counters include setup, parked runs, and verification;
PostgreSQL statement/commit counts also include readers. They measure workload
cost, not an isolated scheduler/control call count or a production capacity limit.

## PostgreSQL inspection publication batching

The local A/B used PostgreSQL 18.6 on Docker Desktop, with two HTLK processes,
four inspection readers, four parked runs, and an eight-node chain/fan-out mix.
Both builds collected publication timings; the control published each record
individually and the treatment used ordered batches. `pure_batch_steps` stayed
at 1. The two-schema case routed 70% of arrivals to one store. At 4 offered
runs/s, three 20-second offers of each configuration gave these medians:

| Topology | Projection calls per commit | Mean acquisition query | Mean hold through commit | Completions/s during offer | Completion p95 | Trials passing 1.5 s p95 and backlog target |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| One shared schema | 12.21 → 8.00 | 0.35 → 0.33 ms | 3.51 → 2.77 ms | 3.55 → 3.65 | 6.33 → 5.37 s | 0/3 → 0/3 |
| Two schemas, 70% hot | 12.21 → 8.00 | 0.25 → 0.24 ms | 3.88 → 2.55 ms | 3.60 → 3.90 | 5.86 → 1.01 s | 1/3 → 3/3 |

The bulk path reduced measured time after acquiring the clock in both layouts;
acquisition query time changed little. The shared schema still missed the
latency target. A separate 60-second pair on the two-schema layout sustained
3.97 completions/s with either build. Aggregate p95 fell from 1.95 to 1.08 s;
the hot schema's p95 fell from 2.55 to 1.14 s. Mean hold time fell from 3.82 to
2.58 ms, and treatment backlog stayed at two runs from midpoint to end. Short
follow-up offers at 5 and 6 runs/s on this layout missed the latency target on
both builds. Use a production-like rate sweep before setting a capacity limit.

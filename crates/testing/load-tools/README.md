# moor-model-checker

TLDR: Load, benchmark, and model-checking tools for scheduler/database concurrency and host-level
workloads.

Downstream uses:

- Leaf testing crate; no production crate should depend on it.
- Uses DB, kernel, runtime API, and ZeroMQ client crates to generate stress workloads and histories
  for external checkers.

## Load Testing Tools

Tools for testing the consistency and performance of the moor transaction system.

## list-append

A workload generator for Jepsen/Elle's `list-append` model, for checking snapshot isolation.
`--target` chooses what runs each transaction:

- `db` (default): one `moor_db` transaction, without the scheduler or VM. The workload retries
  commit conflicts itself.
- `scheduler`: one MOO eval task on an in-process scheduler, as a wizard. The scheduler retries
  commit conflicts by rerunning the task, up to its own retry limit; a task that aborts is recorded
  as `:fail`. This also covers the VM's property access and the scheduler's retry path.

### What it does

- Runs concurrent processes. Each issues transactions of one to `--max-txn-length` operations, each
  a read of a list property or an append of a unique integer to one. A transaction's operations run
  in one database transaction.
- Rotates keys: a key takes `--max-writes-per-key` appends, then a fresh key replaces it, so lists
  stay short. Keys are chosen with a skew, so the first few active keys see most of the contention.
- With `--target db`, retries a transaction on a commit conflict, up to `--max-retries` attempts. A
  transaction that never commits is recorded as `:fail`.
- Writes the history as EDN for [elle-cli](https://github.com/ligurio/elle-cli): an `:invoke` with
  `nil` reads when a transaction starts, and an `:ok` with the values read when it commits.

### Usage

#### Running directly

```bash
cargo run --bin list-append -- \
    --num-active-keys 10 \
    --num-concurrent-workloads 16 \
    --num-workload-iterations 2000 \
    --output-file workload.edn
```

Then check with elle-cli. CI builds it from a pinned commit (`ELLE_CLI_COMMIT` in
`.github/workflows/elle.yml`) and runs it on Java 21:

```bash
java -jar elle-cli-*-standalone.jar -m list-append -c snapshot-isolation workload.edn
```

#### With Docker

```bash
# From the workspace root
docker build -f Dockerfile.elle -t moor-elle-test .
docker run moor-elle-test
docker run -e NUM_ACTIVE_KEYS=5 -e NUM_CONCURRENT=8 -e NUM_ITERATIONS=500 moor-elle-test
docker run -e TARGET=scheduler -e NUM_ITERATIONS=500 moor-elle-test
```

`run-elle-test.sh` builds the image, runs it, and copies the history and Elle's output to
`elle-results/`. Set `CONSISTENCY_MODEL` to check another model.

### Parameters

- `--target`: What runs each transaction: `db` or `scheduler` (default: db)
- `--num-active-keys`: Keys open for operations at once (default: 5)
- `--max-writes-per-key`: Appends a key takes before it is replaced (default: 32)
- `--max-txn-length`: Maximum operations per transaction (default: 4)
- `--read-fraction`: Chance that an operation is a read (default: 0.5)
- `--num-concurrent-workloads`: Concurrent processes (default: 20)
- `--num-workload-iterations`: Transactions per process (default: 1000)
- `--max-retries`: Commit attempts before a `db`-target transaction fails (default: 100)
- `--output-file`: Where to write the EDN history (default: workload.edn)
- `--db-path`: Database directory (default: temporary)
- `--db-backend`: Storage backend to test: `fjall`, `redb`, `wal-redb`, or `alvar` (default: fjall)

### Expected Result

The database provides snapshot isolation, so elle-cli with `-c snapshot-isolation` should output:

```
workload.edn	true
```

Any other result indicates a consistency bug in the transaction system. Checked with
`-c serializable`, the history usually fails with `G2-item` (write skew). Snapshot isolation allows
write skew, so that failure is expected.

## storage-load-test

A storage-backend load and benchmark harness built directly against `TxDB`, `DatabaseConfig`, and
`StorageMaintenanceStats` (using `mimalloc`). It measures peak and settled rest-state RSS/VmHWM,
disk space amplification, `/proc/self/io` write amplification, write-pipeline backlog, WAL apply
latency, snapshot pinning, and cold reopen integrity across `fjall`, `redb`, `wal-redb`, and
`alvar`.

### Scenarios (`--scenario`)

- `startup`: Cold open and full snapshot export timing with baseline RSS and disk measurements.
- `overwrite-bloat`: Sustained overwrites of multi-MiB hot properties plus random background
  property writes (defaults to production pace: 12 MiB/min hot + 10 commits/s background; supports
  `--unthrottled`, `--duration-secs`, `--total-write-mb`, `--bg-targets`, and
  `--bg-value-max-bytes`).
- `snapshot-pinning`: Periodic held snapshot exports alongside sustained write load.
- `compaction-under-load`: Dead-data compaction alongside active writers plus an active-snapshot
  error-handling check.
- `list-append`: Repeated single-element appends to seeded multi-MiB lists (`--list-seed-kb`).
- `all`: Runs `startup`, `overwrite-bloat`, `snapshot-pinning`, and `compaction-under-load`.

Every scenario finishes with a cold reopen-and-verify pass comparing live property fingerprints
against expected state.

### World Sources

- **Synthetic (default):** Generates synthetic objects and optional bulk payloads
  (`--world-size-mb`, `--num-objects`, `--bg-props-per-object`).
- **`--seed-objdef-dir <PATH>`:** Imports an `objdef` core directory into a scratch database.
- **`--existing-db <PATH>`:** Copies an existing database directory into a scratch directory
  (refuses in-place or nested paths).

### Usage Examples

```bash
# Build once in release mode
cargo build --release -p moor-model-checker --bin storage-load-test

# Compare backends in isolated child processes on a synthetic world
./target/release/storage-load-test --compare --scenario overwrite-bloat --duration-secs 60

# Single-backend run on alvar with CSV telemetry
./target/release/storage-load-test \
    --db-backend alvar \
    --scenario overwrite-bloat \
    --bg-targets 2000 --bg-value-max-bytes 262144 --bg-commits-per-sec 200 \
    --hot-values 1 --hot-value-mb 1 --hot-mb-per-min 0 \
    --duration-secs 60 --wal-apply-interval-secs 2 \
    --summary-csv summary.csv --timeseries-csv timeseries.csv
```

### Key Backend & WAL Flags

- `--db-backend`: `fjall` (default), `redb`, `wal-redb`, or `alvar`
- `--fjall-propval-memtable-mb`: Override `object_propvalues` memtable size for `fjall`
- `--redb-durability`, `--redb-cache-size-mb`, `--redb-max-group-commits`,
  `--redb-sync-interval-ms`: `redb` tuning flags
- `--wal-commit-ack`: `async` or `durable` (`wal-redb` / `alvar`)
- `--wal-sync-interval-ms`, `--wal-apply-interval-secs`, `--wal-max-unapplied-mb`: WAL batching,
  apply cadence, and unapplied byte cap (`wal-redb` / `alvar`)
- `--summary-csv <PATH>` and `--timeseries-csv <PATH>`: Export machine-readable results

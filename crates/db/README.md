# moor-db

TLDR: Transactional persistent world-state storage for objects, properties, verbs, tasks, and
related database state.

Downstream uses:

- Used by `moor-kernel` and `moor-daemon` for runtime persistence.
- Used by import/export and tools such as `moor-textdump`, `moor-objdef`, `moorc`, and the load
  testing crates.
- Owns the database layer; scheduler policy, VM semantics, and network protocol handling belong
  elsewhere.

## Storage Backends

`MoorDB` keeps the active world state in memory for transactional execution and delegates durable
persistence, startup loading, and snapshot exports to a configured `DatabaseBackend`
(`--db-backend`):

- **`fjall` (default):** Embedded LSM-tree database (`provider/backends/fjall/`) through
  `KvDatabase` and `BatchWriter`.
- **`redb`:** Direct `redb 5.0` copy-on-write B-tree backend (`provider/backends/redb/`,
  `<db_dir>/world.redb`) with commit grouping in `BatchWriter` and serialized `compact_relations`.
- **`wal-redb`:** `moor-wal` write-ahead log coordinated by `WalCoordinator` (`provider/wal/`) in
  front of a chunked `RedbBackingStore` (`provider/backends/redb/backing_store.rs`,
  `<db_dir>/world.wal.redb`), with lock-free in-memory snapshot exports
  (`provider/in_memory_snapshot_loader.rs`).
- **`alvar`:** `moor-wal` + `WalCoordinator` in front of `moor-alvar` (`crates/alvar`, wired via
  `provider/backends/alvar.rs`, `<db_dir>/segments/`). See `crates/alvar/README.md` for on-disk
  format and GC details.

All backends enforce centralized directory format mismatch checks (`provider/backends/mod.rs`) so
opening a database directory with the wrong backend fails cleanly with `DatabaseOpenError::Format`.

## Key Persistence Modules

- `src/provider/codec.rs`: Shared `ValueCodec` / `EncodeValue` key and value serialization used by
  every storage backend.
- `src/provider/kv_store.rs`, `kv_provider.rs`: Backend-neutral `KvDatabase` / `KvPartition`
  dispatch and generic `KvProvider` for startup relation seeding and maintenance.
- `src/provider/in_memory_snapshot_loader.rs`: Zero-disk `SnapshotInterface` exporting checkpoints
  directly from the published in-memory `WorldStateSnapshot` across all storage backends.
- `src/provider/batch_writer/`: Async background encoding/persistence pipeline for direct KV
  backends (`fjall` and `redb`), including pending commit/byte backlog telemetry
  (`StorageMaintenanceStats`).
- `src/provider/wal/`: `BackingStore` / `BackingApplyTx` / `BackingSnapshot` traits
  (`backing_store.rs`), binary WAL codec (`codec.rs`), and `WalCoordinator` (`coordinator.rs`) for
  byte-bounded WAL admission, async/durable commit ack modes, batched sync intervals
  (`sync_interval_ms`, default 100 ms), coalesced background apply, and WAL trimming.
- `src/provider/backends/`: Peer storage engine implementations (`fjall/`, `redb/`, and `alvar.rs`).

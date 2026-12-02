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

- **`fjall` (default):** Embedded LSM-tree database via `KvDatabase` (`provider/kv_store.rs`).
- **`redb`:** Direct `redb 5.0` copy-on-write B-tree backend (`<db_dir>/world.redb`) with commit
  grouping in `BatchWriter` and serialized `compact_relations`.
- **`wal-redb`:** `moor-wal` write-ahead log coordinated by `WalCoordinator`
  (`provider/wal_coordinator.rs`) in front of a chunked `RedbBackingStore`
  (`<db_dir>/world.wal.redb`), with lock-free in-memory snapshot exports
  (`provider/in_memory_snapshot_loader.rs`).
- **`alvar`:** `moor-wal` + `WalCoordinator` in front of mooR's custom log-structured
  immutable-segment store (`provider/segment_store/`, `<db_dir>/segments/`). See
  `src/provider/segment_store/README.md` for on-disk format and GC details.

All backends enforce directory format mismatch checks so opening a database directory with the wrong
backend fails cleanly with `DatabaseOpenError::Format`.

## Key Persistence Modules

- `src/provider/kv_store.rs`: Unified `KvDatabase` / `KvPartition` / `KvSnapshot` abstraction across
  `fjall`, `redb`, and WAL-fronted backing stores.
- `src/provider/batch_writer.rs`: Async background encoding/persistence pipeline for `fjall` and
  `redb`, including pending commit/byte backlog telemetry (`StorageMaintenanceStats`).
- `src/provider/backing_store.rs`: `BackingStore` / `BackingApplyTx` / `BackingSnapshot` traits plus
  `RedbBackingStore`.
- `src/provider/wal_coordinator.rs` and `src/provider/wal_codec.rs`: WAL admission (byte-bounded),
  async/durable commit ack modes, batched sync intervals (`sync_interval_ms`, default 100 ms),
  coalesced background apply, and WAL trimming.
- `src/provider/segment_store/`: Custom `alvar` segment store (`SegmentStore`).

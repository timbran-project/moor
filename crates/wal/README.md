# moor-wal

TLDR: Standalone CRC32-framed segmented write-ahead log (WAL) for crash-safe commit durability.

Downstream uses:

- Used by `moor-db` (`WalCoordinator`) to record committed world-state transactions ahead of lazily
  applied backing stores (`wal-redb` and `alvar`).
- Kept independent of `moor-var` and `moor-db` so the log format, fsync ordering, and crash recovery
  can be tested in isolation.

## On-Disk Layout

A WAL directory holds exclusively locked (`flock`) segment files named `{first_version:020}.wal`
(created via `{first_version:020}.wal.tmp` and atomically renamed):

- **Segment header (64 bytes):** magic (`MOORWAL\0`), format version (`1`), flags (`0`), 128-bit
  `log_id` binding the WAL to its backing store, `first_version`, `prev_last_version`, and CRC32.
- **Records:** each record starts with a 24-byte header (`MWRC` commit or `MWSE` segment-end magic,
  `u32` payload length up to `u32::MAX` for large imports, `u64` commit version, header CRC32, and
  payload CRC32) followed by the payload bytes.

## Durability, Preallocation, and Recovery

- **Synced and unsynced appends:** `append_batch` writes and calls `fdatasync` immediately;
  `append_batch_unsynced` + `sync()` lets callers batch fsyncs on a timer (`sync_interval_ms`).
- **Fatal error latching:** Any write or sync failure latches the WAL read-only/fatal and refuses
  further appends so callers cannot advance past an unpersisted commit.
- **Zero-fill preallocation ahead:** `WalConfig::prealloc_step_bytes` (default 1 MiB; `0` disables)
  extends the active segment with zeroed pages in advance for small appends to avoid per-sync
  filesystem extent-allocation journal writes. Unused tail is truncated when sealing a segment.
- **Tail recovery:** During open, an all-zero 24-byte record header on the final segment ends replay
  cleanly (truncating any trailing unsynced bytes). Corruption or truncation in a non-final segment,
  or at or below `store_applied_version`, fails open with an error.
- **Trimming:** `trim_through(applied_version)` unlinks sealed segments whose highest version is
  `<= applied_version` once the backing store has durably applied them.

## Testing

`WalFs` and `WalFile` abstract all filesystem syscalls behind `OsWalFs` (production) and an
in-memory fault-injecting filesystem (`tests.rs`). Tests cover byte-by-byte truncation recovery,
segment-rotation crash windows, short writes, fatal write/sync latching, zero-fill preallocation,
and OS directory locking/trimming:

```bash
cargo test -p moor-wal
```

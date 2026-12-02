# segment_store (`alvar`)

TLDR: Custom log-structured, immutable-segment `BackingStore` implementing mooR's `alvar` storage
backend behind `moor-wal`.

Downstream uses:

- Used by `moor-db` when configured with `DatabaseBackend::Alvar` (`--db-backend alvar`).
- Sits behind `WalCoordinator` and `moor-wal`, which handle commit durability, WAL replay, and
  coalescing dirty keys into periodic apply batches.

## On-Disk Layout

Stored under `<db_dir>/segments/` (guarded by an advisory directory lock):

- **Segment files (`seg-{seg_id:020}.dat`):** immutable, write-once files written via `.dat.tmp`,
  `fdatasync`ed, renamed, and `fsync(dir)`ed:
  - `SegmentHeader` (64 bytes): magic (`MOORSEG\0`), format version, tier (`Small` or `Large`),
    `log_id`, `seg_id`, `applied_version`, and CRC32.
  - Sequence of `DataRecord` frames (28-byte header `MSDR` + key + value + CRC32) for `Put` and
    `Delete` (tombstone) entries.
  - Embedded `IndexBlock` trailer listing every record's key, kind, offset, and length so open and
    GC do not need to scan value payloads.
  - `SegmentFooter` (48 bytes, magic `MSEG`) storing index offset/length, record count, index CRC32,
    and total file length.
- **Dual-copy manifests (`MANIFEST.0` and `MANIFEST.1`):** magic (`MOORMNF\0`), generation,
  `log_id`, DB schema format version, `applied_version`, relation sequence numbers, `next_seg_id`,
  live segment list `(seg_id, tier, size_bytes)`, and CRC32. Open recovers from the higher valid
  generation and repairs a corrupt or lagging copy; if both copies are corrupt, open fails.

## Design Highlights

- **Size tiering:** Values `<= 4 KiB` write to `Small` segments; larger values write to `Large`
  segments so small metadata churn and multi-MiB blobs do not fragment the same files.
- **Bounded online GC:** Runs incrementally after apply cycles without blocking commits or reads:
  - Drops 100%-dead segments with zero copying.
  - Merges undersized segments across both tiers using 4-bucket geometric packing to bound file
    count.
  - Copy-compacts fragmented segments below the live-ratio trigger under an adaptive per-cycle
    budget and a dead-byte ceiling.
  - Prunes tombstones using older segments' `IndexBlock` trailers in `O(victim tombstones)` memory
    while retaining any tombstone that still shadows an older `Put`.
  - Defers file unlinks while readers, snapshots, or hard-link backups hold pins.
- **I/O efficiency and safety:**
  - Streams 4 MiB Linux `sync_file_range(SYNC_FILE_RANGE_WRITE)` hints while writing large segments
    to smooth out final `fdatasync` latency.
  - Coalesces adjacent live records separated by `<= 64 KiB` into contiguous `<= 4 MiB` `pread`s in
    `scan_all`, `scan_relation`, `SegmentSnapshot::scan_relation`, and GC copy-forward.
  - Maintains concurrent-read safety during GC by inserting new segments into `SegmentTable`,
    repointing `KeyDir`, and only then removing victims (and capturing `KeyDir` + `SegmentTable`
    together in `scan_relation`).
  - Latches a fatal error if a manifest commit fails so subsequent applies cannot reuse segment IDs
    or overwrite files referenced by an on-disk manifest copy.

## Module Map

- `format.rs`: Binary encoding/decoding and CRC32 framing for headers, records, index trailers,
  footers, and manifests.
- `fs.rs`: `StoreFs` / `StoreFile` traits, `OsStoreFs` (`pread`/`pwrite`, `fdatasync`,
  `sync_file_range`, `fsync(dir)`, `hard_link`, `flock`), and power-loss `MemStoreFs` (separating
  dirty vs. synced file bytes and pending vs. durable directory entries).
- `store.rs`: `SegmentStore`, `SegmentApplyTx`, `SegmentSnapshot`, `BackingStore` implementation,
  GC/packing/tombstone pruning, and hard-link backup support.
- `tests.rs`: Deterministic fault-injection and power-loss crash sweeps across all apply/GC
  syscalls, partial manifest failure latching, concurrent reader-vs-GC stress tests, coalesced-read
  assertions, and multi-seed fault-injected randomized model equivalence tests.

```bash
cargo test -p moor-db segment_store
cargo test -p moor-db --test wal_segment_backend
```

# moor-alvar

TLDR: Standalone log-structured, immutable-segment key-value store (`AlvarStore`) with dual atomic
manifests, size-tiered segments, and bounded online GC.

Downstream uses:

- Used by `moor-db` (`provider/backends/alvar.rs`) behind `moor-wal` when configured with
  `DatabaseBackend::Alvar` (`--db-backend alvar`).
- Generic over `TableId` (`u8`) and opaque manifest `user_meta` bytes with no dependency on
  `moor-var` or `moor-db`, so other stores (or standalone tools) can use it directly and test its
  on-disk format and crash recovery in isolation.

## On-Disk Layout

Stored directly inside the configured store directory (e.g. `<db_dir>/segments/` for `moor-db`),
guarded by an advisory directory lock (`flock`):

- **Segment files (`seg-{seg_id:020}.dat`):** immutable, write-once files written via `.tmp`,
  `fdatasync`ed, renamed, and `fsync(dir)`ed:
  - `SegmentHeader` (64 bytes): magic (`MOORSEG\0`), format version, tier (`Small` or `Large`),
    `log_id`, `seg_id`, `applied_version`, and CRC32.
  - Sequence of `DataRecord` frames (28-byte header `MSDR` + `ValueCodec` + key + stored value +
    CRC32) for `Put` and `Delete` (tombstone) entries tagged by `TableId`.
  - Embedded `IndexBlock` trailer (optionally LZ4-compressed) listing every record's table, key,
    kind, offset, and stored length so open and GC do not need to scan value payloads.
  - `SegmentFooter` (48 bytes, magic `MSEG`) storing index offset/length, record count, index CRC32,
    index `ValueCodec`, and total file length.
- **Dual-copy manifests (`MANIFEST.0` and `MANIFEST.1`):** magic (`MOORMNF\0`), generation,
  `log_id`, caller `schema_version`, `applied_version`, opaque caller `user_meta`, `next_seg_id`,
  live segment list `(seg_id, tier, size_bytes)`, and CRC32. Open recovers from the higher valid
  generation and repairs a corrupt or lagging copy; if both copies are corrupt, open fails.

## Design Highlights

- **Size tiering:** Values `<= 16 KiB` (configurable via `AlvarConfig::tier_threshold_bytes`) write
  to `Small` segments; larger values write to `Large` segments so small metadata churn and multi-MiB
  blobs do not fragment the same files.
- **Per-record and index LZ4 compression:** Enabled by default (`AlvarCompression::Lz4`,
  `compression_min_bytes = 1024`). Values and `IndexBlock` trailers at or above the threshold are
  stored LZ4-compressed only when compression saves at least 12.5% and 64 bytes; smaller or
  incompressible payloads stay raw (`ValueCodec::None`, preserving zero-copy `ByteView` point
  reads). Copying GC moves verified raw records verbatim without decompressing or recompressing
  them.
- **Bounded online GC:** Runs incrementally after apply commits without blocking readers:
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
    `scan_all`, `scan_table`, `AlvarSnapshot::scan_table`, and GC copy-forward.
  - Maintains concurrent-read safety during GC by inserting new segments into `SegmentTable`,
    repointing `KeyDir`, and only then removing victims (and capturing `KeyDir` + `SegmentTable`
    together in `scan_table`).
  - Latches a fatal error if a manifest commit fails so subsequent applies cannot reuse segment IDs
    or overwrite files referenced by an on-disk manifest copy.

## Module Map

- `src/format.rs`: Binary encoding/decoding and CRC32 framing for headers, records, index trailers,
  footers, and manifests.
- `src/fs.rs`: `StoreFs` / `StoreFile` traits, `OsStoreFs` (`pread`/`pwrite`, `fdatasync`,
  `sync_file_range`, `fsync(dir)`, `hard_link`, `flock`), and power-loss `MemStoreFs` (separating
  dirty vs. synced file bytes and pending vs. durable directory entries).
- `src/store.rs`: `AlvarStore`, `AlvarApplyTx`, `AlvarSnapshot`, GC/packing/tombstone pruning, and
  hard-link backup support.
- `src/tests.rs`: Deterministic fault-injection and power-loss crash sweeps across all apply/GC
  syscalls, partial manifest failure latching, concurrent reader-vs-GC stress tests, coalesced-read
  assertions, and multi-seed fault-injected randomized model equivalence tests.

```bash
cargo test -p moor-alvar
```

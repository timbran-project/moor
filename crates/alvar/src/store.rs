// Copyright (C) 2026 Ryan Daum <ryan.daum@gmail.com> This program is free
// software: you can redistribute it and/or modify it under the terms of the GNU
// Affero General Public License as published by the Free Software Foundation,
// version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
// FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more
// details.
//
// You should have received a copy of the GNU Affero General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

//! Log-structured immutable-segment backing store (`AlvarStore`).

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use ahash::{AHashMap, AHashSet};
use byteview::ByteView;
use parking_lot::{Mutex, RwLock};
use rand::Rng;
use tracing::{info, warn};

use crate::{
    format::{
        IndexEntry, MANIFEST_0_NAME, MANIFEST_1_NAME, Manifest, ManifestSegment, RECORD_HEADER_LEN,
        RecordKind, SEGMENT_FOOTER_LEN, SEGMENT_HEADER_LEN, SegmentFooter, SegmentHeader,
        SegmentTier, TableId, ValueCodec, decode_index_block, decode_index_block_borrowed,
        decode_record, decompress_lz4_into, decompress_lz4_to_byteview, encode_index_entry_into,
        encode_record_header, encode_record_into, is_tmp_file, parse_segment_file_id,
        segment_file_name, segment_tmp_file_name, try_compress_lz4_into,
    },
    fs::{OsStoreFile, OsStoreFs, StoreFile, StoreFs, read_exact_at, write_all_at},
};

const WRITE_FLUSH_BUFFER_BYTES: usize = 256 * 1024;
const STREAM_WRITEBACK_HINT_BYTES: u64 = 4 * 1024 * 1024;
const COALESCE_MAX_GAP_BYTES: u64 = 64 * 1024;
const COALESCE_MAX_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const HARD_CEILING_MIN_DEAD_BYTES: u64 = 256 * 1024 * 1024;

/// Callback invoked for each `(key, value)` pair during a single-table scan.
pub type ScanVisitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> Result<(), String>;

/// Callback invoked for each `(table, key, value)` tuple during a single-pass full scan.
pub type ScanAllVisitor<'a> = &'a mut dyn FnMut(TableId, &[u8], &[u8]) -> Result<(), String>;

/// Error returned when opening or validating an [`AlvarStore`].
#[derive(Debug, thiserror::Error)]
pub enum AlvarError {
    #[error("alvar storage error at {path:?}: {detail}")]
    Format { path: PathBuf, detail: String },
}

/// Persistent metadata stored atomically in the manifest alongside the last durable apply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AlvarMeta {
    pub schema_version: String,
    pub log_id: [u8; 16],
    pub applied_version: u64,
    pub user_meta: Vec<u8>,
}

/// Payload compression strategy for newly written [`AlvarStore`] segments.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AlvarCompression {
    /// Store all values and index blocks uncompressed.
    None,
    /// LZ4-compress values and index blocks at or above `compression_min_bytes` when compression
    /// saves at least 12.5% and 64 bytes; incompressible payloads fall back to raw storage.
    #[default]
    Lz4,
}

/// Tuning and schema parameters for [`AlvarStore`].
#[derive(Clone, Debug)]
pub struct AlvarConfig {
    /// Number of logical tables (`TableId` values `0..table_count`, must be `>= 1`).
    pub table_count: u8,
    /// Schema version string verified on open and written into new manifests.
    pub schema_version: String,
    /// Initial opaque caller metadata stored in the manifest on fresh creation.
    pub initial_user_meta: Vec<u8>,
    /// Values `<= tier_threshold_bytes` go to `Small` segments; larger values go to `Large`.
    pub tier_threshold_bytes: usize,
    /// Target maximum byte size when packing or rewriting segments during GC.
    pub target_segment_bytes: u64,
    /// Segments smaller than this are eligible for 4-bucket geometric packing.
    pub pack_size_bytes: u64,
    /// Number of segments in one geometric size bucket that triggers packing that bucket.
    pub pack_bucket_trigger: usize,
    /// Live byte ratio (`live_bytes / data_bytes`) below which a segment is eligible for GC.
    pub gc_live_ratio: f64,
    /// Minimum dead bytes in a `Small` segment before fragmentation GC selects it.
    pub gc_min_reclaim_small_bytes: u64,
    /// Minimum dead bytes in a `Large` segment before fragmentation GC selects it.
    pub gc_min_reclaim_large_bytes: u64,
    /// Minimum live-byte rewrite budget per background GC pass.
    pub gc_min_budget_bytes: u64,
    /// Adaptive multiplier applied to newly created dead bytes per apply cycle.
    pub gc_catchup_factor: f64,
    /// New tombstones (or retained tombstones after 8 dropped segments) before index-assisted prune.
    pub tombstone_prune_threshold: u64,
    /// Compression codec for newly written values and segment index blocks.
    pub compression: AlvarCompression,
    /// Minimum uncompressed byte length before attempting compression.
    pub compression_min_bytes: usize,
}

impl AlvarConfig {
    pub fn new(table_count: u8, schema_version: impl Into<String>) -> Self {
        Self {
            table_count,
            schema_version: schema_version.into(),
            ..Self::default()
        }
    }
}

impl Default for AlvarConfig {
    fn default() -> Self {
        Self {
            table_count: 1,
            schema_version: "1.0.0".to_string(),
            initial_user_meta: Vec::new(),
            tier_threshold_bytes: 16 * 1024,
            target_segment_bytes: 64 * 1024 * 1024,
            pack_size_bytes: 32 * 1024 * 1024,
            pack_bucket_trigger: 8,
            gc_live_ratio: 0.50,
            gc_min_reclaim_small_bytes: 4 * 1024 * 1024,
            gc_min_reclaim_large_bytes: 16 * 1024 * 1024,
            gc_min_budget_bytes: 32 * 1024 * 1024,
            gc_catchup_factor: 1.5,
            tombstone_prune_threshold: 50_000,
            compression: AlvarCompression::Lz4,
            compression_min_bytes: 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct KeyLoc {
    seg_id: u64,
    record_offset: u64,
    record_bytes: u32,
    val_len: u32,
}

struct SegmentEntry<F: StoreFile> {
    seg_id: u64,
    tier: SegmentTier,
    size_bytes: u64,
    data_bytes: u64,
    index_offset: u64,
    index_len: u64,
    record_count: u64,
    index_crc32: u32,
    index_codec: ValueCodec,
    file: Arc<F>,
    live_bytes: AtomicU64,
    live_records: AtomicU64,
    tombstones: AtomicU64,
    tombstone_bytes: AtomicU64,
}

impl<F: StoreFile> SegmentEntry<F> {
    fn dead_put_bytes(&self) -> u64 {
        let live = self.live_bytes.load(Ordering::Relaxed);
        let tomb = self.tombstone_bytes.load(Ordering::Relaxed);
        self.data_bytes.saturating_sub(live.saturating_add(tomb))
    }

    fn live_ratio(&self) -> f64 {
        if self.data_bytes == 0 {
            return 0.0;
        }
        self.live_bytes.load(Ordering::Relaxed) as f64 / self.data_bytes as f64
    }

    fn reclaimable_ratio(&self) -> f64 {
        if self.data_bytes == 0 {
            return 1.0;
        }
        let dead = self.dead_put_bytes();
        let tomb = self.tombstone_bytes.load(Ordering::Relaxed);
        (dead.saturating_add(tomb)) as f64 / self.data_bytes as f64
    }
}

type KeyDirVec = Vec<RwLock<AHashMap<Box<[u8]>, KeyLoc>>>;
type TableKey = (TableId, Box<[u8]>);

fn new_key_dir(table_count: usize) -> KeyDirVec {
    (0..table_count)
        .map(|_| RwLock::new(AHashMap::new()))
        .collect()
}

struct MutableMeta {
    manifest: Manifest,
    fatal_error: Option<String>,
    new_tombstones_since_prune: u64,
    segments_dropped_since_prune: u64,
    gc_cycles: u64,
    tombstone_prune_runs: u64,
    pack_budget_carry: u64,
    unlink_pins: usize,
    deferred_unlinks: Vec<PathBuf>,
}

struct AlvarStoreInner<FS: StoreFs> {
    fs: FS,
    segments_dir: PathBuf,
    _dir_lock: FS::DirLock,
    config: AlvarConfig,
    key_dir: KeyDirVec,
    segments: RwLock<BTreeMap<u64, Arc<SegmentEntry<FS::File>>>>,
    disk_bytes: AtomicU64,
    /// Serializes apply transactions, GC cycles, manifest writes, and backup pinning.
    write_lock: Mutex<()>,
    meta: Mutex<MutableMeta>,
}

impl<FS: StoreFs> AlvarStoreInner<FS> {
    fn validate_table(&self, table: TableId) -> Result<usize, String> {
        let idx = table as usize;
        if idx >= self.key_dir.len() {
            return Err(format!(
                "alvar table id {table} out of range (table_count = {})",
                self.key_dir.len()
            ));
        }
        Ok(idx)
    }
}

/// Drop-in log-structured immutable-segment key-value store (`alvar`).
pub struct AlvarStore<FS: StoreFs = OsStoreFs> {
    inner: Arc<AlvarStoreInner<FS>>,
}

impl<FS: StoreFs> Clone for AlvarStore<FS> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Guard deferring physical unlinking of GC victim files while a live backup copies them.
pub struct UnlinkPinGuard<FS: StoreFs = OsStoreFs> {
    inner: Arc<AlvarStoreInner<FS>>,
}

impl<FS: StoreFs> Drop for UnlinkPinGuard<FS> {
    fn drop(&mut self) {
        let to_unlink = {
            let mut meta = self.inner.meta.lock();
            meta.unlink_pins = meta.unlink_pins.saturating_sub(1);
            if meta.unlink_pins == 0 {
                std::mem::take(&mut meta.deferred_unlinks)
            } else {
                Vec::new()
            }
        };
        if !to_unlink.is_empty() {
            self.inner.unlink_paths_or_requeue(to_unlink);
        }
    }
}

impl AlvarStore<OsStoreFs> {
    /// Open or create an `AlvarStore` directly inside `store_dir` using OS I/O.
    pub fn open(store_dir: &Path, config: AlvarConfig) -> Result<(Self, bool), AlvarError> {
        Self::open_with_fs(store_dir, OsStoreFs, config)
    }
}

impl<FS: StoreFs> AlvarStore<FS> {
    /// Open or create an `AlvarStore` inside `store_dir` using a custom [`StoreFs`] and [`AlvarConfig`].
    pub fn open_with_fs(
        store_dir: &Path,
        fs: FS,
        config: AlvarConfig,
    ) -> Result<(Self, bool), AlvarError> {
        let segments_dir = store_dir.to_path_buf();
        if config.table_count == 0 {
            return Err(AlvarError::Format {
                path: segments_dir,
                detail: "alvar table_count must be at least 1".to_string(),
            });
        }

        fs.create_dir_all(&segments_dir)
            .map_err(|e| AlvarError::Format {
                path: segments_dir.clone(),
                detail: format!("failed to create segments directory: {e}"),
            })?;
        let dir_lock = fs.lock_dir(&segments_dir).map_err(|e| AlvarError::Format {
            path: segments_dir.clone(),
            detail: format!("failed to lock segments directory: {e}"),
        })?;

        let m0_path = segments_dir.join(MANIFEST_0_NAME);
        let m1_path = segments_dir.join(MANIFEST_1_NAME);
        let m0_exists = fs.exists(&m0_path);
        let m1_exists = fs.exists(&m1_path);

        let dir_entries = fs.list_dir(&segments_dir).map_err(|e| AlvarError::Format {
            path: segments_dir.clone(),
            detail: format!("failed to list segments directory: {e}"),
        })?;

        let (manifest, fresh, key_dir, segments, total_disk_bytes) = if !m0_exists && !m1_exists {
            if dir_entries
                .iter()
                .any(|p| parse_segment_file_id(p).is_some())
            {
                return Err(AlvarError::Format {
                    path: segments_dir,
                    detail: "both alvar manifests are missing in a directory containing existing segment files"
                        .to_string(),
                });
            }
            let mut log_id = [0u8; 16];
            rand::rng().fill_bytes(&mut log_id);
            let initial = Manifest {
                generation: 0,
                log_id,
                schema_version: config.schema_version.clone(),
                applied_version: 0,
                user_meta: config.initial_user_meta.clone(),
                next_seg_id: 1,
                segments: Vec::new(),
            };
            write_dual_manifest(&fs, &segments_dir, &initial).map_err(|detail| {
                AlvarError::Format {
                    path: segments_dir.clone(),
                    detail,
                }
            })?;
            (
                initial,
                true,
                new_key_dir(config.table_count as usize),
                BTreeMap::new(),
                0u64,
            )
        } else {
            let m0 = if m0_exists {
                match read_manifest_file_classified(&fs, &m0_path) {
                    Ok(m) => Ok(m),
                    Err(SegmentLoadError::Corrupt(e)) => Err(e.to_string()),
                    Err(SegmentLoadError::Io(e)) => return Err(e),
                }
            } else {
                Err("MANIFEST.0 missing".to_string())
            };
            let m1 = if m1_exists {
                match read_manifest_file_classified(&fs, &m1_path) {
                    Ok(m) => Ok(m),
                    Err(SegmentLoadError::Corrupt(e)) => Err(e.to_string()),
                    Err(SegmentLoadError::Io(e)) => return Err(e),
                }
            } else {
                Err("MANIFEST.1 missing".to_string())
            };

            // Order valid manifest candidates highest generation first. Do not repair the
            // counterpart manifest or unlink any segments until a candidate's referenced segments
            // pass full verification.
            let candidates: Vec<(Manifest, bool, bool)> = match (m0, m1) {
                (Ok(a), Ok(b)) => {
                    if a.generation >= b.generation {
                        let repair1 = a.generation > b.generation || a != b;
                        let mut out = vec![(a.clone(), false, repair1)];
                        if b != a {
                            out.push((b, true, false));
                        }
                        out
                    } else {
                        vec![(b, true, false), (a, false, true)]
                    }
                }
                (Ok(a), Err(e)) => {
                    warn!(error = %e, "MANIFEST.1 unreadable on open; recovering from MANIFEST.0");
                    vec![(a, false, true)]
                }
                (Err(e), Ok(b)) => {
                    warn!(error = %e, "MANIFEST.0 unreadable on open; recovering from MANIFEST.1");
                    vec![(b, true, false)]
                }
                (Err(e0), Err(e1)) => {
                    return Err(AlvarError::Format {
                        path: segments_dir,
                        detail: format!(
                            "both alvar manifests are corrupt or unreadable (MANIFEST.0: {e0}; MANIFEST.1: {e1})"
                        ),
                    });
                }
            };

            // When manifests disagree, verify every live value's record checksum before trusting
            // the newer generation and deleting the fallback generation's segments.
            let verify_live_records = candidates.len() > 1;
            let mut loaded = None;
            let mut first_err: Option<AlvarError> = None;
            for (idx, (candidate, needs_repair_0, needs_repair_1)) in
                candidates.into_iter().enumerate()
            {
                if candidate.schema_version != config.schema_version {
                    let err = AlvarError::Format {
                        path: segments_dir.clone(),
                        detail: format!(
                            "unsupported alvar schema version {} (expected {})",
                            candidate.schema_version, config.schema_version
                        ),
                    };
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
                match load_manifest_segments(
                    &fs,
                    &segments_dir,
                    config.table_count as usize,
                    &candidate,
                    verify_live_records,
                ) {
                    Ok((key_dir, segments, total_disk_bytes)) => {
                        if idx > 0 {
                            warn!(
                                generation = candidate.generation,
                                applied_version = candidate.applied_version,
                                "Recovered from fallback manifest after newer generation failed segment verification"
                            );
                        }
                        loaded = Some((
                            candidate,
                            needs_repair_0,
                            needs_repair_1,
                            key_dir,
                            segments,
                            total_disk_bytes,
                        ));
                        break;
                    }
                    Err(SegmentLoadError::Io(err)) => {
                        // A transient I/O error must not cause fallback to an older manifest or
                        // unlink segments belonging to the newer manifest. Leave both candidates
                        // intact on disk so the caller can retry.
                        return Err(err);
                    }
                    Err(SegmentLoadError::Corrupt(err)) => {
                        warn!(
                            generation = candidate.generation,
                            error = %err,
                            "Manifest candidate failed segment verification"
                        );
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }

            let Some((chosen, needs_repair_0, needs_repair_1, key_dir, segments, total_disk_bytes)) =
                loaded
            else {
                return Err(first_err.expect("at least one candidate error"));
            };

            if needs_repair_0 || needs_repair_1 {
                let encoded = chosen.encode().map_err(|detail| AlvarError::Format {
                    path: segments_dir.clone(),
                    detail,
                })?;
                if needs_repair_0 {
                    write_single_manifest(&fs, &segments_dir, MANIFEST_0_NAME, &encoded).map_err(
                        |detail| AlvarError::Format {
                            path: segments_dir.clone(),
                            detail,
                        },
                    )?;
                }
                if needs_repair_1 {
                    write_single_manifest(&fs, &segments_dir, MANIFEST_1_NAME, &encoded).map_err(
                        |detail| AlvarError::Format {
                            path: segments_dir.clone(),
                            detail,
                        },
                    )?;
                }
            }
            (chosen, false, key_dir, segments, total_disk_bytes)
        };

        // Clean up any `.tmp` files and unreferenced `.dat` files left behind by an earlier crash,
        // only after the chosen manifest and all of its segments have been verified.
        let live_seg_ids: BTreeSet<u64> = manifest.segments.iter().map(|s| s.seg_id).collect();
        for path in dir_entries {
            if is_tmp_file(&path) {
                let _ = fs.remove_file(&path);
            } else if let Some(seg_id) = parse_segment_file_id(&path)
                && !live_seg_ids.contains(&seg_id)
            {
                let _ = fs.remove_file(&path);
            }
        }

        let inner = Arc::new(AlvarStoreInner {
            fs,
            segments_dir,
            _dir_lock: dir_lock,
            config,
            key_dir,
            segments: RwLock::new(segments),
            disk_bytes: AtomicU64::new(total_disk_bytes),
            write_lock: Mutex::new(()),
            meta: Mutex::new(MutableMeta {
                manifest,
                fatal_error: None,
                new_tombstones_since_prune: 0,
                segments_dropped_since_prune: 0,
                gc_cycles: 0,
                tombstone_prune_runs: 0,
                pack_budget_carry: 0,
                unlink_pins: 0,
                deferred_unlinks: Vec::new(),
            }),
        });

        Ok((Self { inner }, fresh))
    }

    /// Pin GC file unlinks while a caller copies segments for backup.
    #[allow(dead_code)]
    pub fn pin_unlinks(&self) -> UnlinkPinGuard<FS> {
        self.inner.meta.lock().unlink_pins += 1;
        UnlinkPinGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Stage a crash-consistent point-in-time backup of `MANIFEST.0`, `MANIFEST.1`, and every
    /// referenced `.dat` segment at `applied_version` into `dest_segments_dir` via hard links.
    ///
    /// To capture unapplied commits above `applied_version`, callers must also pin WAL trimming
    /// and link/copy `wal/` segments covering versions above the returned `applied_version`.
    #[allow(dead_code)]
    pub fn hardlink_backup(&self, dest_segments_dir: &Path) -> Result<u64, String> {
        let _guard = self.inner.write_lock.lock();
        let manifest = {
            let meta = self.inner.meta.lock();
            if let Some(ref fatal) = meta.fatal_error {
                return Err(format!("AlvarStore is in fatal state: {fatal}"));
            }
            meta.manifest.clone()
        };
        self.inner
            .fs
            .create_dir_all(dest_segments_dir)
            .map_err(|e| format!("failed to create backup directory: {e}"))?;

        for name in [MANIFEST_0_NAME, MANIFEST_1_NAME] {
            self.inner
                .fs
                .hard_link(
                    &self.inner.segments_dir.join(name),
                    &dest_segments_dir.join(name),
                )
                .map_err(|e| format!("failed to hard-link {name} for backup: {e}"))?;
        }
        for mseg in &manifest.segments {
            let fname = segment_file_name(mseg.seg_id);
            self.inner
                .fs
                .hard_link(
                    &self.inner.segments_dir.join(&fname),
                    &dest_segments_dir.join(&fname),
                )
                .map_err(|e| format!("failed to hard-link {fname} for backup: {e}"))?;
        }
        self.inner
            .fs
            .sync_dir(dest_segments_dir)
            .map_err(|e| format!("failed to sync backup directory: {e}"))?;
        Ok(manifest.applied_version)
    }

    #[cfg(test)]
    pub(crate) fn segment_count(&self) -> usize {
        self.inner.segments.read().len()
    }

    #[cfg(test)]
    pub(crate) fn gc_stats(&self) -> (u64, u64) {
        let meta = self.inner.meta.lock();
        (meta.gc_cycles, meta.tombstone_prune_runs)
    }

    #[cfg(test)]
    pub(crate) fn total_tombstones(&self) -> u64 {
        self.inner
            .segments
            .read()
            .values()
            .map(|s| s.tombstones.load(Ordering::Relaxed))
            .sum()
    }
    #[cfg(test)]
    pub(crate) fn manifest_generation(&self) -> u64 {
        self.inner.meta.lock().manifest.generation
    }
}

/// Active apply transaction streaming deduplicated records into size-tiered `.tmp` segments.
pub struct AlvarApplyTx<'a, FS: StoreFs = OsStoreFs> {
    store: &'a AlvarStoreInner<FS>,
    _write_guard: parking_lot::MutexGuard<'a, ()>,
    next_seg_id: u64,
    applied_version_hint: u64,
    log_id: [u8; 16],
    small_writer: Option<SegmentWriter<FS>>,
    large_writer: Option<SegmentWriter<FS>>,
    completed_segments: Vec<FinishedSegment<FS::File>>,
    sealed_guard: SealedOutputCleanup<'a, FS>,
    seen_keys: AHashSet<TableKey>,
    staged_updates: Vec<StagedKeyUpdate>,
    aborted: Option<String>,
}

enum StagedKeyUpdate {
    Put {
        table: TableId,
        key: Box<[u8]>,
        loc: KeyLoc,
    },
    Delete {
        table: TableId,
        key: Box<[u8]>,
    },
}

struct SegmentWriter<FS: StoreFs> {
    fs: FS,
    segments_dir: PathBuf,
    seg_id: u64,
    tier: SegmentTier,
    tmp_path: PathBuf,
    file: Option<FS::File>,
    write_offset: u64,
    flushed_hint_offset: u64,
    write_buf: Vec<u8>,
    index_buf: Vec<u8>,
    compress_buf: Vec<u8>,
    compression: AlvarCompression,
    compression_min_bytes: usize,
    record_count: u64,
    live_bytes: u64,
    live_records: u64,
    tombstones: u64,
    tombstone_bytes: u64,
    finished: bool,
}

struct FinishedSegment<F: StoreFile> {
    manifest_seg: ManifestSegment,
    entry: Arc<SegmentEntry<F>>,
}

impl<FS: StoreFs> SegmentWriter<FS> {
    #[allow(clippy::too_many_arguments)]
    fn create(
        fs: FS,
        segments_dir: PathBuf,
        seg_id: u64,
        tier: SegmentTier,
        log_id: [u8; 16],
        applied_version: u64,
        compression: AlvarCompression,
        compression_min_bytes: usize,
    ) -> Result<Self, String> {
        let tmp_path = segments_dir.join(segment_tmp_file_name(seg_id));
        let mut file = fs.open_create_new(&tmp_path).map_err(|e| {
            format!(
                "failed to create segment tmp file {}: {e}",
                tmp_path.display()
            )
        })?;
        let hdr = SegmentHeader::new(tier, log_id, seg_id, applied_version).encode();
        if let Err(e) = write_all_at(&mut file, 0, &hdr) {
            drop(file);
            let _ = fs.remove_file(&tmp_path);
            return Err(format!(
                "failed to write segment header {}: {e}",
                tmp_path.display()
            ));
        }
        Ok(Self {
            fs,
            segments_dir,
            seg_id,
            tier,
            tmp_path,
            file: Some(file),
            write_offset: SEGMENT_HEADER_LEN as u64,
            flushed_hint_offset: 0,
            write_buf: Vec::with_capacity(WRITE_FLUSH_BUFFER_BYTES),
            index_buf: Vec::new(),
            compress_buf: Vec::new(),
            compression,
            compression_min_bytes,
            record_count: 0,
            live_bytes: 0,
            live_records: 0,
            tombstones: 0,
            tombstone_bytes: 0,
            finished: false,
        })
    }

    fn current_offset(&self) -> u64 {
        self.write_offset
            .saturating_add(self.write_buf.len() as u64)
    }

    fn maybe_hint_writeback(&mut self) {
        let unhinted = self.write_offset.saturating_sub(self.flushed_hint_offset);
        if unhinted >= STREAM_WRITEBACK_HINT_BYTES {
            let file = self.file.as_ref().expect("writer file open");
            file.hint_flush_range(self.flushed_hint_offset, unhinted);
            self.flushed_hint_offset = self.write_offset;
        }
    }

    fn flush_buf(&mut self) -> Result<(), String> {
        if self.write_buf.is_empty() {
            return Ok(());
        }
        let file = self.file.as_mut().expect("writer file open");
        write_all_at(file, self.write_offset, &self.write_buf)
            .map_err(|e| format!("failed to write segment {}: {e}", self.seg_id))?;
        self.write_offset = self
            .write_offset
            .saturating_add(self.write_buf.len() as u64);
        self.write_buf.clear();
        self.maybe_hint_writeback();
        Ok(())
    }

    fn append_put(&mut self, table: TableId, key: &[u8], value: &[u8]) -> Result<KeyLoc, String> {
        if self.compression == AlvarCompression::Lz4 {
            let mut compress_buf = std::mem::take(&mut self.compress_buf);
            let res = if let Some(len) =
                try_compress_lz4_into(value, self.compression_min_bytes, &mut compress_buf)
            {
                self.append_put_encoded(table, key, ValueCodec::Lz4, &compress_buf[..len])
            } else {
                self.append_put_encoded(table, key, ValueCodec::None, value)
            };
            self.compress_buf = compress_buf;
            res
        } else {
            self.append_put_encoded(table, key, ValueCodec::None, value)
        }
    }

    /// Write a `Put` record whose stored value bytes are already encoded with `codec` (used both
    /// by `append_put` and by zero-recompression copying GC).
    fn append_put_encoded(
        &mut self,
        table: TableId,
        key: &[u8],
        codec: ValueCodec,
        stored_value: &[u8],
    ) -> Result<KeyLoc, String> {
        let record_offset = self.current_offset();
        let val_len = stored_value.len() as u32;
        let record_bytes = if stored_value.len() >= WRITE_FLUSH_BUFFER_BYTES {
            // Stream large payloads directly to the file after flushing header + key so we avoid
            // copying multi-MiB payloads into `write_buf` and inflating peak RSS.
            let (hdr, total) =
                encode_record_header(table, RecordKind::Put, codec, 0, key, stored_value)?;
            self.write_buf.extend_from_slice(&hdr);
            self.write_buf.extend_from_slice(key);
            self.flush_buf()?;

            let mut written = 0usize;
            let chunk_size = STREAM_WRITEBACK_HINT_BYTES as usize;
            while written < stored_value.len() {
                let end = (written + chunk_size).min(stored_value.len());
                let file = self.file.as_mut().expect("writer file open");
                write_all_at(file, self.write_offset, &stored_value[written..end]).map_err(
                    |e| {
                        format!(
                            "failed to write large value to segment {}: {e}",
                            self.seg_id
                        )
                    },
                )?;
                self.write_offset = self.write_offset.saturating_add((end - written) as u64);
                written = end;
                self.maybe_hint_writeback();
            }
            total
        } else {
            let total = encode_record_into(
                &mut self.write_buf,
                table,
                RecordKind::Put,
                codec,
                0,
                key,
                stored_value,
            )?;
            if self.write_buf.len() >= WRITE_FLUSH_BUFFER_BYTES {
                self.flush_buf()?;
            }
            total
        };
        encode_index_entry_into(
            &mut self.index_buf,
            table,
            RecordKind::Put,
            0,
            key,
            val_len,
            record_offset,
        );
        self.record_count += 1;
        self.live_bytes = self.live_bytes.saturating_add(record_bytes as u64);
        self.live_records += 1;
        Ok(KeyLoc {
            seg_id: self.seg_id,
            record_offset,
            record_bytes,
            val_len,
        })
    }

    fn append_delete(&mut self, table: TableId, key: &[u8], origin_id: u64) -> Result<u32, String> {
        let record_offset = self.current_offset();
        let record_bytes = encode_record_into(
            &mut self.write_buf,
            table,
            RecordKind::Delete,
            ValueCodec::None,
            origin_id,
            key,
            &[],
        )?;
        encode_index_entry_into(
            &mut self.index_buf,
            table,
            RecordKind::Delete,
            origin_id,
            key,
            0,
            record_offset,
        );
        self.record_count += 1;
        self.tombstones += 1;
        self.tombstone_bytes = self.tombstone_bytes.saturating_add(record_bytes as u64);
        if self.write_buf.len() >= WRITE_FLUSH_BUFFER_BYTES {
            self.flush_buf()?;
        }
        Ok(record_bytes)
    }

    fn finish(mut self) -> Result<FinishedSegment<FS::File>, String> {
        self.flush_buf()?;
        let index_offset = self.write_offset;
        let (index_bytes, index_codec): (&[u8], ValueCodec) = if self.compression
            == AlvarCompression::Lz4
            && let Some(len) = try_compress_lz4_into(
                &self.index_buf,
                self.compression_min_bytes,
                &mut self.compress_buf,
            ) {
            (&self.compress_buf[..len], ValueCodec::Lz4)
        } else {
            (&self.index_buf, ValueCodec::None)
        };
        let index_len = index_bytes.len() as u64;
        let index_crc32 = crc32fast::hash(index_bytes);
        let total_file_bytes = index_offset
            .saturating_add(index_len)
            .saturating_add(SEGMENT_FOOTER_LEN as u64);
        let footer = SegmentFooter {
            index_offset,
            index_len,
            record_count: self.record_count,
            index_crc32,
            index_codec,
            total_file_bytes,
        }
        .encode();

        {
            let file = self.file.as_mut().expect("writer file open");
            if !index_bytes.is_empty() {
                write_all_at(file, index_offset, index_bytes).map_err(|e| {
                    format!(
                        "failed writing index block for segment {}: {e}",
                        self.seg_id
                    )
                })?;
            }
            write_all_at(file, index_offset + index_len, &footer)
                .map_err(|e| format!("failed writing footer for segment {}: {e}", self.seg_id))?;
            file.sync_data()
                .map_err(|e| format!("failed syncing segment {}: {e}", self.seg_id))?;
        }
        self.file.take();

        let final_path = self.segments_dir.join(segment_file_name(self.seg_id));
        self.fs
            .rename(&self.tmp_path, &final_path)
            .map_err(|e| format!("failed renaming segment {}: {e}", self.seg_id))?;
        self.finished = true;

        let ro_file = match self.fs.open_read_only(&final_path) {
            Ok(file) => file,
            Err(e) => {
                let _ = self.fs.remove_file(&final_path);
                return Err(format!(
                    "failed reopening sealed segment {}: {e}",
                    self.seg_id
                ));
            }
        };
        let data_bytes = index_offset - SEGMENT_HEADER_LEN as u64;
        let entry = Arc::new(SegmentEntry {
            seg_id: self.seg_id,
            tier: self.tier,
            size_bytes: total_file_bytes,
            data_bytes,
            index_offset,
            index_len,
            record_count: self.record_count,
            index_crc32,
            index_codec,
            file: Arc::new(ro_file),
            live_bytes: AtomicU64::new(self.live_bytes),
            live_records: AtomicU64::new(self.live_records),
            tombstones: AtomicU64::new(self.tombstones),
            tombstone_bytes: AtomicU64::new(self.tombstone_bytes),
        });
        Ok(FinishedSegment {
            manifest_seg: ManifestSegment {
                seg_id: self.seg_id,
                tier: self.tier,
                size_bytes: total_file_bytes,
            },
            entry,
        })
    }
}

impl<FS: StoreFs> Drop for SegmentWriter<FS> {
    fn drop(&mut self) {
        if !self.finished {
            self.file.take();
            let _ = self.fs.remove_file(&self.tmp_path);
        }
    }
}

impl<FS: StoreFs> AlvarApplyTx<'_, FS> {
    fn maybe_roll_writer(
        &mut self,
        tier: SegmentTier,
        next_record_bytes: u64,
    ) -> Result<(), String> {
        let slot = match tier {
            SegmentTier::Small => &mut self.small_writer,
            SegmentTier::Large => &mut self.large_writer,
        };
        let should_roll = slot.as_ref().is_some_and(|w| {
            w.record_count > 0
                && w.current_offset().saturating_add(next_record_bytes)
                    > self.store.config.target_segment_bytes
        });
        if should_roll && let Some(w) = slot.take() {
            let seg_id = w.seg_id;
            self.sealed_guard.track(seg_id);
            let finished = w.finish()?;
            self.completed_segments.push(finished);
        }
        Ok(())
    }

    fn ensure_small_writer(&mut self) -> Result<&mut SegmentWriter<FS>, String> {
        if self.small_writer.is_none() {
            let seg_id = self.next_seg_id;
            self.next_seg_id += 1;
            self.small_writer = Some(SegmentWriter::create(
                self.store.fs.clone(),
                self.store.segments_dir.clone(),
                seg_id,
                SegmentTier::Small,
                self.log_id,
                self.applied_version_hint,
                self.store.config.compression,
                self.store.config.compression_min_bytes,
            )?);
        }
        Ok(self.small_writer.as_mut().unwrap())
    }

    fn ensure_large_writer(&mut self) -> Result<&mut SegmentWriter<FS>, String> {
        if self.large_writer.is_none() {
            let seg_id = self.next_seg_id;
            self.next_seg_id += 1;
            self.large_writer = Some(SegmentWriter::create(
                self.store.fs.clone(),
                self.store.segments_dir.clone(),
                seg_id,
                SegmentTier::Large,
                self.log_id,
                self.applied_version_hint,
                self.store.config.compression,
                self.store.config.compression_min_bytes,
            )?);
        }
        Ok(self.large_writer.as_mut().unwrap())
    }

    fn record_seen_key(&mut self, table: TableId, key: &[u8]) -> Result<Box<[u8]>, String> {
        self.store.validate_table(table)?;
        let boxed: Box<[u8]> = key.to_vec().into_boxed_slice();
        if !self.seen_keys.insert((table, boxed.clone())) {
            return Err(format!(
                "duplicate key in single AlvarApplyTx for table {table}"
            ));
        }
        Ok(boxed)
    }

    pub fn put(&mut self, table: TableId, key: &[u8], value: &[u8]) -> Result<(), String> {
        if let Some(ref err) = self.aborted {
            return Err(format!("AlvarApplyTx already failed: {err}"));
        }
        let boxed_key = self.record_seen_key(table, key)?;
        let is_large = value.len() > self.store.config.tier_threshold_bytes;
        let est_rec_bytes = (RECORD_HEADER_LEN + key.len() + value.len()) as u64;
        let loc_res = if is_large {
            self.maybe_roll_writer(SegmentTier::Large, est_rec_bytes)
                .and_then(|()| self.ensure_large_writer())
                .and_then(|w| w.append_put(table, key, value))
        } else {
            self.maybe_roll_writer(SegmentTier::Small, est_rec_bytes)
                .and_then(|()| self.ensure_small_writer())
                .and_then(|w| w.append_put(table, key, value))
        };
        let loc = match loc_res {
            Ok(loc) => loc,
            Err(err) => {
                self.aborted = Some(err.clone());
                return Err(err);
            }
        };
        self.staged_updates.push(StagedKeyUpdate::Put {
            table,
            key: boxed_key,
            loc,
        });
        Ok(())
    }

    pub fn delete(&mut self, table: TableId, key: &[u8]) -> Result<(), String> {
        if let Some(ref err) = self.aborted {
            return Err(format!("AlvarApplyTx already failed: {err}"));
        }
        let boxed_key = self.record_seen_key(table, key)?;
        let exists_on_disk = self.store.key_dir[table as usize].read().contains_key(key);
        if !exists_on_disk {
            return Ok(());
        }
        let est_rec_bytes = (RECORD_HEADER_LEN + key.len()) as u64;
        let res = self
            .maybe_roll_writer(SegmentTier::Small, est_rec_bytes)
            .and_then(|()| self.ensure_small_writer())
            .and_then(|writer| {
                let origin_id = writer.seg_id;
                writer.append_delete(table, key, origin_id)
            });
        if let Err(err) = res {
            self.aborted = Some(err.clone());
            return Err(err);
        }
        self.staged_updates.push(StagedKeyUpdate::Delete {
            table,
            key: boxed_key,
        });
        Ok(())
    }

    /// Identify existing tombstone-free segments whose every remaining live record is superseded
    /// by `self.staged_updates`, so they can be retired in the same manifest commit without a
    /// second dual-manifest publish.
    fn compute_inline_retired_segments(&self) -> Vec<u64> {
        let update_count = self.staged_updates.len() as u64;
        let candidates: Vec<(u64, u64)> = {
            let segs = self.store.segments.read();
            segs.values()
                .filter_map(|s| {
                    if s.tombstones.load(Ordering::Relaxed) != 0 {
                        return None;
                    }
                    let live = s.live_records.load(Ordering::Relaxed);
                    (live <= update_count).then_some((s.seg_id, live))
                })
                .collect()
        };
        if candidates.is_empty() {
            return Vec::new();
        }
        let candidate_ids: AHashSet<u64> = candidates.iter().map(|&(id, _)| id).collect();
        let dirs: Vec<_> = self.store.key_dir.iter().map(|d| d.read()).collect();
        let mut deaths_by_seg: AHashMap<u64, u64> = AHashMap::new();
        for upd in &self.staged_updates {
            let (table, key) = match upd {
                StagedKeyUpdate::Put { table, key, .. }
                | StagedKeyUpdate::Delete { table, key } => (*table, key.as_ref()),
            };
            if let Some(&old) = dirs[table as usize].get(key)
                && candidate_ids.contains(&old.seg_id)
            {
                *deaths_by_seg.entry(old.seg_id).or_default() += 1;
            }
        }
        candidates
            .into_iter()
            .filter_map(|(seg_id, live)| {
                let deaths = deaths_by_seg.get(&seg_id).copied().unwrap_or(0);
                (deaths >= live).then_some(seg_id)
            })
            .collect()
    }

    pub fn commit_durable(mut self, applied_version: u64, user_meta: &[u8]) -> Result<(), String> {
        if let Some(ref err) = self.aborted {
            return Err(format!("cannot commit failed AlvarApplyTx: {err}"));
        }
        if let Some(ref fatal) = self.store.meta.lock().fatal_error {
            return Err(format!("AlvarStore is in fatal state: {fatal}"));
        }

        let mut finished = std::mem::take(&mut self.completed_segments);
        if let Some(sw) = self.small_writer.take() {
            let seg_id = sw.seg_id;
            self.sealed_guard.track(seg_id);
            let seg = sw.finish()?;
            finished.push(seg);
        }
        if let Some(lw) = self.large_writer.take() {
            let seg_id = lw.seg_id;
            self.sealed_guard.track(seg_id);
            let seg = lw.finish()?;
            finished.push(seg);
        }
        let created_seg_ids: Vec<u64> = finished.iter().map(|f| f.manifest_seg.seg_id).collect();
        if !finished.is_empty()
            && let Err(e) = self.store.fs.sync_dir(&self.store.segments_dir)
        {
            return Err(format!("failed syncing segments dir after apply: {e}"));
        }
        // Keep segments sorted strictly ascending by seg_id in the manifest.
        finished.sort_by_key(|f| f.manifest_seg.seg_id);

        let new_tombstones: u64 = finished
            .iter()
            .map(|f| f.entry.tombstones.load(Ordering::Relaxed))
            .sum();

        // Retire any existing tombstone-free segments that become 100% dead in this apply inside
        // the same manifest publication. Their in-memory handles and `.dat` files remain intact
        // until both manifest copies succeed and `KeyDir` has been repointed.
        let retired_ids = self.compute_inline_retired_segments();
        let retired_set: BTreeSet<u64> = retired_ids.iter().copied().collect();

        let new_manifest = {
            let meta = self.store.meta.lock();
            let mut m = meta.manifest.clone();
            m.generation = m.generation.saturating_add(1);
            m.applied_version = applied_version;
            m.user_meta = user_meta.to_vec();
            m.next_seg_id = self.next_seg_id;
            if !retired_set.is_empty() {
                m.segments.retain(|s| !retired_set.contains(&s.seg_id));
            }
            for f in &finished {
                m.segments.push(f.manifest_seg);
            }
            m
        };

        // Hand off cleanup responsibility for created_seg_ids to commit_manifest_or_latch.
        self.sealed_guard.disarm();
        self.store
            .commit_manifest_or_latch(&new_manifest, &created_seg_ids)?;

        // Safe concurrent-read ordering:
        // 1. Insert new segments into SegmentTable while retiring segments remain present.
        // 2. Repoint/remove KeyDir entries via staged_updates.
        // 3. Remove retired segments from SegmentTable and unlink/defer their `.dat` files.
        let mut added_disk_bytes = 0u64;
        {
            let mut segs = self.store.segments.write();
            for f in finished {
                added_disk_bytes = added_disk_bytes.saturating_add(f.manifest_seg.size_bytes);
                segs.insert(f.manifest_seg.seg_id, f.entry);
            }
        }

        let mut dead_bytes_created = 0u64;
        {
            let segs = self.store.segments.read();
            for upd in self.staged_updates.drain(..) {
                match upd {
                    StagedKeyUpdate::Put { table, key, loc } => {
                        let mut dir = self.store.key_dir[table as usize].write();
                        if let Some(old) = dir.insert(key, loc) {
                            dead_bytes_created =
                                dead_bytes_created.saturating_add(old.record_bytes as u64);
                            if let Some(old_seg) = segs.get(&old.seg_id) {
                                old_seg
                                    .live_bytes
                                    .fetch_sub(old.record_bytes as u64, Ordering::Relaxed);
                                old_seg.live_records.fetch_sub(1, Ordering::Relaxed);
                            }
                        }
                    }
                    StagedKeyUpdate::Delete { table, key } => {
                        let mut dir = self.store.key_dir[table as usize].write();
                        if let Some(old) = dir.remove(&key) {
                            dead_bytes_created =
                                dead_bytes_created.saturating_add(old.record_bytes as u64);
                            if let Some(old_seg) = segs.get(&old.seg_id) {
                                old_seg
                                    .live_bytes
                                    .fetch_sub(old.record_bytes as u64, Ordering::Relaxed);
                                old_seg.live_records.fetch_sub(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        }

        let mut retired_bytes = 0u64;
        if !retired_ids.is_empty() {
            let mut segs = self.store.segments.write();
            for &id in &retired_ids {
                if let Some(removed) = segs.remove(&id) {
                    retired_bytes = retired_bytes.saturating_add(removed.size_bytes);
                }
            }
        }
        if added_disk_bytes >= retired_bytes {
            self.store
                .disk_bytes
                .fetch_add(added_disk_bytes - retired_bytes, Ordering::Relaxed);
        } else {
            self.store
                .disk_bytes
                .fetch_sub(retired_bytes - added_disk_bytes, Ordering::Relaxed);
        }

        {
            let mut meta = self.store.meta.lock();
            meta.manifest = new_manifest;
            meta.new_tombstones_since_prune = meta
                .new_tombstones_since_prune
                .saturating_add(new_tombstones);
            if !retired_ids.is_empty() {
                meta.segments_dropped_since_prune = meta
                    .segments_dropped_since_prune
                    .saturating_add(retired_ids.len() as u64);
            }
        }

        if !retired_ids.is_empty() {
            self.store.unlink_or_defer_segments(&retired_ids);
        }

        // Run bounded background GC while still holding `_write_guard`. Any GC failure (e.g.
        // ENOSPC during copy-forward) leaves the committed apply intact and logs a warning.
        if let Err(err) = self.store.run_gc_under_lock(dead_bytes_created, false) {
            warn!(error = %err, "AlvarStore background GC failed after committed apply");
        }

        Ok(())
    }
}

/// Point-in-time snapshot pinning `KeyDir` and open `Arc<F>` segment handles against GC unlinks.
pub struct AlvarSnapshot<F: StoreFile = OsStoreFile> {
    key_dir: Vec<AHashMap<Box<[u8]>, KeyLoc>>,
    segments: BTreeMap<u64, Arc<SegmentEntry<F>>>,
}

impl<F: StoreFile> AlvarSnapshot<F> {
    fn validate_table(&self, table: TableId) -> Result<usize, String> {
        let idx = table as usize;
        if idx >= self.key_dir.len() {
            return Err(format!(
                "alvar snapshot table id {table} out of range (table_count = {})",
                self.key_dir.len()
            ));
        }
        Ok(idx)
    }

    pub fn get(&self, table: TableId, key: &[u8]) -> Result<Option<ByteView>, String> {
        let table_idx = self.validate_table(table)?;
        let Some(&loc) = self.key_dir[table_idx].get(key) else {
            return Ok(None);
        };
        let seg = self
            .segments
            .get(&loc.seg_id)
            .ok_or_else(|| format!("snapshot missing segment {}", loc.seg_id))?;
        read_put_value_at(&*seg.file, loc, table, key).map(Some)
    }

    pub fn scan_table(&self, table: TableId, visit: ScanVisitor<'_>) -> Result<(), String> {
        let table_idx = self.validate_table(table)?;
        let mut entries: Vec<(&[u8], KeyLoc)> = self.key_dir[table_idx]
            .iter()
            .map(|(k, &loc)| (k.as_ref(), loc))
            .collect();
        entries.sort_unstable_by_key(|&(_, loc)| (loc.seg_id, loc.record_offset));
        let mut buf = Vec::new();
        let mut start = 0usize;
        while start < entries.len() {
            let seg_id = entries[start].1.seg_id;
            let mut end = start + 1;
            while end < entries.len() && entries[end].1.seg_id == seg_id {
                end += 1;
            }
            let seg = self
                .segments
                .get(&seg_id)
                .ok_or_else(|| format!("snapshot missing segment {seg_id}"))?;
            read_segment_puts_coalesced(
                &*seg.file,
                &entries[start..end],
                |&(_, loc)| loc,
                |&(k, _)| (table, k),
                &mut buf,
                |&(k, _), val| visit(k, val),
            )?;
            start = end;
        }
        Ok(())
    }
}

impl<FS: StoreFs> AlvarStore<FS> {
    pub fn metadata(&self) -> Result<AlvarMeta, String> {
        let m = &self.inner.meta.lock().manifest;
        Ok(AlvarMeta {
            schema_version: m.schema_version.clone(),
            log_id: m.log_id,
            applied_version: m.applied_version,
            user_meta: m.user_meta.clone(),
        })
    }

    pub fn scan_table(&self, table: TableId, visit: ScanVisitor<'_>) -> Result<(), String> {
        let table_idx = self.inner.validate_table(table)?;
        // Clone `segments` while holding `key_dir.read()` so GC cannot repoint keys and remove
        // victim segments between capturing `entries` and pinning their `Arc<SegmentEntry>` handles.
        let (mut entries, segs_snapshot) = {
            let dir = self.inner.key_dir[table_idx].read();
            let segs = self.inner.segments.read();
            let entries: Vec<(Box<[u8]>, KeyLoc)> =
                dir.iter().map(|(k, &loc)| (k.clone(), loc)).collect();
            (entries, segs.clone())
        };
        entries.sort_unstable_by_key(|&(_, loc)| (loc.seg_id, loc.record_offset));
        let mut buf = Vec::new();
        let mut start = 0usize;
        while start < entries.len() {
            let seg_id = entries[start].1.seg_id;
            let mut end = start + 1;
            while end < entries.len() && entries[end].1.seg_id == seg_id {
                end += 1;
            }
            let seg = segs_snapshot
                .get(&seg_id)
                .ok_or_else(|| format!("missing segment {seg_id} during scan_table"))?;
            read_segment_puts_coalesced(
                &*seg.file,
                &entries[start..end],
                |&(_, loc)| loc,
                |(k, _)| (table, k.as_ref()),
                &mut buf,
                |(k, _), val| visit(k, val),
            )?;
            start = end;
        }
        Ok(())
    }

    pub fn scan_all(&self, visit: ScanAllVisitor<'_>) -> Result<(), String> {
        // Capture a consistent point-in-time view of segments and live record offsets under
        // `write_lock` without cloning `key_dir`. Segments whose records are all live need no
        // per-key lookup at all; mixed segments record only their live `record_offset`s.
        // Release `write_lock` immediately before performing any segment I/O.
        let (seg_plans, live_offsets_by_seg) = {
            let _guard = self.inner.write_lock.lock();
            let segs = self.inner.segments.read();
            let mut seg_plans: Vec<(Arc<SegmentEntry<FS::File>>, bool)> =
                Vec::with_capacity(segs.len());
            let mut mixed_seg_ids: AHashSet<u64> = AHashSet::new();
            for seg in segs.values() {
                let live_records = seg.live_records.load(Ordering::Relaxed);
                if live_records == 0 {
                    continue;
                }
                let all_live =
                    seg.tombstones.load(Ordering::Relaxed) == 0 && live_records == seg.record_count;
                if !all_live {
                    mixed_seg_ids.insert(seg.seg_id);
                }
                seg_plans.push((Arc::clone(seg), all_live));
            }
            let mut live_offsets_by_seg: AHashMap<u64, AHashSet<u64>> =
                AHashMap::with_capacity(mixed_seg_ids.len());
            if !mixed_seg_ids.is_empty() {
                for dir_lock in &self.inner.key_dir {
                    let dir = dir_lock.read();
                    for loc in dir.values() {
                        if mixed_seg_ids.contains(&loc.seg_id) {
                            live_offsets_by_seg
                                .entry(loc.seg_id)
                                .or_default()
                                .insert(loc.record_offset);
                        }
                    }
                }
            }
            (seg_plans, live_offsets_by_seg)
        };

        let mut index_buf = Vec::new();
        let mut read_buf = Vec::new();
        for (seg, all_live) in seg_plans {
            read_segment_index_raw(&seg, &mut index_buf)?;
            let index_entries = decode_index_block_borrowed(&index_buf, seg.record_count)?;
            let live_offsets = if all_live {
                None
            } else {
                live_offsets_by_seg.get(&seg.seg_id)
            };
            let mut live_entries: Vec<(TableId, &[u8], KeyLoc)> = Vec::with_capacity(if all_live {
                index_entries.len()
            } else {
                live_offsets.map_or(0, |s| s.len())
            });
            for idx in index_entries {
                if idx.kind != RecordKind::Put {
                    continue;
                }
                let _ = self.inner.validate_table(idx.table)?;
                if let Some(offsets) = live_offsets {
                    if !offsets.contains(&idx.record_offset) {
                        continue;
                    }
                } else if !all_live {
                    continue;
                }
                live_entries.push((
                    idx.table,
                    idx.key,
                    KeyLoc {
                        seg_id: seg.seg_id,
                        record_offset: idx.record_offset,
                        record_bytes: idx.record_bytes,
                        val_len: idx.val_len,
                    },
                ));
            }
            if live_entries.is_empty() {
                continue;
            }
            read_segment_puts_coalesced(
                &*seg.file,
                &live_entries,
                |&(_, _, loc)| loc,
                |&(table, k, _)| (table, k),
                &mut read_buf,
                |&(table, k, _), val| visit(table, k, val),
            )?;
        }
        Ok(())
    }

    pub fn get(&self, table: TableId, key: &[u8]) -> Result<Option<ByteView>, String> {
        let table_idx = self.inner.validate_table(table)?;
        let (loc, file) = {
            let dir = self.inner.key_dir[table_idx].read();
            let Some(&loc) = dir.get(key) else {
                return Ok(None);
            };
            let segs = self.inner.segments.read();
            let seg = segs
                .get(&loc.seg_id)
                .ok_or_else(|| format!("missing segment {} for get", loc.seg_id))?;
            (loc, Arc::clone(&seg.file))
        };
        read_put_value_at(&*file, loc, table, key).map(Some)
    }

    pub fn snapshot(&self) -> Result<AlvarSnapshot<FS::File>, String> {
        let _guard = self.inner.write_lock.lock();
        let key_dir = self
            .inner
            .key_dir
            .iter()
            .map(|dir| dir.read().clone())
            .collect();
        let segments = self.inner.segments.read().clone();
        Ok(AlvarSnapshot { key_dir, segments })
    }

    pub fn begin_apply(&self) -> Result<AlvarApplyTx<'_, FS>, String> {
        let write_guard = self.inner.write_lock.lock();
        let (next_seg_id, applied_version_hint, log_id) = {
            let meta = self.inner.meta.lock();
            if let Some(ref fatal) = meta.fatal_error {
                return Err(format!("AlvarStore is in fatal state: {fatal}"));
            }
            let m = &meta.manifest;
            (m.next_seg_id, m.applied_version, m.log_id)
        };
        Ok(AlvarApplyTx {
            store: &self.inner,
            _write_guard: write_guard,
            next_seg_id,
            applied_version_hint,
            log_id,
            small_writer: None,
            large_writer: None,
            completed_segments: Vec::new(),
            sealed_guard: SealedOutputCleanup::new(&self.inner),
            seen_keys: AHashSet::new(),
            staged_updates: Vec::new(),
            aborted: None,
        })
    }

    pub fn compact(&self) -> Result<(u64, u64), String> {
        let _guard = self.inner.write_lock.lock();
        if let Some(ref fatal) = self.inner.meta.lock().fatal_error {
            return Err(format!("AlvarStore is in fatal state: {fatal}"));
        }
        let before = self.disk_bytes();
        self.inner.run_gc_under_lock(0, true)?;
        let after = self.disk_bytes();
        info!(before, after, "Completed AlvarStore compaction");
        Ok((before, after))
    }

    pub fn disk_bytes(&self) -> u64 {
        self.inner.disk_bytes.load(Ordering::Relaxed)
    }
}

impl<FS: StoreFs> AlvarStoreInner<FS> {
    fn pack_bucket(&self, size_bytes: u64) -> Option<usize> {
        if size_bytes >= self.config.pack_size_bytes {
            return None;
        }
        if size_bytes < 64 * 1024 {
            Some(0)
        } else if size_bytes < 512 * 1024 {
            Some(1)
        } else if size_bytes < 4 * 1024 * 1024 {
            Some(2)
        } else {
            Some(3)
        }
    }

    /// Execute garbage collection while holding `write_lock`.
    fn run_gc_under_lock(&self, dead_bytes_created: u64, force_full: bool) -> Result<(), String> {
        // Retry any previously deferred or transiently failed unlinks when unpinned.
        self.retry_deferred_unlinks();

        // Step 1: Always drop 100%-dead segments first (zero copy, frees disk space immediately).
        self.drop_completely_dead_segments()?;

        let (total_live, total_dead, total_tombstones) = {
            let segs = self.segments.read();
            let mut live = 0u64;
            let mut dead = 0u64;
            let mut tombs = 0u64;
            for seg in segs.values() {
                live = live.saturating_add(seg.live_bytes.load(Ordering::Relaxed));
                dead = dead.saturating_add(seg.dead_put_bytes());
                tombs = tombs.saturating_add(seg.tombstones.load(Ordering::Relaxed));
            }
            (live, dead, tombs)
        };

        let max_dead_bytes = HARD_CEILING_MIN_DEAD_BYTES.max(total_live);
        let hard_ceiling_hit = total_dead >= max_dead_bytes;
        let adaptive_budget =
            ((dead_bytes_created as f64) * self.config.gc_catchup_factor).ceil() as u64;
        let budget = if force_full {
            u64::MAX
        } else {
            self.config.gc_min_budget_bytes.max(adaptive_budget)
        };

        let prune_tombstones = {
            let meta = self.meta.lock();
            force_full
                || meta.new_tombstones_since_prune >= self.config.tombstone_prune_threshold
                || (total_tombstones >= self.config.tombstone_prune_threshold
                    && meta.segments_dropped_since_prune >= 8)
        };

        // Step 2: Select victims per tier so Small and Large stay separated during GC.
        let mut live_rewritten = 0u64;
        let mut did_prune_pass = false;
        let mut pack_carry = if force_full {
            0
        } else {
            self.meta.lock().pack_budget_carry
        };
        let mut pack_starved_min_pair: Option<u64> = None;

        for tier in [SegmentTier::Small, SegmentTier::Large] {
            if !force_full && live_rewritten >= budget {
                break;
            }
            let min_reclaim = match tier {
                SegmentTier::Small => self.config.gc_min_reclaim_small_bytes,
                SegmentTier::Large => self.config.gc_min_reclaim_large_bytes,
            };

            let victims = {
                let segs = self.segments.read();
                let tier_segs: Vec<Arc<SegmentEntry<FS::File>>> =
                    segs.values().filter(|s| s.tier == tier).cloned().collect();

                let mut chosen_ids: BTreeSet<u64> = BTreeSet::new();
                let mut planned_live = 0u64;

                // 2a. Fragmentation victims (lowest live ratio first).
                let mut frag_candidates: Vec<&Arc<SegmentEntry<FS::File>>> = tier_segs
                    .iter()
                    .filter(|s| {
                        let dead = s.dead_put_bytes();
                        if force_full {
                            dead > 0 || s.tombstones.load(Ordering::Relaxed) > 0
                        } else if hard_ceiling_hit {
                            dead > 0
                        } else {
                            s.live_ratio() < self.config.gc_live_ratio && dead >= min_reclaim
                        }
                    })
                    .collect();
                frag_candidates.sort_by(|a, b| {
                    a.live_ratio()
                        .total_cmp(&b.live_ratio())
                        .then_with(|| a.seg_id.cmp(&b.seg_id))
                });
                for seg in frag_candidates {
                    let seg_live = seg.live_bytes.load(Ordering::Relaxed);
                    if !force_full
                        && !chosen_ids.is_empty()
                        && live_rewritten
                            .saturating_add(planned_live)
                            .saturating_add(seg_live)
                            > budget
                    {
                        break;
                    }
                    chosen_ids.insert(seg.seg_id);
                    planned_live = planned_live.saturating_add(seg_live);
                }

                // 2b. Tombstone-heavy victims when pruning (proportional to segment size >= 25%).
                if prune_tombstones {
                    for seg in &tier_segs {
                        if seg.tombstones.load(Ordering::Relaxed) > 0
                            && (force_full || seg.reclaimable_ratio() >= 0.25)
                            && !chosen_ids.contains(&seg.seg_id)
                        {
                            let seg_live = seg.live_bytes.load(Ordering::Relaxed);
                            if !force_full
                                && !chosen_ids.is_empty()
                                && live_rewritten
                                    .saturating_add(planned_live)
                                    .saturating_add(seg_live)
                                    > budget
                            {
                                break;
                            }
                            chosen_ids.insert(seg.seg_id);
                            planned_live = planned_live.saturating_add(seg_live);
                        }
                    }
                }

                // 2c. 4-bucket geometric packing for underfilled segments (both tiers).
                let mut buckets: [Vec<&Arc<SegmentEntry<FS::File>>>; 4] = Default::default();
                for seg in &tier_segs {
                    if !chosen_ids.contains(&seg.seg_id)
                        && let Some(b) = self.pack_bucket(seg.size_bytes)
                    {
                        buckets[b].push(seg);
                    }
                }
                for bucket in &mut buckets {
                    let trigger = if force_full {
                        2
                    } else {
                        self.config.pack_bucket_trigger
                    };
                    if bucket.len() < trigger {
                        continue;
                    }
                    if force_full {
                        for seg in bucket.iter() {
                            chosen_ids.insert(seg.seg_id);
                        }
                        continue;
                    }
                    // Respect the live-byte rewrite budget during automatic packing. Pick the
                    // lightest segments first and only pack when at least 2 fit within the current
                    // budget plus any carried-over packing credit from starved prior cycles.
                    bucket.sort_by_key(|s| (s.live_bytes.load(Ordering::Relaxed), s.seg_id));
                    let remaining_budget =
                        budget.saturating_sub(live_rewritten.saturating_add(planned_live));
                    let effective_budget = remaining_budget.saturating_add(pack_carry);
                    let mut pack_selected: Vec<(u64, u64)> = Vec::new();
                    let mut pack_live = 0u64;
                    for seg in bucket.iter() {
                        let seg_live = seg.live_bytes.load(Ordering::Relaxed);
                        if pack_live.saturating_add(seg_live) > effective_budget {
                            break;
                        }
                        pack_selected.push((seg.seg_id, seg_live));
                        pack_live = pack_live.saturating_add(seg_live);
                    }
                    if pack_selected.len() >= 2 {
                        let carried_used = pack_live.saturating_sub(remaining_budget);
                        pack_carry = pack_carry.saturating_sub(carried_used);
                        for (seg_id, seg_live) in pack_selected {
                            chosen_ids.insert(seg_id);
                            planned_live = planned_live.saturating_add(seg_live);
                        }
                    } else if bucket.len() >= 2 {
                        let min_pair = bucket[0]
                            .live_bytes
                            .load(Ordering::Relaxed)
                            .saturating_add(bucket[1].live_bytes.load(Ordering::Relaxed));
                        pack_starved_min_pair = Some(match pack_starved_min_pair {
                            Some(cur) => cur.min(min_pair),
                            None => min_pair,
                        });
                    }
                }

                tier_segs
                    .into_iter()
                    .filter(|s| chosen_ids.contains(&s.seg_id))
                    .collect::<Vec<_>>()
            };

            if victims.is_empty() {
                continue;
            }
            let copied = self.rewrite_victims_under_lock(tier, &victims, prune_tombstones)?;
            live_rewritten = live_rewritten.saturating_add(copied);
            if prune_tombstones {
                did_prune_pass = true;
            }
        }

        {
            let mut meta = self.meta.lock();
            if force_full {
                meta.pack_budget_carry = 0;
            } else if let Some(min_pair) = pack_starved_min_pair {
                let unused = budget.saturating_sub(live_rewritten);
                meta.pack_budget_carry = pack_carry.saturating_add(unused).min(min_pair);
            } else {
                meta.pack_budget_carry = 0;
            }
            if prune_tombstones && did_prune_pass {
                meta.new_tombstones_since_prune = 0;
                meta.segments_dropped_since_prune = 0;
                meta.tombstone_prune_runs += 1;
            }
        }
        Ok(())
    }

    fn commit_manifest_or_latch(
        &self,
        new_manifest: &Manifest,
        created_seg_ids: &[u64],
    ) -> Result<(), String> {
        let encoded = new_manifest.encode()?;
        if let Err(err) =
            write_single_manifest(&self.fs, &self.segments_dir, MANIFEST_0_NAME, &encoded)
        {
            // MANIFEST.0 commit failed; latch fatal so segment IDs are never reused in-process
            // after an uncertain directory/manifest error. Only unlink `created_seg_ids` if we
            // positively confirm MANIFEST.0 on disk still points to an older generation; if
            // reading MANIFEST.0 fails, preserve the segments so a published rename stays intact.
            if let Ok(existing) =
                read_manifest_file(&self.fs, &self.segments_dir.join(MANIFEST_0_NAME))
                && existing.generation != new_manifest.generation
            {
                for &seg_id in created_seg_ids {
                    let _ = self
                        .fs
                        .remove_file(&self.segments_dir.join(segment_file_name(seg_id)));
                }
            }
            let detail = format!("MANIFEST.0 commit failed: {err}");
            let mut meta = self.meta.lock();
            if meta.fatal_error.is_none() {
                meta.fatal_error = Some(detail.clone());
            }
            return Err(detail);
        }
        if let Err(err) =
            write_single_manifest(&self.fs, &self.segments_dir, MANIFEST_1_NAME, &encoded)
        {
            // MANIFEST.0 already references `created_seg_ids` on disk. Do NOT remove them and
            // permanently refuse further writes so a subsequent apply can never overwrite them
            // with reused segment IDs.
            let detail = format!("MANIFEST.1 commit failed after MANIFEST.0 succeeded: {err}");
            let mut meta = self.meta.lock();
            if meta.fatal_error.is_none() {
                meta.fatal_error = Some(detail.clone());
            }
            return Err(detail);
        }
        Ok(())
    }

    fn drop_completely_dead_segments(&self) -> Result<(), String> {
        let dead_ids: Vec<u64> = {
            let segs = self.segments.read();
            segs.values()
                .filter(|s| {
                    s.live_records.load(Ordering::Relaxed) == 0
                        && s.tombstones.load(Ordering::Relaxed) == 0
                })
                .map(|s| s.seg_id)
                .collect()
        };
        if dead_ids.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        let dead_set: BTreeSet<u64> = dead_ids.iter().copied().collect();

        let new_manifest = {
            let meta = self.meta.lock();
            let mut m = meta.manifest.clone();
            m.generation = m.generation.saturating_add(1);
            m.segments.retain(|s| !dead_set.contains(&s.seg_id));
            m
        };
        self.commit_manifest_or_latch(&new_manifest, &[])?;

        let mut reclaimed_bytes = 0u64;
        {
            let mut segs = self.segments.write();
            for &id in &dead_ids {
                if let Some(removed) = segs.remove(&id) {
                    reclaimed_bytes = reclaimed_bytes.saturating_add(removed.size_bytes);
                }
            }
        }
        self.disk_bytes
            .fetch_sub(reclaimed_bytes, Ordering::Relaxed);

        {
            let mut meta = self.meta.lock();
            meta.manifest = new_manifest;
            meta.gc_cycles += 1;
            meta.segments_dropped_since_prune = meta
                .segments_dropped_since_prune
                .saturating_add(dead_ids.len() as u64);
        }

        self.unlink_or_defer_segments(&dead_ids);
        info!(
            dropped_segments = dead_ids.len(),
            reclaimed_bytes,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "AlvarStore dropped completely dead segments"
        );
        Ok(())
    }

    fn rewrite_victims_under_lock(
        &self,
        tier: SegmentTier,
        victims: &[Arc<SegmentEntry<FS::File>>],
        prune_tombstones: bool,
    ) -> Result<u64, String> {
        let started = Instant::now();
        let victim_ids: BTreeSet<u64> = victims.iter().map(|v| v.seg_id).collect();
        let remaining_segs: Vec<Arc<SegmentEntry<FS::File>>> = {
            let segs = self.segments.read();
            segs.values()
                .filter(|s| !victim_ids.contains(&s.seg_id))
                .cloned()
                .collect()
        };
        let remaining_min_id = remaining_segs.first().map_or(u64::MAX, |s| s.seg_id);

        let (mut next_seg_id, applied_version, log_id) = {
            let m = &self.meta.lock().manifest;
            (m.next_seg_id, m.applied_version, m.log_id)
        };

        let mut sealed_guard = SealedOutputCleanup::new(self);
        let mut finished: Vec<FinishedSegment<FS::File>> = Vec::new();
        let mut writer: Option<SegmentWriter<FS>> = None;
        let mut moved_keys: Vec<(TableId, Box<[u8]>, KeyLoc)> = Vec::new();
        let mut live_copied_bytes = 0u64;
        let mut read_buf = Vec::new();

        // Collect candidate tombstones first (only O(tombstones in victims), never O(all DB keys)).
        let mut candidate_tombstones: AHashMap<TableKey, u64> = AHashMap::new();

        let mut live_puts: Vec<(TableId, Box<[u8]>, KeyLoc)> = Vec::new();

        for victim in victims {
            live_puts.clear();
            let index_entries = read_segment_index(victim)?;
            for idx in index_entries {
                let table_idx = self.validate_table(idx.table)?;
                match idx.kind {
                    RecordKind::Put => {
                        let is_live = self.key_dir[table_idx]
                            .read()
                            .get(idx.key.as_ref())
                            .is_some_and(|loc| {
                                loc.seg_id == victim.seg_id
                                    && loc.record_offset == idx.record_offset
                            });
                        if !is_live {
                            continue;
                        }
                        live_puts.push((
                            idx.table,
                            idx.key,
                            KeyLoc {
                                seg_id: victim.seg_id,
                                record_offset: idx.record_offset,
                                record_bytes: idx.record_bytes,
                                val_len: idx.val_len,
                            },
                        ));
                    }
                    RecordKind::Delete => {
                        if self.key_dir[table_idx]
                            .read()
                            .contains_key(idx.key.as_ref())
                        {
                            // Key was re-inserted in a newer segment; tombstone superseded.
                            continue;
                        }
                        if remaining_min_id >= idx.origin_id {
                            // No remaining segment is older than origin_id; safe to drop.
                            continue;
                        }
                        candidate_tombstones
                            .entry((idx.table, idx.key))
                            .and_modify(|orig| {
                                if idx.origin_id > *orig {
                                    *orig = idx.origin_id;
                                }
                            })
                            .or_insert(idx.origin_id);
                    }
                }
            }

            // Read surviving records from this victim in coalesced multi-MiB chunks and copy the
            // already-encoded (possibly LZ4-compressed) payloads verbatim without decompressing
            // or recompressing them.
            read_segment_puts_coalesced_raw(
                &*victim.file,
                &live_puts,
                |&(_, _, loc)| loc,
                |(table, k, _)| (*table, k.as_ref()),
                &mut read_buf,
                |(table, key, loc), codec, stored_val| {
                    // Roll output segment at target_segment_bytes so huge compactions don't
                    // emit a single multi-GiB file.
                    let should_roll = writer.as_ref().is_some_and(|w| {
                        w.record_count > 0
                            && w.current_offset().saturating_add(loc.record_bytes as u64)
                                > self.config.target_segment_bytes
                    });
                    if should_roll && let Some(w) = writer.take() {
                        sealed_guard.track(w.seg_id);
                        let seg = w.finish()?;
                        finished.push(seg);
                    }
                    if writer.is_none() {
                        let seg_id = next_seg_id;
                        next_seg_id += 1;
                        writer = Some(SegmentWriter::create(
                            self.fs.clone(),
                            self.segments_dir.clone(),
                            seg_id,
                            tier,
                            log_id,
                            applied_version,
                            self.config.compression,
                            self.config.compression_min_bytes,
                        )?);
                    }
                    let new_loc = writer
                        .as_mut()
                        .unwrap()
                        .append_put_encoded(*table, key, codec, stored_val)?;
                    live_copied_bytes =
                        live_copied_bytes.saturating_add(new_loc.record_bytes as u64);
                    moved_keys.push((*table, key.clone(), new_loc));
                    Ok(())
                },
            )?;
        }

        // If index-assisted pruning is active and candidate tombstones exist, scan ONLY older
        // IndexBlock trailers and check membership against `candidate_tombstones` (O(candidates)
        // memory, never allocating a map of every Put key in the database).
        let retained_tombstones: Vec<(TableId, Box<[u8]>, u64)> = if prune_tombstones
            && !candidate_tombstones.is_empty()
            && remaining_min_id < u64::MAX
        {
            let max_origin = candidate_tombstones.values().copied().max().unwrap_or(0);
            let mut pinned: AHashSet<TableKey> = AHashSet::new();
            for rem in &remaining_segs {
                if rem.seg_id >= max_origin {
                    break;
                }
                let entries = read_segment_index(rem)?;
                for e in entries {
                    if e.kind == RecordKind::Put {
                        let tk = (e.table, e.key);
                        if let Some(&orig) = candidate_tombstones.get(&tk)
                            && rem.seg_id < orig
                        {
                            pinned.insert(tk);
                        }
                    }
                }
            }
            candidate_tombstones
                .into_iter()
                .filter_map(|(tk, orig)| pinned.contains(&tk).then_some((tk.0, tk.1, orig)))
                .collect()
        } else {
            candidate_tombstones
                .into_iter()
                .map(|(tk, orig)| (tk.0, tk.1, orig))
                .collect()
        };

        // Write retained tombstones into output segment(s).
        for (table, key, origin_id) in retained_tombstones {
            let should_roll = writer.as_ref().is_some_and(|w| {
                w.record_count > 0 && w.current_offset() > self.config.target_segment_bytes
            });
            if should_roll && let Some(w) = writer.take() {
                sealed_guard.track(w.seg_id);
                let seg = w.finish()?;
                finished.push(seg);
            }
            if writer.is_none() {
                let seg_id = next_seg_id;
                next_seg_id += 1;
                writer = Some(SegmentWriter::create(
                    self.fs.clone(),
                    self.segments_dir.clone(),
                    seg_id,
                    tier,
                    log_id,
                    applied_version,
                    self.config.compression,
                    self.config.compression_min_bytes,
                )?);
            }
            writer
                .as_mut()
                .unwrap()
                .append_delete(table, &key, origin_id)?;
        }

        if let Some(w) = writer.take() {
            sealed_guard.track(w.seg_id);
            let seg = w.finish()?;
            finished.push(seg);
        }
        let created_seg_ids: Vec<u64> = finished.iter().map(|f| f.manifest_seg.seg_id).collect();
        if !finished.is_empty()
            && let Err(e) = self.fs.sync_dir(&self.segments_dir)
        {
            return Err(format!("failed syncing segments dir after GC: {e}"));
        }
        finished.sort_by_key(|f| f.manifest_seg.seg_id);

        let new_manifest = {
            let meta = self.meta.lock();
            let mut m = meta.manifest.clone();
            m.generation = m.generation.saturating_add(1);
            m.next_seg_id = next_seg_id;
            m.segments.retain(|s| !victim_ids.contains(&s.seg_id));
            for f in &finished {
                m.segments.push(f.manifest_seg);
            }
            m
        };
        sealed_guard.disarm();
        self.commit_manifest_or_latch(&new_manifest, &created_seg_ids)?;

        // Safe concurrent-read ordering:
        // 1. Insert new segments into SegmentTable while old victim handles remain present.
        // 2. Repoint KeyDir entries from old victim locations to new segment locations.
        // 3. Only after every moved key points to a new segment, remove victims from SegmentTable.
        let mut added_bytes = 0u64;
        {
            let mut segs = self.segments.write();
            for f in finished {
                added_bytes = added_bytes.saturating_add(f.manifest_seg.size_bytes);
                segs.insert(f.manifest_seg.seg_id, f.entry);
            }
        }
        for (table, key, new_loc) in moved_keys {
            let mut dir = self.key_dir[table as usize].write();
            dir.insert(key, new_loc);
        }
        let mut removed_bytes = 0u64;
        {
            let mut segs = self.segments.write();
            for &vid in &victim_ids {
                if let Some(old) = segs.remove(&vid) {
                    removed_bytes = removed_bytes.saturating_add(old.size_bytes);
                }
            }
        }

        if added_bytes >= removed_bytes {
            self.disk_bytes
                .fetch_add(added_bytes - removed_bytes, Ordering::Relaxed);
        } else {
            self.disk_bytes
                .fetch_sub(removed_bytes - added_bytes, Ordering::Relaxed);
        }

        {
            let mut meta = self.meta.lock();
            meta.manifest = new_manifest;
            meta.gc_cycles += 1;
            meta.segments_dropped_since_prune = meta
                .segments_dropped_since_prune
                .saturating_add(victim_ids.len() as u64);
        }

        let victim_vec: Vec<u64> = victim_ids.into_iter().collect();
        self.unlink_or_defer_segments(&victim_vec);
        info!(
            tier = ?tier,
            victims = victim_vec.len(),
            live_copied_bytes,
            added_bytes,
            removed_bytes,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "Completed AlvarStore GC rewrite"
        );
        Ok(live_copied_bytes)
    }

    fn unlink_or_defer_segments(&self, seg_ids: &[u64]) {
        let paths: Vec<PathBuf> = seg_ids
            .iter()
            .map(|&id| self.segments_dir.join(segment_file_name(id)))
            .collect();
        {
            let mut meta = self.meta.lock();
            if meta.unlink_pins > 0 {
                meta.deferred_unlinks.extend(paths);
                return;
            }
        }
        self.unlink_paths_or_requeue(paths);
    }

    fn retry_deferred_unlinks(&self) {
        let to_unlink = {
            let mut meta = self.meta.lock();
            if meta.unlink_pins > 0 || meta.deferred_unlinks.is_empty() {
                return;
            }
            std::mem::take(&mut meta.deferred_unlinks)
        };
        self.unlink_paths_or_requeue(to_unlink);
    }

    fn unlink_paths_or_requeue(&self, paths: Vec<PathBuf>) {
        let mut failed = Vec::new();
        for path in paths {
            if let Err(err) = self.fs.remove_file(&path)
                && err.kind() != io::ErrorKind::NotFound
            {
                warn!(path = %path.display(), error = %err, "Failed to unlink dead segment; will retry");
                failed.push(path);
            }
        }
        if !failed.is_empty() {
            self.meta.lock().deferred_unlinks.extend(failed);
        }
    }
}

/// Removes newly sealed `.dat` outputs if an apply or GC cycle errors before manifest commit.
struct SealedOutputCleanup<'a, FS: StoreFs> {
    store: &'a AlvarStoreInner<FS>,
    seg_ids: Vec<u64>,
    armed: bool,
}

impl<'a, FS: StoreFs> SealedOutputCleanup<'a, FS> {
    fn new(store: &'a AlvarStoreInner<FS>) -> Self {
        Self {
            store,
            seg_ids: Vec::new(),
            armed: true,
        }
    }

    fn track(&mut self, seg_id: u64) {
        self.seg_ids.push(seg_id);
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<FS: StoreFs> Drop for SealedOutputCleanup<'_, FS> {
    fn drop(&mut self) {
        if self.armed && !self.seg_ids.is_empty() {
            let paths: Vec<PathBuf> = self
                .seg_ids
                .iter()
                .map(|&seg_id| self.store.segments_dir.join(segment_file_name(seg_id)))
                .collect();
            self.store.unlink_paths_or_requeue(paths);
        }
    }
}

enum SegmentLoadError {
    /// Missing file, truncation, bad header/footer/index/record checksum, or schema mismatch.
    Corrupt(AlvarError),
    /// Transient or environmental I/O error; caller must fail open without rolling back.
    Io(AlvarError),
}

fn classify_open_err(path: &Path, context: &str, err: io::Error) -> SegmentLoadError {
    let alvar_err = AlvarError::Format {
        path: path.to_path_buf(),
        detail: format!("{context}: {err}"),
    };
    if err.kind() == io::ErrorKind::NotFound {
        SegmentLoadError::Corrupt(alvar_err)
    } else {
        SegmentLoadError::Io(alvar_err)
    }
}

fn classify_read_err(path: &Path, context: &str, err: io::Error) -> SegmentLoadError {
    let alvar_err = AlvarError::Format {
        path: path.to_path_buf(),
        detail: format!("{context}: {err}"),
    };
    if err.kind() == io::ErrorKind::UnexpectedEof {
        SegmentLoadError::Corrupt(alvar_err)
    } else {
        SegmentLoadError::Io(alvar_err)
    }
}

/// Open and verify all segments referenced by `manifest` without mutating any files on disk.
/// When `verify_live_records` is true, also reads and checksum-verifies every live `Put` record
/// before accepting the candidate manifest.
#[allow(clippy::type_complexity)]
fn load_manifest_segments<FS: StoreFs>(
    fs: &FS,
    segments_dir: &Path,
    table_count: usize,
    manifest: &Manifest,
    verify_live_records: bool,
) -> Result<(KeyDirVec, BTreeMap<u64, Arc<SegmentEntry<FS::File>>>, u64), SegmentLoadError> {
    struct PendingSegment<F> {
        seg_id: u64,
        tier: SegmentTier,
        size_bytes: u64,
        data_bytes: u64,
        index_offset: u64,
        index_len: u64,
        record_count: u64,
        index_crc32: u32,
        index_codec: ValueCodec,
        file: Arc<F>,
        live_bytes: u64,
        live_records: u64,
        tombstones: u64,
        tombstone_bytes: u64,
    }

    let mut plain_key_dir: Vec<AHashMap<Box<[u8]>, KeyLoc>> =
        (0..table_count).map(|_| AHashMap::new()).collect();
    let mut pending_segments: BTreeMap<u64, PendingSegment<FS::File>> = BTreeMap::new();
    let mut total_disk_bytes = 0u64;
    let mut index_buf = Vec::new();

    for mseg in &manifest.segments {
        let seg_path = segments_dir.join(segment_file_name(mseg.seg_id));
        let file = fs.open_read_only(&seg_path).map_err(|e| {
            classify_open_err(
                &seg_path,
                &format!("failed to open referenced segment {}", mseg.seg_id),
                e,
            )
        })?;
        let actual_len = file.file_len().map_err(|e| {
            SegmentLoadError::Io(AlvarError::Format {
                path: seg_path.clone(),
                detail: format!("failed to stat segment {}: {e}", mseg.seg_id),
            })
        })?;
        if actual_len != mseg.size_bytes {
            return Err(SegmentLoadError::Corrupt(AlvarError::Format {
                path: seg_path,
                detail: format!(
                    "segment {} length mismatch: manifest says {}, disk has {actual_len}",
                    mseg.seg_id, mseg.size_bytes
                ),
            }));
        }
        if actual_len < (SEGMENT_HEADER_LEN + SEGMENT_FOOTER_LEN) as u64 {
            return Err(SegmentLoadError::Corrupt(AlvarError::Format {
                path: seg_path,
                detail: format!("segment {} truncated ({actual_len} bytes)", mseg.seg_id),
            }));
        }

        let mut hdr_bytes = [0u8; SEGMENT_HEADER_LEN];
        read_exact_at(&file, 0, &mut hdr_bytes).map_err(|e| {
            classify_read_err(
                &seg_path,
                &format!("failed reading header of segment {}", mseg.seg_id),
                e,
            )
        })?;
        let hdr = SegmentHeader::decode(&hdr_bytes).map_err(|detail| {
            SegmentLoadError::Corrupt(AlvarError::Format {
                path: seg_path.clone(),
                detail,
            })
        })?;
        if hdr.log_id != manifest.log_id || hdr.seg_id != mseg.seg_id || hdr.tier != mseg.tier {
            return Err(SegmentLoadError::Corrupt(AlvarError::Format {
                path: seg_path,
                detail: format!(
                    "segment {} header metadata mismatch against manifest",
                    mseg.seg_id
                ),
            }));
        }

        let mut footer_bytes = [0u8; SEGMENT_FOOTER_LEN];
        read_exact_at(
            &file,
            actual_len - SEGMENT_FOOTER_LEN as u64,
            &mut footer_bytes,
        )
        .map_err(|e| {
            classify_read_err(
                &seg_path,
                &format!("failed reading footer of segment {}", mseg.seg_id),
                e,
            )
        })?;
        let footer = SegmentFooter::decode(&footer_bytes).map_err(|detail| {
            SegmentLoadError::Corrupt(AlvarError::Format {
                path: seg_path.clone(),
                detail,
            })
        })?;
        if footer.total_file_bytes != actual_len
            || footer.index_offset < SEGMENT_HEADER_LEN as u64
            || footer.index_offset.saturating_add(footer.index_len)
                != actual_len - SEGMENT_FOOTER_LEN as u64
        {
            return Err(SegmentLoadError::Corrupt(AlvarError::Format {
                path: seg_path,
                detail: format!("segment {} footer offsets invalid", mseg.seg_id),
            }));
        }

        read_and_verify_index_raw_classified(&file, &seg_path, &footer, &mut index_buf)?;
        let index_entries =
            decode_index_block_borrowed(&index_buf, footer.record_count).map_err(|detail| {
                SegmentLoadError::Corrupt(AlvarError::Format {
                    path: seg_path.clone(),
                    detail,
                })
            })?;

        let data_bytes = footer.index_offset - SEGMENT_HEADER_LEN as u64;
        let mut live_bytes = 0u64;
        let mut live_records = 0u64;
        let mut tombstones = 0u64;
        let mut tombstone_bytes = 0u64;

        for idx in index_entries {
            let table_idx = idx.table as usize;
            if table_idx >= plain_key_dir.len() {
                return Err(SegmentLoadError::Corrupt(AlvarError::Format {
                    path: seg_path,
                    detail: format!(
                        "segment {} contains out-of-range table id {} (table_count = {})",
                        mseg.seg_id,
                        idx.table,
                        plain_key_dir.len()
                    ),
                }));
            }
            let dir = &mut plain_key_dir[table_idx];
            match idx.kind {
                RecordKind::Put => {
                    let new_loc = KeyLoc {
                        seg_id: mseg.seg_id,
                        record_offset: idx.record_offset,
                        record_bytes: idx.record_bytes,
                        val_len: idx.val_len,
                    };
                    if let Some(existing) = dir.get_mut(idx.key) {
                        let old = *existing;
                        *existing = new_loc;
                        if old.seg_id == mseg.seg_id {
                            live_bytes = live_bytes.saturating_sub(old.record_bytes as u64);
                            live_records = live_records.saturating_sub(1);
                        } else if let Some(old_seg) = pending_segments.get_mut(&old.seg_id) {
                            old_seg.live_bytes =
                                old_seg.live_bytes.saturating_sub(old.record_bytes as u64);
                            old_seg.live_records = old_seg.live_records.saturating_sub(1);
                        }
                    } else {
                        dir.insert(Box::<[u8]>::from(idx.key), new_loc);
                    }
                    live_bytes = live_bytes.saturating_add(idx.record_bytes as u64);
                    live_records = live_records.saturating_add(1);
                }
                RecordKind::Delete => {
                    if let Some(old) = dir.remove(idx.key) {
                        if old.seg_id == mseg.seg_id {
                            live_bytes = live_bytes.saturating_sub(old.record_bytes as u64);
                            live_records = live_records.saturating_sub(1);
                        } else if let Some(old_seg) = pending_segments.get_mut(&old.seg_id) {
                            old_seg.live_bytes =
                                old_seg.live_bytes.saturating_sub(old.record_bytes as u64);
                            old_seg.live_records = old_seg.live_records.saturating_sub(1);
                        }
                    }
                    tombstones = tombstones.saturating_add(1);
                    tombstone_bytes = tombstone_bytes.saturating_add(idx.record_bytes as u64);
                }
            }
        }

        total_disk_bytes = total_disk_bytes.saturating_add(actual_len);
        pending_segments.insert(
            mseg.seg_id,
            PendingSegment {
                seg_id: mseg.seg_id,
                tier: mseg.tier,
                size_bytes: actual_len,
                data_bytes,
                index_offset: footer.index_offset,
                index_len: footer.index_len,
                record_count: footer.record_count,
                index_crc32: footer.index_crc32,
                index_codec: footer.index_codec,
                file: Arc::new(file),
                live_bytes,
                live_records,
                tombstones,
                tombstone_bytes,
            },
        );
    }

    let segments: BTreeMap<u64, Arc<SegmentEntry<FS::File>>> = pending_segments
        .into_iter()
        .map(|(seg_id, pending)| {
            (
                seg_id,
                Arc::new(SegmentEntry {
                    seg_id: pending.seg_id,
                    tier: pending.tier,
                    size_bytes: pending.size_bytes,
                    data_bytes: pending.data_bytes,
                    index_offset: pending.index_offset,
                    index_len: pending.index_len,
                    record_count: pending.record_count,
                    index_crc32: pending.index_crc32,
                    index_codec: pending.index_codec,
                    file: pending.file,
                    live_bytes: AtomicU64::new(pending.live_bytes),
                    live_records: AtomicU64::new(pending.live_records),
                    tombstones: AtomicU64::new(pending.tombstones),
                    tombstone_bytes: AtomicU64::new(pending.tombstone_bytes),
                }),
            )
        })
        .collect();

    if verify_live_records {
        let mut live_by_seg: BTreeMap<u64, Vec<(TableId, &[u8], KeyLoc)>> = BTreeMap::new();
        for (table_idx, dir) in plain_key_dir.iter().enumerate() {
            for (key, &loc) in dir.iter() {
                live_by_seg.entry(loc.seg_id).or_default().push((
                    table_idx as TableId,
                    key.as_ref(),
                    loc,
                ));
            }
        }
        let mut buf = Vec::new();
        for (seg_id, mut live_entries) in live_by_seg {
            live_entries.sort_unstable_by_key(|(_, _, loc)| loc.record_offset);
            let seg_path = segments_dir.join(segment_file_name(seg_id));
            let Some(seg) = segments.get(&seg_id) else {
                return Err(SegmentLoadError::Corrupt(AlvarError::Format {
                    path: seg_path,
                    detail: format!("live key references missing segment {seg_id}"),
                }));
            };
            verify_segment_puts_coalesced(&*seg.file, &seg_path, seg, &live_entries, &mut buf)?;
        }
    }

    let key_dir: KeyDirVec = plain_key_dir.into_iter().map(RwLock::new).collect();
    Ok((key_dir, segments, total_disk_bytes))
}

fn verify_segment_puts_coalesced<F: StoreFile>(
    file: &F,
    seg_path: &Path,
    seg: &SegmentEntry<F>,
    items: &[(TableId, &[u8], KeyLoc)],
    buf: &mut Vec<u8>,
) -> Result<(), SegmentLoadError> {
    for &(_, _, loc) in items {
        let Some(rec_end) = loc.record_offset.checked_add(loc.record_bytes as u64) else {
            return Err(SegmentLoadError::Corrupt(AlvarError::Format {
                path: seg_path.to_path_buf(),
                detail: format!(
                    "segment {} record offset overflow at {}",
                    seg.seg_id, loc.record_offset
                ),
            }));
        };
        if loc.record_offset < SEGMENT_HEADER_LEN as u64 || rec_end > seg.index_offset {
            return Err(SegmentLoadError::Corrupt(AlvarError::Format {
                path: seg_path.to_path_buf(),
                detail: format!(
                    "segment {} record range {}..{rec_end} outside data section {}..{}",
                    seg.seg_id, loc.record_offset, SEGMENT_HEADER_LEN, seg.index_offset
                ),
            }));
        }
    }
    let mut i = 0usize;
    while i < items.len() {
        let first_loc = items[i].2;
        let span_start = first_loc.record_offset;
        let mut span_end = span_start.saturating_add(first_loc.record_bytes as u64);
        let mut j = i + 1;
        while j < items.len() {
            let next_loc = items[j].2;
            let next_start = next_loc.record_offset;
            let next_end = next_start.saturating_add(next_loc.record_bytes as u64);
            let gap = next_start.saturating_sub(span_end);
            let new_len = next_end.saturating_sub(span_start);
            if next_start >= span_end
                && gap <= COALESCE_MAX_GAP_BYTES
                && new_len <= COALESCE_MAX_CHUNK_BYTES as u64
            {
                span_end = next_end;
                j += 1;
            } else {
                break;
            }
        }
        let span_len = (span_end - span_start) as usize;
        buf.resize(span_len, 0);
        read_exact_at(file, span_start, buf).map_err(|e| {
            classify_read_err(
                seg_path,
                &format!(
                    "failed reading live records in segment {} at offset {span_start} ({span_len} bytes)",
                    seg.seg_id
                ),
                e,
            )
        })?;
        let mut decompress_buf = Vec::new();
        for (table, key, loc) in &items[i..j] {
            let rel_off = (loc.record_offset - span_start) as usize;
            let rec_end = rel_off + loc.record_bytes as usize;
            let (codec, stored_val) =
                verify_put_record_slice(&buf[rel_off..rec_end], *loc, *table, key).map_err(
                    |detail| {
                        SegmentLoadError::Corrupt(AlvarError::Format {
                            path: seg_path.to_path_buf(),
                            detail,
                        })
                    },
                )?;
            if codec == ValueCodec::Lz4 {
                decompress_lz4_into(stored_val, &mut decompress_buf).map_err(|detail| {
                    SegmentLoadError::Corrupt(AlvarError::Format {
                        path: seg_path.to_path_buf(),
                        detail,
                    })
                })?;
            }
        }
        i = j;
    }
    Ok(())
}

fn read_manifest_file_classified<FS: StoreFs>(
    fs: &FS,
    path: &Path,
) -> Result<Manifest, SegmentLoadError> {
    let file = fs
        .open_read_only(path)
        .map_err(|e| classify_open_err(path, "failed to open manifest", e))?;
    let len = file.file_len().map_err(|e| {
        SegmentLoadError::Io(AlvarError::Format {
            path: path.to_path_buf(),
            detail: format!("failed to stat {}: {e}", path.display()),
        })
    })?;
    let mut buf = vec![0u8; len as usize];
    read_exact_at(&file, 0, &mut buf)
        .map_err(|e| classify_read_err(path, "failed to read manifest", e))?;
    Manifest::decode(&buf).map_err(|detail| {
        SegmentLoadError::Corrupt(AlvarError::Format {
            path: path.to_path_buf(),
            detail,
        })
    })
}

fn read_manifest_file<FS: StoreFs>(fs: &FS, path: &Path) -> Result<Manifest, String> {
    match read_manifest_file_classified(fs, path) {
        Ok(m) => Ok(m),
        Err(SegmentLoadError::Corrupt(e) | SegmentLoadError::Io(e)) => Err(e.to_string()),
    }
}

fn write_single_manifest<FS: StoreFs>(
    fs: &FS,
    segments_dir: &Path,
    name: &str,
    encoded: &[u8],
) -> Result<(), String> {
    let tmp_path = segments_dir.join(format!("{name}.tmp"));
    let final_path = segments_dir.join(name);
    // Clean any leftover tmp from a prior failed attempt.
    if fs.exists(&tmp_path) {
        let _ = fs.remove_file(&tmp_path);
    }
    let mut file = fs
        .open_create_new(&tmp_path)
        .map_err(|e| format!("failed to create {}: {e}", tmp_path.display()))?;
    if let Err(e) = write_all_at(&mut file, 0, encoded).and_then(|()| file.sync_data()) {
        drop(file);
        let _ = fs.remove_file(&tmp_path);
        return Err(format!("failed to write/sync {}: {e}", tmp_path.display()));
    }
    drop(file);
    if let Err(e) = fs.rename(&tmp_path, &final_path) {
        let _ = fs.remove_file(&tmp_path);
        return Err(format!(
            "failed to rename {} -> {}: {e}",
            tmp_path.display(),
            final_path.display()
        ));
    }
    fs.sync_dir(segments_dir)
        .map_err(|e| format!("failed to sync segments dir after {name}: {e}"))?;
    Ok(())
}

fn write_dual_manifest<FS: StoreFs>(
    fs: &FS,
    segments_dir: &Path,
    manifest: &Manifest,
) -> Result<(), String> {
    let encoded = manifest.encode()?;
    write_single_manifest(fs, segments_dir, MANIFEST_0_NAME, &encoded)?;
    write_single_manifest(fs, segments_dir, MANIFEST_1_NAME, &encoded)?;
    Ok(())
}

fn read_and_verify_index_raw_classified<F: StoreFile>(
    file: &F,
    seg_path: &Path,
    footer: &SegmentFooter,
    buf: &mut Vec<u8>,
) -> Result<(), SegmentLoadError> {
    let mut compressed_buf = Vec::new();
    let target = match footer.index_codec {
        ValueCodec::None => &mut *buf,
        ValueCodec::Lz4 => &mut compressed_buf,
    };
    target.resize(footer.index_len as usize, 0);
    if !target.is_empty() {
        read_exact_at(file, footer.index_offset, target)
            .map_err(|e| classify_read_err(seg_path, "failed to read segment index block", e))?;
    }
    let crc = crc32fast::hash(target);
    if crc != footer.index_crc32 {
        return Err(SegmentLoadError::Corrupt(AlvarError::Format {
            path: seg_path.to_path_buf(),
            detail: format!(
                "segment index block CRC mismatch (expected {:#x}, got {crc:#x})",
                footer.index_crc32
            ),
        }));
    }
    if footer.index_codec == ValueCodec::Lz4 {
        decompress_lz4_into(&compressed_buf, buf).map_err(|detail| {
            SegmentLoadError::Corrupt(AlvarError::Format {
                path: seg_path.to_path_buf(),
                detail,
            })
        })?;
    }
    Ok(())
}

fn read_segment_index_raw<F: StoreFile>(
    seg: &SegmentEntry<F>,
    buf: &mut Vec<u8>,
) -> Result<(), String> {
    let mut compressed_buf = Vec::new();
    let target = match seg.index_codec {
        ValueCodec::None => &mut *buf,
        ValueCodec::Lz4 => &mut compressed_buf,
    };
    target.resize(seg.index_len as usize, 0);
    if !target.is_empty() {
        read_exact_at(&*seg.file, seg.index_offset, target)
            .map_err(|e| format!("failed to read segment index block: {e}"))?;
    }
    let crc = crc32fast::hash(target);
    if crc != seg.index_crc32 {
        return Err(format!(
            "segment index block CRC mismatch (expected {:#x}, got {crc:#x})",
            seg.index_crc32
        ));
    }
    if seg.index_codec == ValueCodec::Lz4 {
        decompress_lz4_into(&compressed_buf, buf)?;
    }
    Ok(())
}

fn read_segment_index<F: StoreFile>(seg: &SegmentEntry<F>) -> Result<Vec<IndexEntry>, String> {
    let mut buf = Vec::new();
    read_segment_index_raw(seg, &mut buf)?;
    decode_index_block(&buf, seg.record_count)
}

fn verify_put_record_slice<'a>(
    rec_slice: &'a [u8],
    loc: KeyLoc,
    expected_table: TableId,
    expected_key: &[u8],
) -> Result<(ValueCodec, &'a [u8]), String> {
    let rec = decode_record(rec_slice)?;
    if rec.kind != RecordKind::Put {
        return Err(format!(
            "expected Put record at seg {} offset {}, found {:?}",
            loc.seg_id, loc.record_offset, rec.kind
        ));
    }
    if rec.table != expected_table || rec.key != expected_key {
        return Err(format!(
            "key/table mismatch at seg {} offset {} (expected table {}, got {})",
            loc.seg_id, loc.record_offset, expected_table, rec.table
        ));
    }
    if rec.value.len() != loc.val_len as usize {
        return Err(format!(
            "value length mismatch at seg {} offset {} (expected {}, got {})",
            loc.seg_id,
            loc.record_offset,
            loc.val_len,
            rec.value.len()
        ));
    }
    Ok((rec.codec, rec.value))
}

/// Read a slice of live `Put` records from a single segment (sorted ascending by `record_offset`),
/// coalescing adjacent records separated by at most [`COALESCE_MAX_GAP_BYTES`] into contiguous
/// reads up to [`COALESCE_MAX_CHUNK_BYTES`], and yielding each verified `(codec, stored_value)`
/// pair without decompressing.
fn read_segment_puts_coalesced_raw<F, T, LocFn, MetaFn, VisitFn>(
    file: &F,
    items: &[T],
    loc_of: LocFn,
    meta_of: MetaFn,
    buf: &mut Vec<u8>,
    mut visit: VisitFn,
) -> Result<(), String>
where
    F: StoreFile,
    LocFn: Fn(&T) -> KeyLoc,
    MetaFn: Fn(&T) -> (TableId, &[u8]),
    VisitFn: FnMut(&T, ValueCodec, &[u8]) -> Result<(), String>,
{
    let mut i = 0usize;
    while i < items.len() {
        let first_loc = loc_of(&items[i]);
        let span_start = first_loc.record_offset;
        let mut span_end = span_start.saturating_add(first_loc.record_bytes as u64);
        let mut j = i + 1;
        while j < items.len() {
            let next_loc = loc_of(&items[j]);
            let next_start = next_loc.record_offset;
            let next_end = next_start.saturating_add(next_loc.record_bytes as u64);
            let gap = next_start.saturating_sub(span_end);
            let new_len = next_end.saturating_sub(span_start);
            if next_start >= span_end
                && gap <= COALESCE_MAX_GAP_BYTES
                && new_len <= COALESCE_MAX_CHUNK_BYTES as u64
            {
                span_end = next_end;
                j += 1;
            } else {
                break;
            }
        }
        let span_len = (span_end - span_start) as usize;
        buf.resize(span_len, 0);
        read_exact_at(file, span_start, buf).map_err(|e| {
            format!(
                "failed reading coalesced span at seg {} offset {} ({span_len} bytes): {e}",
                first_loc.seg_id, span_start
            )
        })?;
        for item in &items[i..j] {
            let loc = loc_of(item);
            let rel_off = (loc.record_offset - span_start) as usize;
            let rec_end = rel_off + loc.record_bytes as usize;
            let (table, key) = meta_of(item);
            let (codec, stored_val) =
                verify_put_record_slice(&buf[rel_off..rec_end], loc, table, key)?;
            visit(item, codec, stored_val)?;
        }
        i = j;
    }
    Ok(())
}

/// Read a slice of live `Put` records from a single segment, coalescing adjacent reads and
/// transparently decompressing LZ4-encoded values into a reusable scratch buffer.
fn read_segment_puts_coalesced<F, T, LocFn, MetaFn, VisitFn>(
    file: &F,
    items: &[T],
    loc_of: LocFn,
    meta_of: MetaFn,
    buf: &mut Vec<u8>,
    mut visit: VisitFn,
) -> Result<(), String>
where
    F: StoreFile,
    LocFn: Fn(&T) -> KeyLoc,
    MetaFn: Fn(&T) -> (TableId, &[u8]),
    VisitFn: FnMut(&T, &[u8]) -> Result<(), String>,
{
    let mut decompress_buf = Vec::new();
    read_segment_puts_coalesced_raw(
        file,
        items,
        loc_of,
        meta_of,
        buf,
        |item, codec, stored_val| match codec {
            ValueCodec::None => visit(item, stored_val),
            ValueCodec::Lz4 => {
                decompress_lz4_into(stored_val, &mut decompress_buf)?;
                visit(item, &decompress_buf)
            }
        },
    )
}

struct PositionedReader<'a, F: StoreFile> {
    file: &'a F,
    offset: u64,
}

impl<F: StoreFile> io::Read for PositionedReader<'_, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read_at(self.offset, buf)?;
        self.offset = self.offset.saturating_add(n as u64);
        Ok(n)
    }
}

fn read_put_value_at<F: StoreFile>(
    file: &F,
    loc: KeyLoc,
    expected_table: TableId,
    expected_key: &[u8],
) -> Result<ByteView, String> {
    let mut reader = PositionedReader {
        file,
        offset: loc.record_offset,
    };
    let view = ByteView::from_reader(&mut reader, loc.record_bytes as usize).map_err(|e| {
        format!(
            "failed reading record at seg {} offset {}: {e}",
            loc.seg_id, loc.record_offset
        )
    })?;
    let (codec, _) = verify_put_record_slice(&view, loc, expected_table, expected_key)?;
    let val_start = RECORD_HEADER_LEN + expected_key.len();
    let val_end = val_start + loc.val_len as usize;
    match codec {
        ValueCodec::None => {
            // Slice zero-copy into `view` unless the record header + key overhead is large (> 4 KiB),
            // which avoids retaining an oversized key allocation for a smaller value.
            if view.len().saturating_sub(loc.val_len as usize) > 4096 {
                Ok(ByteView::from(&view[val_start..val_end]))
            } else {
                Ok(view.slice(val_start..val_end))
            }
        }
        ValueCodec::Lz4 => decompress_lz4_to_byteview(&view[val_start..val_end]),
    }
}

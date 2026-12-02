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

//! Log-structured immutable-segment backing store (`SegmentStore`) behind `moor-wal`.

use std::{
    collections::{BTreeMap, BTreeSet},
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
use semver::Version;
use tracing::{info, warn};

use crate::{
    DatabaseOpenError, DatabaseRelation,
    engine::moor_db::SEQUENCE_COUNT,
    provider::{
        backing_store::{
            BackingApplyTx, BackingSnapshot, BackingStore, ScanAllVisitor, ScanVisitor, StoreMeta,
            WAL_REDB_FILE_NAME,
        },
        fjall_format::CURRENT_DB_VERSION,
        kv_store::REDB_FILE_NAME,
        segment_store::{
            format::{
                IndexEntry, MANIFEST_0_NAME, MANIFEST_1_NAME, Manifest, ManifestSegment,
                NUM_RELATIONS, RecordKind, SEGMENT_FOOTER_LEN, SEGMENT_HEADER_LEN, SegmentFooter,
                SegmentHeader, SegmentTier, decode_index_block, decode_record,
                encode_index_entry_into, encode_record_into, is_tmp_file, parse_segment_file_id,
                relation_to_u8, segment_file_name, segment_tmp_file_name,
            },
            fs::{OsStoreFs, StoreFile, StoreFs, read_exact_at, write_all_at},
        },
    },
};

/// Subdirectory inside a database directory holding `SegmentStore` manifests and `.dat` segments.
pub const SEGMENTS_DIR_NAME: &str = "segments";

const WRITE_FLUSH_BUFFER_BYTES: usize = 256 * 1024;
const STREAM_WRITEBACK_HINT_BYTES: u64 = 4 * 1024 * 1024;
const COALESCE_MAX_GAP_BYTES: u64 = 64 * 1024;
const COALESCE_MAX_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const HARD_CEILING_MIN_DEAD_BYTES: u64 = 256 * 1024 * 1024;

/// Tuning parameters for [`SegmentStore`].
#[derive(Clone, Debug)]
pub struct SegmentStoreConfig {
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
}

impl Default for SegmentStoreConfig {
    fn default() -> Self {
        Self {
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

type KeyDirArray = [RwLock<AHashMap<Box<[u8]>, KeyLoc>>; NUM_RELATIONS];
type RelKey = (u8, Box<[u8]>);

fn new_key_dir() -> KeyDirArray {
    std::array::from_fn(|_| RwLock::new(AHashMap::new()))
}

struct MutableMeta {
    manifest: Manifest,
    fatal_error: Option<String>,
    new_tombstones_since_prune: u64,
    segments_dropped_since_prune: u64,
    gc_cycles: u64,
    tombstone_prune_runs: u64,
    unlink_pins: usize,
    deferred_unlinks: Vec<PathBuf>,
}

struct SegmentStoreInner<FS: StoreFs> {
    fs: FS,
    segments_dir: PathBuf,
    _dir_lock: FS::DirLock,
    config: SegmentStoreConfig,
    key_dir: KeyDirArray,
    segments: RwLock<BTreeMap<u64, Arc<SegmentEntry<FS::File>>>>,
    disk_bytes: AtomicU64,
    /// Serializes apply transactions, GC cycles, manifest writes, and backup pinning.
    write_lock: Mutex<()>,
    meta: Mutex<MutableMeta>,
}

/// Drop-in log-structured immutable-segment backing store behind `moor-wal`.
pub struct SegmentStore<FS: StoreFs = OsStoreFs> {
    inner: Arc<SegmentStoreInner<FS>>,
}

impl<FS: StoreFs> Clone for SegmentStore<FS> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Guard deferring physical unlinking of GC victim files while a live backup copies them.
pub struct UnlinkPinGuard<FS: StoreFs = OsStoreFs> {
    inner: Arc<SegmentStoreInner<FS>>,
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
        for path in to_unlink {
            let _ = self.inner.fs.remove_file(&path);
        }
    }
}

impl SegmentStore<OsStoreFs> {
    /// Open or create a `SegmentStore` inside `<db_dir>/segments` using OS I/O.
    pub fn open(db_dir: &Path) -> Result<(Self, bool), DatabaseOpenError> {
        Self::open_with_fs(db_dir, OsStoreFs, SegmentStoreConfig::default())
    }
}

impl<FS: StoreFs> SegmentStore<FS> {
    /// Open or create a `SegmentStore` using a custom [`StoreFs`] and [`SegmentStoreConfig`].
    pub fn open_with_fs(
        db_dir: &Path,
        fs: FS,
        config: SegmentStoreConfig,
    ) -> Result<(Self, bool), DatabaseOpenError> {
        let segments_dir = db_dir.join(SEGMENTS_DIR_NAME);

        // Guard against opening a Fjall, direct redb, or wal-redb directory as alvar.
        if !fs.exists(&segments_dir) {
            if fs.exists(&db_dir.join(REDB_FILE_NAME)) {
                return Err(DatabaseOpenError::Format {
                    path: db_dir.to_path_buf(),
                    detail: format!(
                        "database directory contains a direct redb file ({REDB_FILE_NAME}), but backend is configured as alvar"
                    ),
                });
            }
            if fs.exists(&db_dir.join(WAL_REDB_FILE_NAME)) {
                return Err(DatabaseOpenError::Format {
                    path: db_dir.to_path_buf(),
                    detail: format!(
                        "database directory contains a wal-redb file ({WAL_REDB_FILE_NAME}), but backend is configured as alvar"
                    ),
                });
            }
            if fs.exists(&db_dir.join("version"))
                || fs.exists(&db_dir.join("partitions"))
                || fs.exists(&db_dir.join("journals"))
            {
                return Err(DatabaseOpenError::Format {
                    path: db_dir.to_path_buf(),
                    detail: "database directory contains a Fjall database, but backend is configured as alvar"
                        .to_string(),
                });
            }
        }

        fs.create_dir_all(&segments_dir)
            .map_err(|e| DatabaseOpenError::Format {
                path: segments_dir.clone(),
                detail: format!("failed to create segments directory: {e}"),
            })?;
        let dir_lock = fs
            .lock_dir(&segments_dir)
            .map_err(|e| DatabaseOpenError::Format {
                path: segments_dir.clone(),
                detail: format!("failed to lock segments directory: {e}"),
            })?;

        let m0_path = segments_dir.join(MANIFEST_0_NAME);
        let m1_path = segments_dir.join(MANIFEST_1_NAME);
        let m0_exists = fs.exists(&m0_path);
        let m1_exists = fs.exists(&m1_path);

        let current_version =
            Version::parse(CURRENT_DB_VERSION).expect("CURRENT_DB_VERSION must be valid semver");
        let (manifest, fresh) = if !m0_exists && !m1_exists {
            let mut log_id = [0u8; 16];
            rand::rng().fill_bytes(&mut log_id);
            let initial = Manifest {
                generation: 0,
                log_id,
                format_version: current_version,
                applied_version: 0,
                sequences: [-1; SEQUENCE_COUNT],
                next_seg_id: 1,
                segments: Vec::new(),
            };
            write_dual_manifest(&fs, &segments_dir, &initial).map_err(|detail| {
                DatabaseOpenError::Format {
                    path: segments_dir.clone(),
                    detail,
                }
            })?;
            (initial, true)
        } else {
            let m0 = if m0_exists {
                read_manifest_file(&fs, &m0_path)
            } else {
                Err("MANIFEST.0 missing".to_string())
            };
            let m1 = if m1_exists {
                read_manifest_file(&fs, &m1_path)
            } else {
                Err("MANIFEST.1 missing".to_string())
            };

            let (chosen, needs_repair_0, needs_repair_1) = match (m0, m1) {
                (Ok(a), Ok(b)) => {
                    if a.generation >= b.generation {
                        let repair1 = a.generation > b.generation || a != b;
                        (a, false, repair1)
                    } else {
                        (b, true, false)
                    }
                }
                (Ok(a), Err(e)) => {
                    warn!(error = %e, "MANIFEST.1 unreadable on open; recovering from MANIFEST.0");
                    (a, false, true)
                }
                (Err(e), Ok(b)) => {
                    warn!(error = %e, "MANIFEST.0 unreadable on open; recovering from MANIFEST.1");
                    (b, true, false)
                }
                (Err(e0), Err(e1)) => {
                    return Err(DatabaseOpenError::Format {
                        path: segments_dir,
                        detail: format!(
                            "both segment store manifests are corrupt or unreadable (MANIFEST.0: {e0}; MANIFEST.1: {e1})"
                        ),
                    });
                }
            };

            if chosen.format_version != current_version {
                return Err(DatabaseOpenError::Format {
                    path: segments_dir,
                    detail: format!(
                        "unsupported alvar format version {} (expected {})",
                        chosen.format_version, current_version
                    ),
                });
            }

            if needs_repair_0 || needs_repair_1 {
                let encoded = chosen
                    .encode()
                    .map_err(|detail| DatabaseOpenError::Format {
                        path: segments_dir.clone(),
                        detail,
                    })?;
                if needs_repair_0 {
                    write_single_manifest(&fs, &segments_dir, MANIFEST_0_NAME, &encoded).map_err(
                        |detail| DatabaseOpenError::Format {
                            path: segments_dir.clone(),
                            detail,
                        },
                    )?;
                }
                if needs_repair_1 {
                    write_single_manifest(&fs, &segments_dir, MANIFEST_1_NAME, &encoded).map_err(
                        |detail| DatabaseOpenError::Format {
                            path: segments_dir.clone(),
                            detail,
                        },
                    )?;
                }
            }
            (chosen, false)
        };

        // Clean up any `.tmp` files and unreferenced `.dat` files left behind by an earlier crash.
        let live_seg_ids: BTreeSet<u64> = manifest.segments.iter().map(|s| s.seg_id).collect();
        let dir_entries = fs
            .list_dir(&segments_dir)
            .map_err(|e| DatabaseOpenError::Format {
                path: segments_dir.clone(),
                detail: format!("failed to list segments directory: {e}"),
            })?;
        for path in dir_entries {
            if is_tmp_file(&path) {
                let _ = fs.remove_file(&path);
            } else if let Some(seg_id) = parse_segment_file_id(&path)
                && !live_seg_ids.contains(&seg_id)
            {
                let _ = fs.remove_file(&path);
            }
        }

        // Open and verify all live segments in ascending seg_id order, rebuilding KeyDir from IndexBlocks.
        let key_dir = new_key_dir();
        let mut segments: BTreeMap<u64, Arc<SegmentEntry<FS::File>>> = BTreeMap::new();
        let mut total_disk_bytes = 0u64;

        for mseg in &manifest.segments {
            let seg_path = segments_dir.join(segment_file_name(mseg.seg_id));
            let file = fs
                .open_read_only(&seg_path)
                .map_err(|e| DatabaseOpenError::Format {
                    path: seg_path.clone(),
                    detail: format!("failed to open referenced segment {}: {e}", mseg.seg_id),
                })?;
            let actual_len = file.file_len().map_err(|e| DatabaseOpenError::Format {
                path: seg_path.clone(),
                detail: format!("failed to stat segment {}: {e}", mseg.seg_id),
            })?;
            if actual_len != mseg.size_bytes {
                return Err(DatabaseOpenError::Format {
                    path: seg_path,
                    detail: format!(
                        "segment {} length mismatch: manifest says {}, disk has {actual_len}",
                        mseg.seg_id, mseg.size_bytes
                    ),
                });
            }
            if actual_len < (SEGMENT_HEADER_LEN + SEGMENT_FOOTER_LEN) as u64 {
                return Err(DatabaseOpenError::Format {
                    path: seg_path,
                    detail: format!("segment {} truncated ({actual_len} bytes)", mseg.seg_id),
                });
            }

            let mut hdr_bytes = [0u8; SEGMENT_HEADER_LEN];
            read_exact_at(&file, 0, &mut hdr_bytes).map_err(|e| DatabaseOpenError::Format {
                path: seg_path.clone(),
                detail: format!("failed reading header of segment {}: {e}", mseg.seg_id),
            })?;
            let hdr =
                SegmentHeader::decode(&hdr_bytes).map_err(|detail| DatabaseOpenError::Format {
                    path: seg_path.clone(),
                    detail,
                })?;
            if hdr.log_id != manifest.log_id || hdr.seg_id != mseg.seg_id || hdr.tier != mseg.tier {
                return Err(DatabaseOpenError::Format {
                    path: seg_path,
                    detail: format!(
                        "segment {} header metadata mismatch against manifest",
                        mseg.seg_id
                    ),
                });
            }

            let mut footer_bytes = [0u8; SEGMENT_FOOTER_LEN];
            read_exact_at(
                &file,
                actual_len - SEGMENT_FOOTER_LEN as u64,
                &mut footer_bytes,
            )
            .map_err(|e| DatabaseOpenError::Format {
                path: seg_path.clone(),
                detail: format!("failed reading footer of segment {}: {e}", mseg.seg_id),
            })?;
            let footer = SegmentFooter::decode(&footer_bytes).map_err(|detail| {
                DatabaseOpenError::Format {
                    path: seg_path.clone(),
                    detail,
                }
            })?;
            if footer.total_file_bytes != actual_len
                || footer.index_offset < SEGMENT_HEADER_LEN as u64
                || footer.index_offset.saturating_add(footer.index_len)
                    != actual_len - SEGMENT_FOOTER_LEN as u64
            {
                return Err(DatabaseOpenError::Format {
                    path: seg_path,
                    detail: format!("segment {} footer offsets invalid", mseg.seg_id),
                });
            }

            let index_entries = read_and_verify_index(&file, &footer).map_err(|detail| {
                DatabaseOpenError::Format {
                    path: seg_path.clone(),
                    detail,
                }
            })?;

            let data_bytes = footer.index_offset - SEGMENT_HEADER_LEN as u64;
            let entry = Arc::new(SegmentEntry {
                seg_id: mseg.seg_id,
                tier: mseg.tier,
                size_bytes: actual_len,
                data_bytes,
                index_offset: footer.index_offset,
                index_len: footer.index_len,
                record_count: footer.record_count,
                index_crc32: footer.index_crc32,
                file: Arc::new(file),
                live_bytes: AtomicU64::new(0),
                live_records: AtomicU64::new(0),
                tombstones: AtomicU64::new(0),
                tombstone_bytes: AtomicU64::new(0),
            });

            for idx in index_entries {
                let rel_idx = relation_to_u8(idx.relation) as usize;
                let mut dir = key_dir[rel_idx].write();
                match idx.kind {
                    RecordKind::Put => {
                        let new_loc = KeyLoc {
                            seg_id: mseg.seg_id,
                            record_offset: idx.record_offset,
                            record_bytes: idx.record_bytes,
                            val_len: idx.val_len,
                        };
                        if let Some(old) = dir.insert(idx.key, new_loc)
                            && let Some(old_seg) = segments.get(&old.seg_id)
                        {
                            old_seg
                                .live_bytes
                                .fetch_sub(old.record_bytes as u64, Ordering::Relaxed);
                            old_seg.live_records.fetch_sub(1, Ordering::Relaxed);
                        }
                        entry
                            .live_bytes
                            .fetch_add(idx.record_bytes as u64, Ordering::Relaxed);
                        entry.live_records.fetch_add(1, Ordering::Relaxed);
                    }
                    RecordKind::Delete => {
                        if let Some(old) = dir.remove(&idx.key)
                            && let Some(old_seg) = segments.get(&old.seg_id)
                        {
                            old_seg
                                .live_bytes
                                .fetch_sub(old.record_bytes as u64, Ordering::Relaxed);
                            old_seg.live_records.fetch_sub(1, Ordering::Relaxed);
                        }
                        entry.tombstones.fetch_add(1, Ordering::Relaxed);
                        entry
                            .tombstone_bytes
                            .fetch_add(idx.record_bytes as u64, Ordering::Relaxed);
                    }
                }
            }

            total_disk_bytes = total_disk_bytes.saturating_add(actual_len);
            segments.insert(mseg.seg_id, entry);
        }

        let inner = Arc::new(SegmentStoreInner {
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
        self.inner
            .fs
            .create_dir_all(dest_segments_dir)
            .map_err(|e| format!("failed to create backup directory: {e}"))?;
        let manifest = self.inner.meta.lock().manifest.clone();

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
        let _ = self.inner.fs.sync_dir(dest_segments_dir);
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
}

/// Active apply transaction streaming deduplicated records into size-tiered `.tmp` segments.
pub struct SegmentApplyTx<'a, FS: StoreFs = OsStoreFs> {
    store: &'a SegmentStoreInner<FS>,
    _write_guard: parking_lot::MutexGuard<'a, ()>,
    next_seg_id: u64,
    applied_version_hint: u64,
    log_id: [u8; 16],
    small_writer: Option<SegmentWriter<FS>>,
    large_writer: Option<SegmentWriter<FS>>,
    seen_keys: AHashSet<(u8, Box<[u8]>)>,
    staged_updates: Vec<StagedKeyUpdate>,
}

enum StagedKeyUpdate {
    Put {
        relation: DatabaseRelation,
        key: Box<[u8]>,
        loc: KeyLoc,
    },
    Delete {
        relation: DatabaseRelation,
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
    fn create(
        fs: FS,
        segments_dir: PathBuf,
        seg_id: u64,
        tier: SegmentTier,
        log_id: [u8; 16],
        applied_version: u64,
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
        let unhinted = self.write_offset.saturating_sub(self.flushed_hint_offset);
        if unhinted >= STREAM_WRITEBACK_HINT_BYTES {
            let file = self.file.as_ref().expect("writer file open");
            file.hint_flush_range(self.flushed_hint_offset, unhinted);
            self.flushed_hint_offset = self.write_offset;
        }
        Ok(())
    }

    fn append_put(
        &mut self,
        relation: DatabaseRelation,
        key: &[u8],
        value: &[u8],
    ) -> Result<KeyLoc, String> {
        let record_offset = self.current_offset();
        let record_bytes = encode_record_into(
            &mut self.write_buf,
            relation,
            RecordKind::Put,
            0,
            key,
            value,
        )?;
        let val_len = value.len() as u32;
        encode_index_entry_into(
            &mut self.index_buf,
            relation,
            RecordKind::Put,
            0,
            key,
            val_len,
            record_offset,
        );
        self.record_count += 1;
        self.live_bytes = self.live_bytes.saturating_add(record_bytes as u64);
        self.live_records += 1;
        if self.write_buf.len() >= WRITE_FLUSH_BUFFER_BYTES {
            self.flush_buf()?;
        }
        Ok(KeyLoc {
            seg_id: self.seg_id,
            record_offset,
            record_bytes,
            val_len,
        })
    }

    fn append_delete(
        &mut self,
        relation: DatabaseRelation,
        key: &[u8],
        origin_id: u64,
    ) -> Result<u32, String> {
        let record_offset = self.current_offset();
        let record_bytes = encode_record_into(
            &mut self.write_buf,
            relation,
            RecordKind::Delete,
            origin_id,
            key,
            &[],
        )?;
        encode_index_entry_into(
            &mut self.index_buf,
            relation,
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
        let index_len = self.index_buf.len() as u64;
        let index_crc32 = crc32fast::hash(&self.index_buf);
        let total_file_bytes = index_offset
            .saturating_add(index_len)
            .saturating_add(SEGMENT_FOOTER_LEN as u64);
        let footer = SegmentFooter {
            index_offset,
            index_len,
            record_count: self.record_count,
            index_crc32,
            total_file_bytes,
        }
        .encode();

        {
            let file = self.file.as_mut().expect("writer file open");
            if !self.index_buf.is_empty() {
                write_all_at(file, index_offset, &self.index_buf).map_err(|e| {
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

        let ro_file = self
            .fs
            .open_read_only(&final_path)
            .map_err(|e| format!("failed reopening sealed segment {}: {e}", self.seg_id))?;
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

impl<FS: StoreFs> SegmentApplyTx<'_, FS> {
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
            )?);
        }
        Ok(self.large_writer.as_mut().unwrap())
    }

    fn record_seen_key(
        &mut self,
        relation: DatabaseRelation,
        key: &[u8],
    ) -> Result<Box<[u8]>, String> {
        let rel_u8 = relation_to_u8(relation);
        let boxed: Box<[u8]> = key.to_vec().into_boxed_slice();
        if !self.seen_keys.insert((rel_u8, boxed.clone())) {
            return Err(format!(
                "duplicate key in single SegmentApplyTx for relation {}",
                relation.as_str()
            ));
        }
        Ok(boxed)
    }
}

impl<FS: StoreFs> BackingApplyTx for SegmentApplyTx<'_, FS> {
    fn put(&mut self, relation: DatabaseRelation, key: &[u8], value: &[u8]) -> Result<(), String> {
        let boxed_key = self.record_seen_key(relation, key)?;
        let is_large = value.len() > self.store.config.tier_threshold_bytes;
        let loc = if is_large {
            self.ensure_large_writer()?
                .append_put(relation, key, value)?
        } else {
            self.ensure_small_writer()?
                .append_put(relation, key, value)?
        };
        self.staged_updates.push(StagedKeyUpdate::Put {
            relation,
            key: boxed_key,
            loc,
        });
        Ok(())
    }

    fn delete(&mut self, relation: DatabaseRelation, key: &[u8]) -> Result<(), String> {
        let boxed_key = self.record_seen_key(relation, key)?;
        let exists_on_disk = self.store.key_dir[relation_to_u8(relation) as usize]
            .read()
            .contains_key(key);
        if !exists_on_disk {
            return Ok(());
        }
        let writer = self.ensure_small_writer()?;
        let origin_id = writer.seg_id;
        writer.append_delete(relation, key, origin_id)?;
        self.staged_updates.push(StagedKeyUpdate::Delete {
            relation,
            key: boxed_key,
        });
        Ok(())
    }

    fn commit_durable(
        mut self,
        applied_version: u64,
        sequences: &[i64; SEQUENCE_COUNT],
    ) -> Result<(), String> {
        if let Some(ref fatal) = self.store.meta.lock().fatal_error {
            return Err(format!("SegmentStore is in fatal state: {fatal}"));
        }

        let mut finished = Vec::with_capacity(2);
        if let Some(sw) = self.small_writer.take() {
            finished.push(sw.finish()?);
        }
        if let Some(lw) = self.large_writer.take() {
            finished.push(lw.finish()?);
        }
        let created_seg_ids: Vec<u64> = finished.iter().map(|f| f.manifest_seg.seg_id).collect();
        if !finished.is_empty()
            && let Err(e) = self.store.fs.sync_dir(&self.store.segments_dir)
        {
            for seg_id in &created_seg_ids {
                let _ = self
                    .store
                    .fs
                    .remove_file(&self.store.segments_dir.join(segment_file_name(*seg_id)));
            }
            return Err(format!("failed syncing segments dir after apply: {e}"));
        }
        // Keep segments sorted strictly ascending by seg_id in the manifest.
        finished.sort_by_key(|f| f.manifest_seg.seg_id);

        let new_tombstones: u64 = finished
            .iter()
            .map(|f| f.entry.tombstones.load(Ordering::Relaxed))
            .sum();

        let new_manifest = {
            let meta = self.store.meta.lock();
            let mut m = meta.manifest.clone();
            m.generation = m.generation.saturating_add(1);
            m.applied_version = applied_version;
            m.sequences = *sequences;
            m.next_seg_id = self.next_seg_id;
            for f in &finished {
                m.segments.push(f.manifest_seg);
            }
            m
        };

        self.store
            .commit_manifest_or_latch(&new_manifest, &created_seg_ids)?;

        // Update in-memory SegmentTable, KeyDir, and liveness counters.
        let mut added_disk_bytes = 0u64;
        {
            let mut segs = self.store.segments.write();
            for f in finished {
                added_disk_bytes = added_disk_bytes.saturating_add(f.manifest_seg.size_bytes);
                segs.insert(f.manifest_seg.seg_id, f.entry);
            }
        }
        self.store
            .disk_bytes
            .fetch_add(added_disk_bytes, Ordering::Relaxed);

        let mut dead_bytes_created = 0u64;
        {
            let segs = self.store.segments.read();
            for upd in self.staged_updates.drain(..) {
                match upd {
                    StagedKeyUpdate::Put { relation, key, loc } => {
                        let rel_idx = relation_to_u8(relation) as usize;
                        let mut dir = self.store.key_dir[rel_idx].write();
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
                    StagedKeyUpdate::Delete { relation, key } => {
                        let rel_idx = relation_to_u8(relation) as usize;
                        let mut dir = self.store.key_dir[rel_idx].write();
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

        {
            let mut meta = self.store.meta.lock();
            meta.manifest = new_manifest;
            meta.new_tombstones_since_prune = meta
                .new_tombstones_since_prune
                .saturating_add(new_tombstones);
        }

        // Run bounded background GC while still holding `_write_guard`. Any GC failure (e.g.
        // ENOSPC during copy-forward) leaves the committed apply intact and logs a warning.
        if let Err(err) = self.store.run_gc_under_lock(dead_bytes_created, false) {
            warn!(error = %err, "SegmentStore background GC failed after committed apply");
        }

        Ok(())
    }
}

/// Point-in-time snapshot pinning `KeyDir` and open `Arc<F>` segment handles against GC unlinks.
pub struct SegmentSnapshot<F: StoreFile = super::fs::OsStoreFile> {
    key_dir: [AHashMap<Box<[u8]>, KeyLoc>; NUM_RELATIONS],
    segments: BTreeMap<u64, Arc<SegmentEntry<F>>>,
}

impl<F: StoreFile> BackingSnapshot for SegmentSnapshot<F> {
    fn get(&self, relation: DatabaseRelation, key: &[u8]) -> Result<Option<ByteView>, String> {
        let rel_idx = relation_to_u8(relation) as usize;
        let Some(&loc) = self.key_dir[rel_idx].get(key) else {
            return Ok(None);
        };
        let seg = self
            .segments
            .get(&loc.seg_id)
            .ok_or_else(|| format!("snapshot missing segment {}", loc.seg_id))?;
        read_put_value_at(&*seg.file, loc, relation, key).map(Some)
    }

    fn scan_relation(
        &self,
        relation: DatabaseRelation,
        visit: ScanVisitor<'_>,
    ) -> Result<(), String> {
        let rel_idx = relation_to_u8(relation) as usize;
        let mut entries: Vec<(&[u8], KeyLoc)> = self.key_dir[rel_idx]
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
                |&(k, _)| (relation, k),
                &mut buf,
                |&(k, _), val| visit(k, val),
            )?;
            start = end;
        }
        Ok(())
    }
}

impl<FS: StoreFs> BackingStore for SegmentStore<FS> {
    type ApplyTx<'a> = SegmentApplyTx<'a, FS>;
    type Snapshot = SegmentSnapshot<FS::File>;

    fn metadata(&self) -> Result<StoreMeta, String> {
        let m = &self.inner.meta.lock().manifest;
        Ok(StoreMeta {
            format_version: m.format_version.clone(),
            log_id: m.log_id,
            applied_version: m.applied_version,
            sequences: m.sequences,
        })
    }

    fn scan_relation(
        &self,
        relation: DatabaseRelation,
        visit: ScanVisitor<'_>,
    ) -> Result<(), String> {
        let rel_idx = relation_to_u8(relation) as usize;
        // Clone `segments` while holding `key_dir.read()` so GC cannot repoint keys and remove
        // victim segments between capturing `entries` and pinning their `Arc<SegmentEntry>` handles.
        let (mut entries, segs_snapshot) = {
            let dir = self.inner.key_dir[rel_idx].read();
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
                .ok_or_else(|| format!("missing segment {seg_id} during scan_relation"))?;
            read_segment_puts_coalesced(
                &*seg.file,
                &entries[start..end],
                |&(_, loc)| loc,
                |(k, _)| (relation, k.as_ref()),
                &mut buf,
                |(k, _), val| visit(k, val),
            )?;
            start = end;
        }
        Ok(())
    }

    fn scan_all(&self, visit: ScanAllVisitor<'_>) -> Result<(), String> {
        // Single coalesced sequential pass across live segments, bridging small dead gaps
        // into multi-MiB reads instead of issuing one pread per record.
        let segs: Vec<Arc<SegmentEntry<FS::File>>> =
            self.inner.segments.read().values().cloned().collect();
        let mut buf = Vec::new();
        let mut live_entries: Vec<(DatabaseRelation, Box<[u8]>, KeyLoc)> = Vec::new();
        for seg in segs {
            if seg.live_records.load(Ordering::Relaxed) == 0 {
                continue;
            }
            live_entries.clear();
            let index_entries = read_segment_index(&seg)?;
            for idx in index_entries {
                if idx.kind != RecordKind::Put {
                    continue;
                }
                let rel_idx = relation_to_u8(idx.relation) as usize;
                let is_live = self.inner.key_dir[rel_idx]
                    .read()
                    .get(idx.key.as_ref())
                    .is_some_and(|loc| {
                        loc.seg_id == seg.seg_id && loc.record_offset == idx.record_offset
                    });
                if !is_live {
                    continue;
                }
                live_entries.push((
                    idx.relation,
                    idx.key,
                    KeyLoc {
                        seg_id: seg.seg_id,
                        record_offset: idx.record_offset,
                        record_bytes: idx.record_bytes,
                        val_len: idx.val_len,
                    },
                ));
            }
            read_segment_puts_coalesced(
                &*seg.file,
                &live_entries,
                |&(_, _, loc)| loc,
                |(rel, k, _)| (*rel, k.as_ref()),
                &mut buf,
                |(rel, k, _), val| visit(*rel, k, val),
            )?;
        }
        Ok(())
    }

    fn get(&self, relation: DatabaseRelation, key: &[u8]) -> Result<Option<ByteView>, String> {
        let rel_idx = relation_to_u8(relation) as usize;
        let (loc, file) = {
            let dir = self.inner.key_dir[rel_idx].read();
            let Some(&loc) = dir.get(key) else {
                return Ok(None);
            };
            let segs = self.inner.segments.read();
            let seg = segs
                .get(&loc.seg_id)
                .ok_or_else(|| format!("missing segment {} for get", loc.seg_id))?;
            (loc, Arc::clone(&seg.file))
        };
        read_put_value_at(&*file, loc, relation, key).map(Some)
    }

    fn snapshot(&self) -> Result<Self::Snapshot, String> {
        let _guard = self.inner.write_lock.lock();
        let key_dir = std::array::from_fn(|i| self.inner.key_dir[i].read().clone());
        let segments = self.inner.segments.read().clone();
        Ok(SegmentSnapshot { key_dir, segments })
    }

    fn begin_apply(&self) -> Result<Self::ApplyTx<'_>, String> {
        let write_guard = self.inner.write_lock.lock();
        let (next_seg_id, applied_version_hint, log_id) = {
            let meta = self.inner.meta.lock();
            if let Some(ref fatal) = meta.fatal_error {
                return Err(format!("SegmentStore is in fatal state: {fatal}"));
            }
            let m = &meta.manifest;
            (m.next_seg_id, m.applied_version, m.log_id)
        };
        Ok(SegmentApplyTx {
            store: &self.inner,
            _write_guard: write_guard,
            next_seg_id,
            applied_version_hint,
            log_id,
            small_writer: None,
            large_writer: None,
            seen_keys: AHashSet::new(),
            staged_updates: Vec::new(),
        })
    }

    fn compact(&self) -> Result<(u64, u64), String> {
        let _guard = self.inner.write_lock.lock();
        if let Some(ref fatal) = self.inner.meta.lock().fatal_error {
            return Err(format!("SegmentStore is in fatal state: {fatal}"));
        }
        let before = self.disk_bytes();
        self.inner.run_gc_under_lock(0, true)?;
        let after = self.disk_bytes();
        info!(before, after, "Completed SegmentStore compaction");
        Ok((before, after))
    }

    fn disk_bytes(&self) -> u64 {
        self.inner.disk_bytes.load(Ordering::Relaxed)
    }
}

impl<FS: StoreFs> SegmentStoreInner<FS> {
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
                for bucket in &buckets {
                    let trigger = if force_full {
                        2
                    } else {
                        self.config.pack_bucket_trigger
                    };
                    if bucket.len() >= trigger {
                        for seg in bucket {
                            chosen_ids.insert(seg.seg_id);
                        }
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

        if prune_tombstones && did_prune_pass {
            let mut meta = self.meta.lock();
            meta.new_tombstones_since_prune = 0;
            meta.segments_dropped_since_prune = 0;
            meta.tombstone_prune_runs += 1;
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
            // MANIFEST.0 did not rename cleanly; latch fatal so segment IDs are never reused
            // in-process after an uncertain directory/manifest error, and clean up any `.dat`
            // files only if MANIFEST.0 was definitely not updated to this generation.
            let m0_matches = read_manifest_file(&self.fs, &self.segments_dir.join(MANIFEST_0_NAME))
                .is_ok_and(|m| m.generation == new_manifest.generation);
            if !m0_matches {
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
            "SegmentStore dropped completely dead segments"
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

        let mut finished: Vec<FinishedSegment<FS::File>> = Vec::new();
        let mut writer: Option<SegmentWriter<FS>> = None;
        let mut moved_keys: Vec<(DatabaseRelation, Box<[u8]>, KeyLoc)> = Vec::new();
        let mut live_copied_bytes = 0u64;
        let mut read_buf = Vec::new();

        // Collect candidate tombstones first (only O(tombstones in victims), never O(all DB keys)).
        let mut candidate_tombstones: AHashMap<RelKey, (DatabaseRelation, u64)> = AHashMap::new();

        let mut live_puts: Vec<(DatabaseRelation, Box<[u8]>, KeyLoc)> = Vec::new();

        for victim in victims {
            live_puts.clear();
            let index_entries = read_segment_index(victim)?;
            for idx in index_entries {
                match idx.kind {
                    RecordKind::Put => {
                        let rel_idx = relation_to_u8(idx.relation) as usize;
                        let is_live = self.key_dir[rel_idx]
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
                            idx.relation,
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
                        let rel_idx = relation_to_u8(idx.relation) as usize;
                        if self.key_dir[rel_idx].read().contains_key(idx.key.as_ref()) {
                            // Key was re-inserted in a newer segment; tombstone superseded.
                            continue;
                        }
                        if remaining_min_id >= idx.origin_id {
                            // No remaining segment is older than origin_id; safe to drop.
                            continue;
                        }
                        candidate_tombstones
                            .entry((relation_to_u8(idx.relation), idx.key))
                            .and_modify(|(_, orig)| {
                                if idx.origin_id > *orig {
                                    *orig = idx.origin_id;
                                }
                            })
                            .or_insert((idx.relation, idx.origin_id));
                    }
                }
            }

            // Read surviving records from this victim in coalesced multi-MiB chunks rather than
            // issuing one pread per record.
            read_segment_puts_coalesced(
                &*victim.file,
                &live_puts,
                |&(_, _, loc)| loc,
                |(rel, k, _)| (*rel, k.as_ref()),
                &mut read_buf,
                |(relation, key, loc), val_slice| {
                    // Roll output segment at target_segment_bytes so huge compactions don't
                    // emit a single multi-GiB file.
                    let should_roll = writer.as_ref().is_some_and(|w| {
                        w.record_count > 0
                            && w.current_offset().saturating_add(loc.record_bytes as u64)
                                > self.config.target_segment_bytes
                    });
                    if should_roll && let Some(w) = writer.take() {
                        finished.push(w.finish()?);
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
                        )?);
                    }
                    let new_loc = writer
                        .as_mut()
                        .unwrap()
                        .append_put(*relation, key, val_slice)?;
                    live_copied_bytes =
                        live_copied_bytes.saturating_add(new_loc.record_bytes as u64);
                    moved_keys.push((*relation, key.clone(), new_loc));
                    Ok(())
                },
            )?;
        }

        // If index-assisted pruning is active and candidate tombstones exist, scan ONLY older
        // IndexBlock trailers and check membership against `candidate_tombstones` (O(candidates)
        // memory, never allocating a map of every Put key in the database).
        let retained_tombstones: Vec<(DatabaseRelation, Box<[u8]>, u64)> = if prune_tombstones
            && !candidate_tombstones.is_empty()
            && remaining_min_id < u64::MAX
        {
            let max_origin = candidate_tombstones
                .values()
                .map(|&(_, orig)| orig)
                .max()
                .unwrap_or(0);
            let mut pinned: AHashSet<RelKey> = AHashSet::new();
            for rem in &remaining_segs {
                if rem.seg_id >= max_origin {
                    break;
                }
                let entries = read_segment_index(rem)?;
                for e in entries {
                    if e.kind == RecordKind::Put {
                        let rk = (relation_to_u8(e.relation), e.key);
                        if let Some(&(_, orig)) = candidate_tombstones.get(&rk)
                            && rem.seg_id < orig
                        {
                            pinned.insert(rk);
                        }
                    }
                }
            }
            candidate_tombstones
                .into_iter()
                .filter_map(|(rk, (rel, orig))| pinned.contains(&rk).then_some((rel, rk.1, orig)))
                .collect()
        } else {
            candidate_tombstones
                .into_iter()
                .map(|(rk, (rel, orig))| (rel, rk.1, orig))
                .collect()
        };

        // Write retained tombstones into output segment(s).
        for (relation, key, origin_id) in retained_tombstones {
            let should_roll = writer.as_ref().is_some_and(|w| {
                w.record_count > 0 && w.current_offset() > self.config.target_segment_bytes
            });
            if should_roll && let Some(w) = writer.take() {
                finished.push(w.finish()?);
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
                )?);
            }
            writer
                .as_mut()
                .unwrap()
                .append_delete(relation, &key, origin_id)?;
        }

        if let Some(w) = writer.take() {
            finished.push(w.finish()?);
        }
        let created_seg_ids: Vec<u64> = finished.iter().map(|f| f.manifest_seg.seg_id).collect();
        if !finished.is_empty()
            && let Err(e) = self.fs.sync_dir(&self.segments_dir)
        {
            for seg_id in &created_seg_ids {
                let _ = self
                    .fs
                    .remove_file(&self.segments_dir.join(segment_file_name(*seg_id)));
            }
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
        for (relation, key, new_loc) in moved_keys {
            let rel_idx = relation_to_u8(relation) as usize;
            let mut dir = self.key_dir[rel_idx].write();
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
            "Completed SegmentStore GC rewrite"
        );
        Ok(live_copied_bytes)
    }

    fn unlink_or_defer_segments(&self, seg_ids: &[u64]) {
        let mut meta = self.meta.lock();
        if meta.unlink_pins > 0 {
            for &id in seg_ids {
                meta.deferred_unlinks
                    .push(self.segments_dir.join(segment_file_name(id)));
            }
            return;
        }
        drop(meta);
        for &id in seg_ids {
            let _ = self
                .fs
                .remove_file(&self.segments_dir.join(segment_file_name(id)));
        }
    }
}

fn read_manifest_file<FS: StoreFs>(fs: &FS, path: &Path) -> Result<Manifest, String> {
    let file = fs
        .open_read_only(path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let len = file
        .file_len()
        .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    let mut buf = vec![0u8; len as usize];
    read_exact_at(&file, 0, &mut buf)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    Manifest::decode(&buf)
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

fn read_and_verify_index<F: StoreFile>(
    file: &F,
    footer: &SegmentFooter,
) -> Result<Vec<IndexEntry>, String> {
    let mut buf = vec![0u8; footer.index_len as usize];
    if !buf.is_empty() {
        read_exact_at(file, footer.index_offset, &mut buf)
            .map_err(|e| format!("failed to read segment index block: {e}"))?;
    }
    let crc = crc32fast::hash(&buf);
    if crc != footer.index_crc32 {
        return Err(format!(
            "segment index block CRC mismatch (expected {:#x}, got {crc:#x})",
            footer.index_crc32
        ));
    }
    decode_index_block(&buf, footer.record_count)
}

fn read_segment_index<F: StoreFile>(seg: &SegmentEntry<F>) -> Result<Vec<IndexEntry>, String> {
    let footer = SegmentFooter {
        index_offset: seg.index_offset,
        index_len: seg.index_len,
        record_count: seg.record_count,
        index_crc32: seg.index_crc32,
        total_file_bytes: seg.size_bytes,
    };
    read_and_verify_index(&*seg.file, &footer)
}

fn verify_put_record_slice<'a>(
    rec_slice: &'a [u8],
    loc: KeyLoc,
    expected_rel: DatabaseRelation,
    expected_key: &[u8],
) -> Result<&'a [u8], String> {
    let rec = decode_record(rec_slice)?;
    if rec.kind != RecordKind::Put {
        return Err(format!(
            "expected Put record at seg {} offset {}, found {:?}",
            loc.seg_id, loc.record_offset, rec.kind
        ));
    }
    if rec.relation != expected_rel || rec.key != expected_key {
        return Err(format!(
            "key/relation mismatch at seg {} offset {} (expected {}, got {})",
            loc.seg_id,
            loc.record_offset,
            expected_rel.as_str(),
            rec.relation.as_str()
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
    Ok(rec.value)
}

/// Read a slice of live `Put` records from a single segment (sorted ascending by `record_offset`),
/// coalescing adjacent records separated by at most [`COALESCE_MAX_GAP_BYTES`] into contiguous
/// reads up to [`COALESCE_MAX_CHUNK_BYTES`]. Records larger than `COALESCE_MAX_CHUNK_BYTES` are
/// read whole in a single `pread`.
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
    MetaFn: Fn(&T) -> (DatabaseRelation, &[u8]),
    VisitFn: FnMut(&T, &[u8]) -> Result<(), String>,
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
            let (rel, key) = meta_of(item);
            let val = verify_put_record_slice(&buf[rel_off..rec_end], loc, rel, key)?;
            visit(item, val)?;
        }
        i = j;
    }
    Ok(())
}

fn read_put_value_at<F: StoreFile>(
    file: &F,
    loc: KeyLoc,
    expected_rel: DatabaseRelation,
    expected_key: &[u8],
) -> Result<ByteView, String> {
    let mut buf = vec![0u8; loc.record_bytes as usize];
    read_exact_at(file, loc.record_offset, &mut buf).map_err(|e| {
        format!(
            "failed reading record at seg {} offset {}: {e}",
            loc.seg_id, loc.record_offset
        )
    })?;
    let val = verify_put_record_slice(&buf, loc, expected_rel, expected_key)?;
    Ok(ByteView::from(val.to_vec()))
}

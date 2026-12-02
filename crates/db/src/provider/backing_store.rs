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

//! Store-neutral backing store trait behind the WAL, plus the chunked `redb` implementation.
//!
//! Values larger than [`BLOB_INLINE_THRESHOLD`] are stored out-of-line in fixed-size
//! [`BLOB_CHUNK_SIZE`] chunks (60 KiB, fitting cleanly inside a 64 KiB `redb` page with key
//! and leaf overhead). This eliminates both power-of-2 buddy-allocator rounding waste and
//! 8 MiB leaf-page neighbor CoW spikes. Stale chunks are deleted atomically inside the same
//! `redb::WriteTransaction` whenever a key is overwritten, shrunk, or deleted.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use byteview::ByteView;
use parking_lot::RwLock;
use redb::{
    CompactionMode, Durability, ReadableDatabase, ReadableTable, TableDefinition, TableError,
};
use semver::Version;
use tracing::{info, warn};

use crate::{
    DatabaseOpenError, DatabaseRelation, RedbConfig,
    engine::moor_db::SEQUENCE_COUNT,
    provider::{
        fjall_format::{CURRENT_DB_VERSION, VERSION_KEY},
        kv_store::REDB_FILE_NAME,
    },
};

/// File name for a WAL-backed redb store inside a database directory.
pub const WAL_REDB_FILE_NAME: &str = "world.wal.redb";

/// Maximum encoded value size kept inline in a relation table before chunking into `blobs`.
pub const BLOB_INLINE_THRESHOLD: usize = 16 * 1024; // 16 KiB

/// Chunk size for out-of-line blobs (60 KiB fits comfortably inside a 64 KiB redb page).
pub const BLOB_CHUNK_SIZE: usize = 60 * 1024; // 60 KiB

const TAG_INLINE: u8 = 0x00;
const TAG_BLOB: u8 = 0x01;
const BLOB_PTR_LEN: usize = 1 + 8 + 8 + 4; // tag + blob_id + total_len + chunk_count

const META_TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> =
    TableDefinition::new("wal_meta");
const BLOBS_TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> =
    TableDefinition::new("wal_blobs");

const META_KEY_LOG_ID: &[u8] = b"log_id";
const META_KEY_APPLIED_VERSION: &[u8] = b"applied_version";
const META_KEY_NEXT_BLOB_ID: &[u8] = b"next_blob_id";
const META_KEY_SEQUENCES: &[u8] = b"sequences";

#[inline]
const fn rel_table(name: &'static str) -> TableDefinition<'static, &'static [u8], &'static [u8]> {
    TableDefinition::new(name)
}

/// Persistent metadata stored atomically alongside the last durable apply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreMeta {
    pub format_version: Version,
    pub log_id: [u8; 16],
    pub applied_version: u64,
    pub sequences: [i64; SEQUENCE_COUNT],
}

/// Callback invoked for each `(key, value)` pair during a backing-store relation scan.
pub type ScanVisitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> Result<(), String>;

/// Callback invoked for each `(relation, key, value)` tuple during a single-pass full scan.
pub type ScanAllVisitor<'a> =
    &'a mut dyn FnMut(DatabaseRelation, &[u8], &[u8]) -> Result<(), String>;

/// Store-neutral interface for a persistent store updated lazily behind a WAL.
///
/// Designed so `redb`, SQLite, PostgreSQL, or immutable run files can fill the same slot.
pub trait BackingStore: Send + Sync + 'static {
    type ApplyTx<'a>: BackingApplyTx
    where
        Self: 'a;
    type Snapshot: BackingSnapshot;

    fn metadata(&self) -> Result<StoreMeta, String>;

    fn scan_relation(
        &self,
        relation: DatabaseRelation,
        visit: ScanVisitor<'_>,
    ) -> Result<(), String>;

    /// Scan all relations in a single pass. Defaults to scanning each relation independently.
    fn scan_all(&self, visit: ScanAllVisitor<'_>) -> Result<(), String> {
        for &relation in DatabaseRelation::ALL {
            self.scan_relation(relation, &mut |k, v| visit(relation, k, v))?;
        }
        Ok(())
    }

    fn get(&self, relation: DatabaseRelation, key: &[u8]) -> Result<Option<ByteView>, String>;

    fn snapshot(&self) -> Result<Self::Snapshot, String>;

    fn begin_apply(&self) -> Result<Self::ApplyTx<'_>, String>;

    fn compact(&self) -> Result<(u64, u64), String>;

    fn disk_bytes(&self) -> u64;
}

pub trait BackingApplyTx {
    fn put(&mut self, relation: DatabaseRelation, key: &[u8], value: &[u8]) -> Result<(), String>;
    fn delete(&mut self, relation: DatabaseRelation, key: &[u8]) -> Result<(), String>;
    fn commit_durable(
        self,
        applied_version: u64,
        sequences: &[i64; SEQUENCE_COUNT],
    ) -> Result<(), String>;
}

pub trait BackingSnapshot: Send + Sync + 'static {
    fn get(&self, relation: DatabaseRelation, key: &[u8]) -> Result<Option<ByteView>, String>;
    fn scan_relation(
        &self,
        relation: DatabaseRelation,
        visit: ScanVisitor<'_>,
    ) -> Result<(), String>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BlobPointer {
    blob_id: u64,
    total_len: u64,
    chunk_count: u32,
}

impl BlobPointer {
    fn encode(&self) -> [u8; BLOB_PTR_LEN] {
        let mut out = [0u8; BLOB_PTR_LEN];
        out[0] = TAG_BLOB;
        out[1..9].copy_from_slice(&self.blob_id.to_le_bytes());
        out[9..17].copy_from_slice(&self.total_len.to_le_bytes());
        out[17..21].copy_from_slice(&self.chunk_count.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() != BLOB_PTR_LEN || bytes[0] != TAG_BLOB {
            return Err(format!("invalid blob pointer ({} bytes)", bytes.len()));
        }
        Ok(Self {
            blob_id: u64::from_le_bytes(bytes[1..9].try_into().unwrap()),
            total_len: u64::from_le_bytes(bytes[9..17].try_into().unwrap()),
            chunk_count: u32::from_le_bytes(bytes[17..21].try_into().unwrap()),
        })
    }
}

fn blob_chunk_key(blob_id: u64, chunk_idx: u32) -> [u8; 12] {
    let mut key = [0u8; 12];
    key[0..8].copy_from_slice(&blob_id.to_be_bytes());
    key[8..12].copy_from_slice(&chunk_idx.to_be_bytes());
    key
}

fn encode_sequences(sequences: &[i64; SEQUENCE_COUNT]) -> [u8; SEQUENCE_COUNT * 8] {
    let mut out = [0u8; SEQUENCE_COUNT * 8];
    for (i, &val) in sequences.iter().enumerate() {
        out[i * 8..(i + 1) * 8].copy_from_slice(&val.to_le_bytes());
    }
    out
}

fn decode_sequences(bytes: &[u8]) -> Result<[i64; SEQUENCE_COUNT], String> {
    if bytes.len() != SEQUENCE_COUNT * 8 {
        return Err(format!(
            "invalid sequences length: expected {}, got {}",
            SEQUENCE_COUNT * 8,
            bytes.len()
        ));
    }
    let mut out = [-1i64; SEQUENCE_COUNT];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = i64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap());
    }
    Ok(out)
}

fn read_value_with_blobs<T: ReadableTable<&'static [u8], &'static [u8]>>(
    raw: &[u8],
    blobs_table: Option<&T>,
) -> Result<Vec<u8>, String> {
    let Some(&tag) = raw.first() else {
        return Err("empty tagged value in backing store".to_string());
    };
    match tag {
        TAG_INLINE => Ok(raw[1..].to_vec()),
        TAG_BLOB => {
            let ptr = BlobPointer::decode(raw)?;
            let blobs = blobs_table
                .ok_or_else(|| "missing wal_blobs table while reading blob pointer".to_string())?;
            let total_len = usize::try_from(ptr.total_len)
                .map_err(|_| format!("blob length {} exceeds usize", ptr.total_len))?;
            let mut out = Vec::with_capacity(total_len);
            if ptr.chunk_count > 0 {
                let start = blob_chunk_key(ptr.blob_id, 0);
                let end = blob_chunk_key(ptr.blob_id, ptr.chunk_count - 1);
                let range = blobs
                    .range(start.as_slice()..=end.as_slice())
                    .map_err(|e| format!("failed to scan blob {}: {e}", ptr.blob_id))?;
                let mut seen = 0u32;
                for item in range {
                    let (k, v) = item.map_err(|e| format!("blob chunk read error: {e}"))?;
                    let expected_key = blob_chunk_key(ptr.blob_id, seen);
                    if k.value() != expected_key {
                        return Err(format!(
                            "missing or out-of-order chunk {seen} for blob {}",
                            ptr.blob_id
                        ));
                    }
                    out.extend_from_slice(v.value());
                    seen += 1;
                }
                if seen != ptr.chunk_count {
                    return Err(format!(
                        "blob {} truncated: expected {} chunks, found {seen}",
                        ptr.blob_id, ptr.chunk_count
                    ));
                }
            }
            if out.len() != total_len {
                return Err(format!(
                    "blob {} length mismatch: expected {total_len}, got {}",
                    ptr.blob_id,
                    out.len()
                ));
            }
            Ok(out)
        }
        other => Err(format!("unknown backing store value tag {other:#x}")),
    }
}

/// Chunked `redb` backing store designed to sit behind `moor-wal`.
#[derive(Clone)]
pub struct RedbBackingStore {
    db: Arc<RwLock<redb::Database>>,
    file_path: PathBuf,
}

impl RedbBackingStore {
    /// Open or create `<dir>/world.wal.redb`, returning `(store, fresh)`.
    pub fn open(dir: &Path, redb_cfg: &RedbConfig) -> Result<(Self, bool), DatabaseOpenError> {
        let dir_buf = dir.to_path_buf();
        if dir
            .join(crate::provider::segment_store::SEGMENTS_DIR_NAME)
            .exists()
        {
            return Err(DatabaseOpenError::Format {
                path: dir_buf,
                detail: "database directory contains an alvar database, but backend is configured as wal-redb"
                    .to_string(),
            });
        }
        if dir.join(REDB_FILE_NAME).exists() {
            return Err(DatabaseOpenError::Format {
                path: dir_buf,
                detail: format!(
                    "database directory contains a direct redb file ({REDB_FILE_NAME}), but backend is configured as wal-redb"
                ),
            });
        }
        if dir.join("version").exists() || dir.join("keyspaces").exists() {
            return Err(DatabaseOpenError::Format {
                path: dir_buf,
                detail: "database directory contains a Fjall database, but backend is configured as wal-redb"
                    .to_string(),
            });
        }

        std::fs::create_dir_all(dir).map_err(|e| DatabaseOpenError::Open {
            path: dir_buf.clone(),
            detail: format!("failed to create database directory: {e}"),
        })?;

        let file_path = dir.join(WAL_REDB_FILE_NAME);
        let existed = file_path.exists();

        let db = redb::Database::builder()
            .set_cache_size(redb_cfg.cache_size_bytes)
            .create(&file_path)
            .map_err(|e| DatabaseOpenError::Open {
                path: dir_buf.clone(),
                detail: format!("failed to open wal-redb file {file_path:?}: {e}"),
            })?;

        let fresh = if !existed {
            let log_id: [u8; 16] = rand::random();
            let init_sequences = [-1i64; SEQUENCE_COUNT];
            let mut write_txn = db.begin_write().map_err(|e| DatabaseOpenError::Open {
                path: dir_buf.clone(),
                detail: format!("failed to begin wal-redb init txn: {e}"),
            })?;
            write_txn
                .set_durability(Durability::Immediate)
                .map_err(|e| DatabaseOpenError::Open {
                    path: dir_buf.clone(),
                    detail: format!("failed to configure wal-redb init durability: {e}"),
                })?;
            {
                let mut meta =
                    write_txn
                        .open_table(META_TABLE)
                        .map_err(|e| DatabaseOpenError::Open {
                            path: dir_buf.clone(),
                            detail: format!("failed to open wal_meta: {e}"),
                        })?;
                meta.insert(VERSION_KEY, CURRENT_DB_VERSION.to_string().as_bytes())
                    .map_err(|e| DatabaseOpenError::Open {
                        path: dir_buf.clone(),
                        detail: format!("failed to write format version: {e}"),
                    })?;
                meta.insert(META_KEY_LOG_ID, log_id.as_slice())
                    .map_err(|e| DatabaseOpenError::Open {
                        path: dir_buf.clone(),
                        detail: format!("failed to write log_id: {e}"),
                    })?;
                meta.insert(META_KEY_APPLIED_VERSION, 0u64.to_le_bytes().as_slice())
                    .map_err(|e| DatabaseOpenError::Open {
                        path: dir_buf.clone(),
                        detail: format!("failed to write applied_version: {e}"),
                    })?;
                meta.insert(META_KEY_NEXT_BLOB_ID, 1u64.to_le_bytes().as_slice())
                    .map_err(|e| DatabaseOpenError::Open {
                        path: dir_buf.clone(),
                        detail: format!("failed to write next_blob_id: {e}"),
                    })?;
                let seq_bytes = encode_sequences(&init_sequences);
                meta.insert(META_KEY_SEQUENCES, seq_bytes.as_slice())
                    .map_err(|e| DatabaseOpenError::Open {
                        path: dir_buf.clone(),
                        detail: format!("failed to write initial sequences: {e}"),
                    })?;

                let _ = write_txn
                    .open_table(BLOBS_TABLE)
                    .map_err(|e| DatabaseOpenError::Open {
                        path: dir_buf.clone(),
                        detail: format!("failed to create wal_blobs: {e}"),
                    })?;
                for relation in DatabaseRelation::ALL {
                    let _ = write_txn
                        .open_table(rel_table(relation.as_str()))
                        .map_err(|e| DatabaseOpenError::Open {
                            path: dir_buf.clone(),
                            detail: format!(
                                "failed to create relation table {}: {e}",
                                relation.as_str()
                            ),
                        })?;
                }
            }
            write_txn.commit().map_err(|e| DatabaseOpenError::Open {
                path: dir_buf.clone(),
                detail: format!("failed to commit wal-redb initialization: {e}"),
            })?;
            true
        } else {
            // Verify format version & required metadata.
            let store = Self {
                db: Arc::new(RwLock::new(db)),
                file_path: file_path.clone(),
            };
            let meta = store
                .metadata()
                .map_err(|detail| DatabaseOpenError::Format {
                    path: dir_buf.clone(),
                    detail,
                })?;
            let expected_version = Version::parse(CURRENT_DB_VERSION)
                .expect("CURRENT_DB_VERSION must be valid semver");
            if meta.format_version != expected_version {
                return Err(DatabaseOpenError::Format {
                    path: dir_buf,
                    detail: format!(
                        "unsupported wal-redb format version {} (expected {})",
                        meta.format_version, expected_version
                    ),
                });
            }
            // Fresh if no commits have been applied and no objects exist yet (handles killed
            // first import cleanly).
            let has_objects = store
                .has_any_entries(DatabaseRelation::ObjectFlags)
                .map_err(|detail| DatabaseOpenError::Open {
                    path: dir_buf,
                    detail,
                })?;
            let is_fresh = meta.applied_version == 0 && !has_objects;
            return Ok((store, is_fresh));
        };

        Ok((
            Self {
                db: Arc::new(RwLock::new(db)),
                file_path,
            },
            fresh,
        ))
    }

    fn has_any_entries(&self, relation: DatabaseRelation) -> Result<bool, String> {
        let read_txn = self
            .db
            .read()
            .begin_read()
            .map_err(|e| format!("failed to begin read txn: {e}"))?;
        let table = match read_txn.open_table(rel_table(relation.as_str())) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(false),
            Err(e) => return Err(format!("failed to open {}: {e}", relation.as_str())),
        };
        Ok(table
            .first()
            .map_err(|e| format!("failed to read first entry: {e}"))?
            .is_some())
    }

    fn read_meta_from_txn(read_txn: &redb::ReadTransaction) -> Result<(StoreMeta, u64), String> {
        let meta = read_txn
            .open_table(META_TABLE)
            .map_err(|e| format!("failed to open wal_meta table: {e}"))?;

        let ver_guard = meta
            .get(VERSION_KEY)
            .map_err(|e| format!("failed to read version: {e}"))?
            .ok_or_else(|| "missing format version in wal_meta".to_string())?;
        let ver_str = std::str::from_utf8(ver_guard.value())
            .map_err(|e| format!("invalid utf8 version: {e}"))?;
        let format_version =
            Version::parse(ver_str).map_err(|e| format!("invalid semver '{ver_str}': {e}"))?;

        let log_id_guard = meta
            .get(META_KEY_LOG_ID)
            .map_err(|e| format!("failed to read log_id: {e}"))?
            .ok_or_else(|| "missing log_id in wal_meta".to_string())?;
        let log_id: [u8; 16] = log_id_guard
            .value()
            .try_into()
            .map_err(|_| "invalid log_id length in wal_meta".to_string())?;

        let applied_guard = meta
            .get(META_KEY_APPLIED_VERSION)
            .map_err(|e| format!("failed to read applied_version: {e}"))?
            .ok_or_else(|| "missing applied_version in wal_meta".to_string())?;
        let applied_bytes: [u8; 8] = applied_guard
            .value()
            .try_into()
            .map_err(|_| "invalid applied_version length in wal_meta".to_string())?;
        let applied_version = u64::from_le_bytes(applied_bytes);

        let next_blob_guard = meta
            .get(META_KEY_NEXT_BLOB_ID)
            .map_err(|e| format!("failed to read next_blob_id: {e}"))?
            .ok_or_else(|| "missing next_blob_id in wal_meta".to_string())?;
        let next_blob_bytes: [u8; 8] = next_blob_guard
            .value()
            .try_into()
            .map_err(|_| "invalid next_blob_id length in wal_meta".to_string())?;
        let next_blob_id = u64::from_le_bytes(next_blob_bytes);

        let seq_guard = meta
            .get(META_KEY_SEQUENCES)
            .map_err(|e| format!("failed to read sequences: {e}"))?
            .ok_or_else(|| "missing sequences in wal_meta".to_string())?;
        let sequences = decode_sequences(seq_guard.value())?;

        Ok((
            StoreMeta {
                format_version,
                log_id,
                applied_version,
                sequences,
            },
            next_blob_id,
        ))
    }

    #[cfg(test)]
    pub(crate) fn blob_chunk_count(&self) -> usize {
        use redb::ReadableTableMetadata;
        let read_txn = self.db.read().begin_read().unwrap();
        let table = read_txn.open_table(BLOBS_TABLE).unwrap();
        table.len().unwrap() as usize
    }
}

pub struct RedbBackingSnapshot {
    read_txn: redb::ReadTransaction,
}

impl BackingSnapshot for RedbBackingSnapshot {
    fn get(&self, relation: DatabaseRelation, key: &[u8]) -> Result<Option<ByteView>, String> {
        let table = match self.read_txn.open_table(rel_table(relation.as_str())) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(format!("failed to open {}: {e}", relation.as_str())),
        };
        let Some(guard) = table
            .get(key)
            .map_err(|e| format!("failed to read {}: {e}", relation.as_str()))?
        else {
            return Ok(None);
        };
        let blobs = self.read_txn.open_table(BLOBS_TABLE).ok();
        let bytes = read_value_with_blobs(guard.value(), blobs.as_ref())?;
        Ok(Some(ByteView::from(bytes)))
    }

    fn scan_relation(
        &self,
        relation: DatabaseRelation,
        visit: ScanVisitor<'_>,
    ) -> Result<(), String> {
        let table = match self.read_txn.open_table(rel_table(relation.as_str())) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(e) => return Err(format!("failed to open {}: {e}", relation.as_str())),
        };
        let blobs = self.read_txn.open_table(BLOBS_TABLE).ok();
        let iter = table
            .iter()
            .map_err(|e| format!("failed to iterate {}: {e}", relation.as_str()))?;
        for item in iter {
            let (k, v) = item.map_err(|e| format!("iteration error: {e}"))?;
            let raw = v.value();
            if raw.first() == Some(&TAG_INLINE) {
                visit(k.value(), &raw[1..])?;
            } else {
                let decoded = read_value_with_blobs(raw, blobs.as_ref())?;
                visit(k.value(), &decoded)?;
            }
        }
        Ok(())
    }
}

pub struct RedbBackingApplyTx {
    write_txn: redb::WriteTransaction,
    next_blob_id: u64,
    inline_scratch: Vec<u8>,
}

impl RedbBackingApplyTx {
    fn delete_old_blob_if_present(
        old_raw: &[u8],
        blobs: &mut redb::Table<'_, &'static [u8], &'static [u8]>,
    ) -> Result<(), String> {
        if old_raw.first() != Some(&TAG_BLOB) {
            return Ok(());
        }
        let ptr = BlobPointer::decode(old_raw)?;
        for chunk_idx in 0..ptr.chunk_count {
            let ckey = blob_chunk_key(ptr.blob_id, chunk_idx);
            blobs
                .remove(ckey.as_slice())
                .map_err(|e| format!("failed to delete stale blob chunk: {e}"))?;
        }
        Ok(())
    }
}

impl BackingApplyTx for RedbBackingApplyTx {
    fn put(&mut self, relation: DatabaseRelation, key: &[u8], val: &[u8]) -> Result<(), String> {
        let mut table = self
            .write_txn
            .open_table(rel_table(relation.as_str()))
            .map_err(|e| format!("failed to open {}: {e}", relation.as_str()))?;

        if val.len() <= BLOB_INLINE_THRESHOLD {
            self.inline_scratch.clear();
            self.inline_scratch.reserve(1 + val.len());
            self.inline_scratch.push(TAG_INLINE);
            self.inline_scratch.extend_from_slice(val);
            if let Some(old) = table
                .insert(key, self.inline_scratch.as_slice())
                .map_err(|e| format!("failed to insert inline value: {e}"))?
                && old.value().first() == Some(&TAG_BLOB)
            {
                let mut blobs = self
                    .write_txn
                    .open_table(BLOBS_TABLE)
                    .map_err(|e| format!("failed to open wal_blobs table: {e}"))?;
                Self::delete_old_blob_if_present(old.value(), &mut blobs)?;
            }
        } else {
            let blob_id = self.next_blob_id;
            self.next_blob_id = self
                .next_blob_id
                .checked_add(1)
                .ok_or_else(|| "blob_id counter overflow".to_string())?;
            let mut blobs = self
                .write_txn
                .open_table(BLOBS_TABLE)
                .map_err(|e| format!("failed to open wal_blobs table: {e}"))?;
            let mut chunk_count = 0u32;
            for chunk in val.chunks(BLOB_CHUNK_SIZE) {
                let ckey = blob_chunk_key(blob_id, chunk_count);
                blobs
                    .insert(ckey.as_slice(), chunk)
                    .map_err(|e| format!("failed to insert blob chunk: {e}"))?;
                chunk_count += 1;
            }
            let ptr = BlobPointer {
                blob_id,
                total_len: val.len() as u64,
                chunk_count,
            }
            .encode();
            if let Some(old) = table
                .insert(key, ptr.as_slice())
                .map_err(|e| format!("failed to insert blob pointer: {e}"))?
            {
                Self::delete_old_blob_if_present(old.value(), &mut blobs)?;
            }
        }
        Ok(())
    }

    fn delete(&mut self, relation: DatabaseRelation, key: &[u8]) -> Result<(), String> {
        let mut table = self
            .write_txn
            .open_table(rel_table(relation.as_str()))
            .map_err(|e| format!("failed to open {}: {e}", relation.as_str()))?;
        if let Some(old) = table
            .remove(key)
            .map_err(|e| format!("failed to delete key: {e}"))?
            && old.value().first() == Some(&TAG_BLOB)
        {
            let mut blobs = self
                .write_txn
                .open_table(BLOBS_TABLE)
                .map_err(|e| format!("failed to open wal_blobs table: {e}"))?;
            Self::delete_old_blob_if_present(old.value(), &mut blobs)?;
        }
        Ok(())
    }

    fn commit_durable(
        mut self,
        applied_version: u64,
        sequences: &[i64; SEQUENCE_COUNT],
    ) -> Result<(), String> {
        self.write_txn
            .set_durability(Durability::Immediate)
            .map_err(|e| format!("failed to set redb Immediate durability: {e}"))?;

        {
            let mut meta = self
                .write_txn
                .open_table(META_TABLE)
                .map_err(|e| format!("failed to open wal_meta: {e}"))?;
            meta.insert(
                META_KEY_APPLIED_VERSION,
                applied_version.to_le_bytes().as_slice(),
            )
            .map_err(|e| format!("failed to update applied_version: {e}"))?;
            meta.insert(
                META_KEY_NEXT_BLOB_ID,
                self.next_blob_id.to_le_bytes().as_slice(),
            )
            .map_err(|e| format!("failed to update next_blob_id: {e}"))?;
            let seq_bytes = encode_sequences(sequences);
            meta.insert(META_KEY_SEQUENCES, seq_bytes.as_slice())
                .map_err(|e| format!("failed to update sequences: {e}"))?;
        }

        self.write_txn
            .commit()
            .map_err(|e| format!("failed to commit wal-redb apply transaction: {e}"))
    }
}

impl BackingStore for RedbBackingStore {
    type ApplyTx<'a> = RedbBackingApplyTx;
    type Snapshot = RedbBackingSnapshot;

    fn metadata(&self) -> Result<StoreMeta, String> {
        let read_txn = self
            .db
            .read()
            .begin_read()
            .map_err(|e| format!("failed to begin read txn: {e}"))?;
        let (meta, _) = Self::read_meta_from_txn(&read_txn)?;
        Ok(meta)
    }

    fn scan_relation(
        &self,
        relation: DatabaseRelation,
        visit: ScanVisitor<'_>,
    ) -> Result<(), String> {
        let snap = self.snapshot()?;
        snap.scan_relation(relation, visit)
    }

    fn get(&self, relation: DatabaseRelation, key: &[u8]) -> Result<Option<ByteView>, String> {
        let snap = self.snapshot()?;
        snap.get(relation, key)
    }

    fn snapshot(&self) -> Result<Self::Snapshot, String> {
        let read_txn = self
            .db
            .read()
            .begin_read()
            .map_err(|e| format!("failed to begin read snapshot: {e}"))?;
        Ok(RedbBackingSnapshot { read_txn })
    }

    fn begin_apply(&self) -> Result<Self::ApplyTx<'_>, String> {
        let db = self.db.read();
        let read_txn = db
            .begin_read()
            .map_err(|e| format!("failed to read next_blob_id: {e}"))?;
        let (_, next_blob_id) = Self::read_meta_from_txn(&read_txn)?;
        drop(read_txn);
        let write_txn = db
            .begin_write()
            .map_err(|e| format!("failed to begin apply write txn: {e}"))?;
        Ok(RedbBackingApplyTx {
            write_txn,
            next_blob_id,
            inline_scratch: Vec::new(),
        })
    }

    fn compact(&self) -> Result<(u64, u64), String> {
        let bytes_before = self.disk_bytes();
        let started = Instant::now();
        warn!(
            path = ?self.file_path,
            bytes_before,
            "Starting wal-redb backing store compaction (WAL commits continue unblocked)"
        );
        let mut db = self.db.write();
        db.compact(CompactionMode::Balanced)
            .map_err(|e| format!("wal-redb compaction failed: {e}"))?;
        drop(db);
        let bytes_after = self.disk_bytes();
        info!(
            path = ?self.file_path,
            bytes_before,
            bytes_after,
            reclaimed = bytes_before.saturating_sub(bytes_after),
            elapsed = ?started.elapsed(),
            "Completed wal-redb compaction"
        );
        Ok((bytes_before, bytes_after))
    }

    fn disk_bytes(&self) -> u64 {
        std::fs::metadata(&self.file_path)
            .map(|m| m.len())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_blobs_round_trip_and_gc_stale_chunks_on_shrink_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (store, fresh) = RedbBackingStore::open(dir.path(), &RedbConfig::default()).unwrap();
        assert!(fresh);
        assert_eq!(store.blob_chunk_count(), 0);

        let seqs = [-1i64; SEQUENCE_COUNT];

        // 1. Insert a 500 KiB value (9 chunks of 60 KiB) and a small inline value.
        let big_v1 = vec![0xABu8; 500 * 1024];
        let small_v1 = b"inline-small".to_vec();
        {
            let mut tx = store.begin_apply().unwrap();
            tx.put(DatabaseRelation::ObjectPropvalues, b"k_big", &big_v1)
                .unwrap();
            tx.put(DatabaseRelation::ObjectPropvalues, b"k_small", &small_v1)
                .unwrap();
            tx.commit_durable(1, &seqs).unwrap();
        }
        assert_eq!(store.blob_chunk_count(), 9);
        assert_eq!(
            store
                .get(DatabaseRelation::ObjectPropvalues, b"k_big")
                .unwrap()
                .unwrap()
                .as_ref(),
            big_v1.as_slice()
        );
        assert_eq!(
            store
                .get(DatabaseRelation::ObjectPropvalues, b"k_small")
                .unwrap()
                .unwrap()
                .as_ref(),
            small_v1.as_slice()
        );

        // 2. Shrink k_big to 150 KiB (3 chunks) -> all 9 old chunks must be deleted.
        let big_v2 = vec![0xCDu8; 150 * 1024];
        {
            let mut tx = store.begin_apply().unwrap();
            tx.put(DatabaseRelation::ObjectPropvalues, b"k_big", &big_v2)
                .unwrap();
            tx.commit_durable(2, &seqs).unwrap();
        }
        assert_eq!(store.blob_chunk_count(), 3);
        assert_eq!(
            store
                .get(DatabaseRelation::ObjectPropvalues, b"k_big")
                .unwrap()
                .unwrap()
                .as_ref(),
            big_v2.as_slice()
        );

        // 3. Shrink k_big below inline threshold (100 bytes) -> 0 chunks remain.
        let shrunk_inline = vec![0xEFu8; 100];
        {
            let mut tx = store.begin_apply().unwrap();
            tx.put(DatabaseRelation::ObjectPropvalues, b"k_big", &shrunk_inline)
                .unwrap();
            tx.commit_durable(3, &seqs).unwrap();
        }
        assert_eq!(store.blob_chunk_count(), 0);
        assert_eq!(
            store
                .get(DatabaseRelation::ObjectPropvalues, b"k_big")
                .unwrap()
                .unwrap()
                .as_ref(),
            shrunk_inline.as_slice()
        );

        // 4. Grow again and delete -> 0 chunks remain, reopen sees exact metadata.
        let big_v3 = vec![0x11u8; 250 * 1024];
        {
            let mut tx = store.begin_apply().unwrap();
            tx.put(DatabaseRelation::ObjectPropvalues, b"k_big", &big_v3)
                .unwrap();
            tx.commit_durable(4, &seqs).unwrap();
        }
        assert_eq!(store.blob_chunk_count(), 5);
        {
            let mut tx = store.begin_apply().unwrap();
            tx.delete(DatabaseRelation::ObjectPropvalues, b"k_big")
                .unwrap();
            tx.commit_durable(5, &seqs).unwrap();
        }
        assert_eq!(store.blob_chunk_count(), 0);
        assert!(
            store
                .get(DatabaseRelation::ObjectPropvalues, b"k_big")
                .unwrap()
                .is_none()
        );

        drop(store);
        let (reopened, fresh2) =
            RedbBackingStore::open(dir.path(), &RedbConfig::default()).unwrap();
        assert!(!fresh2);
        assert_eq!(reopened.metadata().unwrap().applied_version, 5);
        assert_eq!(
            reopened
                .get(DatabaseRelation::ObjectPropvalues, b"k_small")
                .unwrap()
                .unwrap()
                .as_ref(),
            small_v1.as_slice()
        );
    }
}

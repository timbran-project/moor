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

//! Backend-neutral key-value store seam supporting Fjall and redb.

use crate::{
    DatabaseBackend, DatabaseConfig, DatabaseOpenError, DatabaseRelation, RedbConfig,
    RelationCompactionResult, StorageMaintenanceStats, TableConfig,
    provider::{
        backing_store::{BackingStore, RedbBackingStore, WAL_REDB_FILE_NAME},
        fjall_format::{self, CURRENT_DB_VERSION, VERSION_KEY},
        fjall_maintenance,
        segment_store::{SEGMENTS_DIR_NAME, SegmentStore},
    },
};
use byteview::ByteView;
use fjall::KeyspaceCreateOptions;
use parking_lot::RwLock;
use redb::{
    CompactionMode, Durability, ReadableDatabase, ReadableTable, TableDefinition, TableError,
};
use semver::Version;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::{info, warn};

/// File name for a redb database inside a mooR database directory.
pub const REDB_FILE_NAME: &str = "world.redb";

/// Table definition type used for all redb key-value tables.
pub(crate) type RedbTableDef = TableDefinition<'static, &'static [u8], &'static [u8]>;

#[inline]
pub(crate) const fn redb_table(name: &'static str) -> RedbTableDef {
    TableDefinition::new(name)
}

/// Handle to an opened redb database and its tuning configuration.
///
/// The `RwLock` protects exclusive `&mut Database` access for `compact()` while allowing
/// concurrent `begin_read()` / `begin_write()` handle acquisition under shared read locks.
#[derive(Clone)]
pub(crate) struct RedbDatabase {
    db: Arc<RwLock<redb::Database>>,
    file_path: PathBuf,
    config: RedbConfig,
}

impl RedbDatabase {
    pub(crate) fn begin_read(&self) -> Result<redb::ReadTransaction, redb::TransactionError> {
        self.db.read().begin_read()
    }

    pub(crate) fn begin_write(&self) -> Result<redb::WriteTransaction, redb::TransactionError> {
        self.db.read().begin_write()
    }

    pub(crate) fn config(&self) -> &RedbConfig {
        &self.config
    }

    pub(crate) fn max_group_commits(&self) -> usize {
        self.config.max_group_commits.max(1)
    }

    pub(crate) fn sync_interval(&self) -> Duration {
        Duration::from_millis(self.config.sync_interval_ms.max(1))
    }

    pub(crate) fn disk_space(&self) -> u64 {
        std::fs::metadata(&self.file_path)
            .map(|meta| meta.len())
            .unwrap_or_default()
    }

    /// Compact the redb database file in place, returning `(bytes_before, bytes_after)`.
    ///
    /// Note: `redb::Database::compact` requires exclusive `&mut Database` access and forbids
    /// concurrent write or read transactions for its entire duration. Because redb reuses freed
    /// pages automatically on subsequent writes, compaction is only needed to shrink the file's
    /// on-disk high-water mark and will stall persistence while it runs.
    pub(crate) fn compact(&self) -> Result<(u64, u64), String> {
        let bytes_before = self.disk_space();
        let started = Instant::now();
        warn!(
            path = ?self.file_path,
            bytes_before,
            "Starting exclusive redb compaction; database persistence will pause until complete"
        );
        let mut db = self.db.write();
        db.compact(CompactionMode::Balanced)
            .map_err(|error| format!("redb compaction failed: {error}"))?;
        drop(db);
        let bytes_after = self.disk_space();
        info!(
            path = ?self.file_path,
            bytes_before,
            bytes_after,
            reclaimed = bytes_before.saturating_sub(bytes_after),
            elapsed = ?started.elapsed(),
            "Completed redb compaction"
        );
        Ok((bytes_before, bytes_after))
    }

    /// Force an empty durable commit so any preceding `Durability::None` writes are persisted.
    pub(crate) fn flush_durable(&self) -> Result<(), String> {
        let mut write_txn = self
            .begin_write()
            .map_err(|error| format!("failed to begin redb sync transaction: {error}"))?;
        write_txn
            .set_durability(Durability::Immediate)
            .map_err(|error| format!("failed to set redb immediate durability: {error}"))?;
        write_txn
            .commit()
            .map_err(|error| format!("failed to commit redb sync transaction: {error}"))
    }
}

/// Underlying key-value database handle.
#[derive(Clone)]
pub(crate) enum KvDatabase {
    Fjall(fjall::Database),
    Redb(RedbDatabase),
    WalRedb(RedbBackingStore),
    WalSegment(SegmentStore),
}

impl KvDatabase {
    /// Open or initialize a database at `path` according to `config.backend`.
    ///
    /// Returns `(database, fresh)`, where `fresh` indicates no existing relation tables were found.
    pub(crate) fn open(
        path: &Path,
        config: &DatabaseConfig,
    ) -> Result<(Self, bool), DatabaseOpenError> {
        config
            .validate()
            .map_err(|detail| DatabaseOpenError::Open {
                path: path.to_path_buf(),
                detail,
            })?;
        match config.backend {
            DatabaseBackend::Fjall => Self::open_fjall(path),
            DatabaseBackend::Redb => Self::open_redb(path, &config.redb),
            DatabaseBackend::WalRedb => {
                let (store, fresh) = RedbBackingStore::open(path, &config.redb)?;
                Ok((Self::WalRedb(store), fresh))
            }
            DatabaseBackend::Alvar => {
                let (store, fresh) = SegmentStore::open(path)?;
                Ok((Self::WalSegment(store), fresh))
            }
        }
    }

    fn open_fjall(path: &Path) -> Result<(Self, bool), DatabaseOpenError> {
        let path_buf = path.to_path_buf();
        if path.join(SEGMENTS_DIR_NAME).exists() {
            return Err(DatabaseOpenError::Format {
                path: path_buf,
                detail: "Directory contains an alvar database; open it with backend=alvar"
                    .to_string(),
            });
        }
        if path.join(WAL_REDB_FILE_NAME).exists() {
            return Err(DatabaseOpenError::Format {
                path: path_buf,
                detail: format!(
                    "Directory contains a wal-redb database ({WAL_REDB_FILE_NAME}); open it with backend=wal-redb"
                ),
            });
        }
        if path.join(REDB_FILE_NAME).exists() {
            return Err(DatabaseOpenError::Format {
                path: path_buf,
                detail: format!(
                    "Directory contains a redb database ({REDB_FILE_NAME}); open it with backend=redb or export/import into a fresh Fjall database"
                ),
            });
        }

        fjall_format::fjall_check_format(path).map_err(|e| DatabaseOpenError::Format {
            path: path_buf.clone(),
            detail: e,
        })?;

        let database =
            fjall::Database::builder(path)
                .open()
                .map_err(|e| DatabaseOpenError::Open {
                    path: path_buf,
                    detail: e.to_string(),
                })?;

        let fresh = !database.keyspace_exists("object_location");
        Ok((Self::Fjall(database), fresh))
    }

    fn open_redb(path: &Path, redb_config: &RedbConfig) -> Result<(Self, bool), DatabaseOpenError> {
        let path_buf = path.to_path_buf();
        if path.exists() && !path.is_dir() {
            return Err(DatabaseOpenError::Open {
                path: path_buf,
                detail: "Database path exists and is not a directory".to_string(),
            });
        }
        if path.join(SEGMENTS_DIR_NAME).exists() {
            return Err(DatabaseOpenError::Format {
                path: path_buf,
                detail: "Directory contains an alvar database; open it with backend=alvar"
                    .to_string(),
            });
        }
        if path.join(WAL_REDB_FILE_NAME).exists() {
            return Err(DatabaseOpenError::Format {
                path: path_buf,
                detail: format!(
                    "Directory contains a wal-redb database ({WAL_REDB_FILE_NAME}); open it with backend=wal-redb"
                ),
            });
        }
        if path.join("version").exists() && !path.join(REDB_FILE_NAME).exists() {
            return Err(DatabaseOpenError::Format {
                path: path_buf,
                detail: "Directory contains a Fjall database; open it with backend=fjall or export/import into a fresh redb database"
                    .to_string(),
            });
        }
        std::fs::create_dir_all(path).map_err(|e| DatabaseOpenError::Open {
            path: path_buf.clone(),
            detail: format!("failed to create database directory: {e}"),
        })?;

        let file_path = path.join(REDB_FILE_NAME);
        let db = redb::Database::builder()
            .set_cache_size(redb_config.cache_size_bytes)
            .create(&file_path)
            .map_err(|e| DatabaseOpenError::Open {
                path: path_buf.clone(),
                detail: e.to_string(),
            })?;

        let fresh = check_and_init_redb_format(&db, &path_buf)?;

        Ok((
            Self::Redb(RedbDatabase {
                db: Arc::new(RwLock::new(db)),
                file_path,
                config: redb_config.clone(),
            }),
            fresh,
        ))
    }

    pub(crate) fn open_partition(
        &self,
        name: &'static str,
        table_config: Option<&TableConfig>,
        db_path: &Path,
    ) -> Result<KvPartition, DatabaseOpenError> {
        match self {
            Self::Fjall(db) => {
                let keyspace = db
                    .keyspace(name, || {
                        table_config.cloned().unwrap_or_default().keyspace_options()
                    })
                    .map_err(|e| DatabaseOpenError::Keyspace {
                        path: db_path.to_path_buf(),
                        keyspace: name,
                        detail: e.to_string(),
                    })?;
                Ok(KvPartition::Fjall(keyspace))
            }
            Self::Redb(redb) => {
                // Ensure the table exists in redb so read transactions never see TableDoesNotExist.
                let read_txn = redb.begin_read().map_err(|e| DatabaseOpenError::Keyspace {
                    path: db_path.to_path_buf(),
                    keyspace: name,
                    detail: e.to_string(),
                })?;
                let needs_create = match read_txn.open_table(redb_table(name)) {
                    Ok(_) => false,
                    Err(TableError::TableDoesNotExist(_)) => true,
                    Err(e) => {
                        return Err(DatabaseOpenError::Keyspace {
                            path: db_path.to_path_buf(),
                            keyspace: name,
                            detail: e.to_string(),
                        });
                    }
                };
                drop(read_txn);
                if needs_create {
                    let write_txn =
                        redb.begin_write()
                            .map_err(|e| DatabaseOpenError::Keyspace {
                                path: db_path.to_path_buf(),
                                keyspace: name,
                                detail: e.to_string(),
                            })?;
                    {
                        let _table = write_txn.open_table(redb_table(name)).map_err(|e| {
                            DatabaseOpenError::Keyspace {
                                path: db_path.to_path_buf(),
                                keyspace: name,
                                detail: e.to_string(),
                            }
                        })?;
                    }
                    write_txn
                        .commit()
                        .map_err(|e| DatabaseOpenError::Keyspace {
                            path: db_path.to_path_buf(),
                            keyspace: name,
                            detail: e.to_string(),
                        })?;
                }
                Ok(KvPartition::Redb {
                    db: redb.db.clone(),
                    name,
                })
            }
            Self::WalRedb(store) => {
                let relation =
                    DatabaseRelation::named(name).ok_or_else(|| DatabaseOpenError::Keyspace {
                        path: db_path.to_path_buf(),
                        keyspace: name,
                        detail: format!("unknown relation '{name}' for wal-redb"),
                    })?;
                Ok(KvPartition::WalBacking {
                    store: store.clone(),
                    relation,
                })
            }
            Self::WalSegment(store) => {
                let relation =
                    DatabaseRelation::named(name).ok_or_else(|| DatabaseOpenError::Keyspace {
                        path: db_path.to_path_buf(),
                        keyspace: name,
                        detail: format!("unknown relation '{name}' for alvar"),
                    })?;
                Ok(KvPartition::WalSegment {
                    store: store.clone(),
                    relation,
                })
            }
        }
    }

    pub(crate) fn open_sequences_partition(
        &self,
        db_path: &Path,
    ) -> Result<KvPartition, DatabaseOpenError> {
        match self {
            Self::Fjall(db) => {
                let keyspace = db
                    .keyspace("sequences", KeyspaceCreateOptions::default)
                    .map_err(|e| DatabaseOpenError::Keyspace {
                        path: db_path.to_path_buf(),
                        keyspace: "sequences",
                        detail: e.to_string(),
                    })?;
                Ok(KvPartition::Fjall(keyspace))
            }
            Self::Redb(_) => self.open_partition("sequences", None, db_path),
            Self::WalRedb(store) => Ok(KvPartition::WalBacking {
                store: store.clone(),
                relation: DatabaseRelation::ObjectLocation,
            }),
            Self::WalSegment(store) => Ok(KvPartition::WalSegment {
                store: store.clone(),
                relation: DatabaseRelation::ObjectLocation,
            }),
        }
    }

    pub(crate) fn disk_space(&self) -> u64 {
        match self {
            Self::Fjall(db) => db.disk_space().unwrap_or_default(),
            Self::Redb(redb) => redb.disk_space(),
            Self::WalRedb(store) => store.disk_bytes(),
            Self::WalSegment(store) => store.disk_bytes(),
        }
    }

    pub(crate) fn storage_maintenance_stats(&self) -> StorageMaintenanceStats {
        match self {
            Self::Fjall(db) => StorageMaintenanceStats {
                write_buffer_bytes: db.write_buffer_size(),
                outstanding_flushes: db.outstanding_flushes(),
                active_compactions: db.active_compactions(),
                compactions_completed: db.compactions_completed(),
                compaction_time: db.time_compacting(),
                journal_count: db.journal_count(),
                journal_bytes: db.journal_disk_space().unwrap_or_default(),
                disk_bytes: db.disk_space().unwrap_or_default(),
                ..StorageMaintenanceStats::default()
            },
            Self::Redb(redb) => StorageMaintenanceStats {
                disk_bytes: redb.disk_space(),
                ..StorageMaintenanceStats::default()
            },
            Self::WalRedb(store) => StorageMaintenanceStats {
                disk_bytes: store.disk_bytes(),
                ..StorageMaintenanceStats::default()
            },
            Self::WalSegment(store) => StorageMaintenanceStats {
                disk_bytes: store.disk_bytes(),
                ..StorageMaintenanceStats::default()
            },
        }
    }

    pub(crate) fn compact_partition(
        &self,
        relation: DatabaseRelation,
        partition: &KvPartition,
    ) -> RelationCompactionResult {
        match (self, partition) {
            (Self::Fjall(_), KvPartition::Fjall(keyspace)) => {
                fjall_maintenance::major_compact(relation, keyspace)
            }
            (Self::Redb(redb), KvPartition::Redb { .. }) => {
                let bytes = redb.disk_space();
                RelationCompactionResult::completed(relation, bytes, bytes)
            }
            _ => unreachable!("mismatched database and partition backend"),
        }
    }
}

fn check_and_init_redb_format(
    db: &redb::Database,
    db_path: &Path,
) -> Result<bool, DatabaseOpenError> {
    let read_txn = db.begin_read().map_err(|e| DatabaseOpenError::Format {
        path: db_path.to_path_buf(),
        detail: format!("Failed to open redb read transaction to check version: {e}"),
    })?;

    let has_object_location = match read_txn.open_table(redb_table("object_location")) {
        Ok(_) => true,
        Err(TableError::TableDoesNotExist(_)) => false,
        Err(e) => {
            return Err(DatabaseOpenError::Format {
                path: db_path.to_path_buf(),
                detail: format!("Failed to inspect redb tables: {e}"),
            });
        }
    };

    let current_version_str = match read_txn.open_table(redb_table("sequences")) {
        Ok(table) => table
            .get(VERSION_KEY)
            .map_err(|e| DatabaseOpenError::Format {
                path: db_path.to_path_buf(),
                detail: format!("Failed to read database format marker: {e}"),
            })?
            .map(|guard| {
                String::from_utf8(guard.value().to_vec()).map_err(|e| DatabaseOpenError::Format {
                    path: db_path.to_path_buf(),
                    detail: format!("Database format marker is not UTF-8: {e}"),
                })
            })
            .transpose()?,
        Err(TableError::TableDoesNotExist(_)) => None,
        Err(e) => {
            return Err(DatabaseOpenError::Format {
                path: db_path.to_path_buf(),
                detail: format!("Failed to open sequences table: {e}"),
            });
        }
    };
    drop(read_txn);

    let Some(current_version_str) = current_version_str else {
        if has_object_location {
            return Err(DatabaseOpenError::Format {
                path: db_path.to_path_buf(),
                detail: "Existing database has no format version; export it with a compatible mooR version and import it into a fresh database"
                    .to_string(),
            });
        }
        info!(
            "redb database at {db_path:?} has no version marker; marking as {CURRENT_DB_VERSION}"
        );
        let write_txn = db.begin_write().map_err(|e| DatabaseOpenError::Format {
            path: db_path.to_path_buf(),
            detail: format!("Failed to begin redb format-init transaction: {e}"),
        })?;
        {
            let mut sequences = write_txn.open_table(redb_table("sequences")).map_err(|e| {
                DatabaseOpenError::Format {
                    path: db_path.to_path_buf(),
                    detail: format!("Failed to create sequences table: {e}"),
                }
            })?;
            sequences
                .insert(VERSION_KEY, CURRENT_DB_VERSION.as_bytes())
                .map_err(|e| DatabaseOpenError::Format {
                    path: db_path.to_path_buf(),
                    detail: format!("Failed to write version marker: {e}"),
                })?;
            for relation in DatabaseRelation::ALL {
                let _table = write_txn
                    .open_table(redb_table(relation.as_str()))
                    .map_err(|e| DatabaseOpenError::Keyspace {
                        path: db_path.to_path_buf(),
                        keyspace: relation.as_str(),
                        detail: e.to_string(),
                    })?;
            }
        }
        write_txn.commit().map_err(|e| DatabaseOpenError::Format {
            path: db_path.to_path_buf(),
            detail: format!("Failed to commit redb version marker: {e}"),
        })?;
        return Ok(true);
    };

    let current_version =
        Version::parse(&current_version_str).map_err(|e| DatabaseOpenError::Format {
            path: db_path.to_path_buf(),
            detail: format!(
                "Database format marker {current_version_str:?} is not a semantic version: {e}"
            ),
        })?;
    let expected_version =
        Version::parse(CURRENT_DB_VERSION).expect("CURRENT_DB_VERSION must be a semantic version");
    if current_version != expected_version {
        return Err(DatabaseOpenError::Format {
            path: db_path.to_path_buf(),
            detail: format!(
                "Database format {current_version} cannot be opened as {expected_version}; export it with a compatible mooR version and import it into a fresh database"
            ),
        });
    }

    Ok(!has_object_location)
}

/// Handle to one key-value relation partition/table.
#[derive(Clone)]
pub(crate) enum KvPartition {
    Fjall(fjall::Keyspace),
    Redb {
        db: Arc<RwLock<redb::Database>>,
        name: &'static str,
    },
    WalBacking {
        store: RedbBackingStore,
        relation: DatabaseRelation,
    },
    WalSegment {
        store: SegmentStore,
        relation: DatabaseRelation,
    },
}

impl KvPartition {
    pub(crate) fn get(&self, key: &[u8]) -> Result<Option<ByteView>, String> {
        match self {
            Self::Fjall(keyspace) => keyspace
                .get(key)
                .map(|opt| opt.map(ByteView::from))
                .map_err(|e| e.to_string()),
            Self::Redb { db, name } => {
                let read_txn = db.read().begin_read().map_err(|e| e.to_string())?;
                let table = read_txn
                    .open_table(redb_table(name))
                    .map_err(|e| e.to_string())?;
                Ok(table
                    .get(key)
                    .map_err(|e| e.to_string())?
                    .map(|guard| ByteView::from(guard.value())))
            }
            Self::WalBacking { store, relation } => store.get(*relation, key),
            Self::WalSegment { store, relation } => store.get(*relation, key),
        }
    }

    pub(crate) fn insert(&self, key: &[u8], value: &[u8]) -> Result<(), String> {
        match self {
            Self::Fjall(keyspace) => keyspace.insert(key, value).map_err(|e| e.to_string()),
            Self::Redb { db, name } => {
                let write_txn = db.read().begin_write().map_err(|e| e.to_string())?;
                {
                    let mut table = write_txn
                        .open_table(redb_table(name))
                        .map_err(|e| e.to_string())?;
                    table.insert(key, value).map_err(|e| e.to_string())?;
                }
                write_txn.commit().map_err(|e| e.to_string())
            }
            Self::WalBacking { .. } | Self::WalSegment { .. } => {
                Err("direct partition insert is unsupported on WAL-backed stores".to_string())
            }
        }
    }

    pub(crate) fn remove(&self, key: &[u8]) -> Result<(), String> {
        match self {
            Self::Fjall(keyspace) => keyspace.remove(key).map_err(|e| e.to_string()),
            Self::Redb { db, name } => {
                let write_txn = db.read().begin_write().map_err(|e| e.to_string())?;
                {
                    let mut table = write_txn
                        .open_table(redb_table(name))
                        .map_err(|e| e.to_string())?;
                    table.remove(key).map_err(|e| e.to_string())?;
                }
                write_txn.commit().map_err(|e| e.to_string())
            }
            Self::WalBacking { .. } | Self::WalSegment { .. } => {
                Err("direct partition remove is unsupported on WAL-backed stores".to_string())
            }
        }
    }

    pub(crate) fn iter(&self) -> Result<KvIter, String> {
        match self {
            Self::Fjall(keyspace) => Ok(KvIter::Fjall(keyspace.iter())),
            Self::Redb { db, name } => {
                let read_txn = db.read().begin_read().map_err(|e| e.to_string())?;
                let table = read_txn
                    .open_table(redb_table(name))
                    .map_err(|e| e.to_string())?;
                let range = table.range_owned(..).map_err(|e| e.to_string())?;
                Ok(KvIter::Redb(Box::new(range)))
            }
            Self::WalBacking { .. } | Self::WalSegment { .. } => Err(
                "direct partition iter is unsupported on WAL-backed stores (uses BackingStore::scan_all)"
                    .to_string(),
            ),
        }
    }

    pub(crate) fn range(&self, start: &[u8], end: &[u8]) -> Result<KvIter, String> {
        match self {
            Self::Fjall(keyspace) => Ok(KvIter::Fjall(keyspace.range(start..=end))),
            Self::Redb { db, name } => {
                let read_txn = db.read().begin_read().map_err(|e| e.to_string())?;
                let table = read_txn
                    .open_table(redb_table(name))
                    .map_err(|e| e.to_string())?;
                let range = table.range_owned(start..=end).map_err(|e| e.to_string())?;
                Ok(KvIter::Redb(Box::new(range)))
            }
            Self::WalBacking { .. } | Self::WalSegment { .. } => {
                Err("direct partition range is unsupported on WAL-backed stores".to_string())
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn as_fjall(&self) -> Option<&fjall::Keyspace> {
        match self {
            Self::Fjall(keyspace) => Some(keyspace),
            Self::Redb { .. } | Self::WalBacking { .. } | Self::WalSegment { .. } => None,
        }
    }
}

/// Owned, sorted key-value iterator across either Fjall or redb.
pub(crate) enum KvIter {
    Fjall(fjall::Iter),
    Redb(Box<redb::OwnedRange<&'static [u8], &'static [u8]>>),
}

impl Iterator for KvIter {
    type Item = Result<(ByteView, ByteView), String>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Fjall(iter) => iter.next().map(|entry| {
                entry
                    .into_inner()
                    .map(|(k, v)| (ByteView::from(k), ByteView::from(v)))
                    .map_err(|e| e.to_string())
            }),
            Self::Redb(range) => range.next().map(|entry| {
                entry
                    .map(|(k, v)| (ByteView::from(k.value()), ByteView::from(v.value())))
                    .map_err(|e| e.to_string())
            }),
        }
    }
}

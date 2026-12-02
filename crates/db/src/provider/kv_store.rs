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

//! Backend-neutral key-value store dispatch seam across `fjall`, `redb`, `wal-redb`, and `alvar`.
//!
//! ## Hot-path vs. cold-path usage
//!
//! Although [`KvDatabase`] and [`KvPartition`] use enum dispatch, normal runtime database reads
//! and writes do **not** dispatch through [`KvPartition::get`], [`KvPartition::insert`], or
//! [`KvPartition::remove`]:
//!
//! - **Startup:** `MoorDB::try_open` seeds every relation into memory and marks all relations
//!   `fully_loaded`. From that point on, transaction reads and conflict checks read solely from
//!   in-memory `WorldStateSnapshot` indexes.
//! - **Direct backends (`fjall`, `redb`):**
//!   - Startup seeding iterates partitions via [`KvPartition::iter`] / [`KvIter`].
//!   - Runtime writes go through `BatchWriter`, which dispatches on [`KvDatabase`] once per
//!     commit batch and applies directly to a Fjall `Persistable` batch or a grouped `redb`
//!     `WriteTransaction`.
//!   - Snapshot exports read the published in-memory snapshot via `InMemorySnapshotLoader`.
//! - **WAL-fronted backends (`wal-redb`, `alvar`):**
//!   - Startup seeding calls `BackingStore::scan_all` directly (monomorphized on `S: BackingStore`)
//!     and replays the WAL; it does not iterate through [`KvPartition`].
//!   - Runtime writes flow through `WalCoordinator`, whose applier thread is monomorphized on
//!     `S: BackingStore`.
//!   - Snapshot exports read the published in-memory snapshot via `InMemorySnapshotLoader`.
//!   - `KvPartition::{WalRedb, Alvar}` exist so `Relations` and `MoorDB` can share uniform
//!     initialization and maintenance stats across backends; direct write/iter methods on those
//!     variants return an error because WAL-backed stores are never mutated or scanned through
//!     `KvPartition`.

use std::{path::Path, sync::Arc};

use byteview::ByteView;
use fjall::KeyspaceCreateOptions;
use parking_lot::RwLock;
use redb::{ReadableDatabase, ReadableTable, TableError};

use crate::{
    DatabaseBackend, DatabaseConfig, DatabaseOpenError, DatabaseRelation, RelationCompactionResult,
    StorageMaintenanceStats, TableConfig,
    provider::{
        backends::{
            alvar::AlvarBackingStore,
            check_directory_backend_mismatch, fjall as fjall_backend,
            redb::{RedbBackingStore, RedbDatabase, redb_table},
        },
        wal::backing_store::BackingStore,
    },
};

/// Underlying storage database handle across all supported backends.
///
/// Used at open time, for disk/maintenance stats, and by `BatchWriter` on direct backends
/// (`Fjall`, `Redb`). On WAL-fronted backends (`WalRedb`, `Alvar`), the wrapped `BackingStore`
/// is handed to a monomorphized `WalCoordinator` on open.
#[derive(Clone)]
pub(crate) enum KvDatabase {
    Fjall(fjall::Database),
    Redb(RedbDatabase),
    WalRedb(RedbBackingStore),
    Alvar(AlvarBackingStore),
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
        check_directory_backend_mismatch(path, config.backend)?;

        match config.backend {
            DatabaseBackend::Fjall => {
                let (db, fresh) = fjall_backend::open(path)?;
                Ok((Self::Fjall(db), fresh))
            }
            DatabaseBackend::Redb => {
                let (db, fresh) = RedbDatabase::open(path, &config.redb)?;
                Ok((Self::Redb(db), fresh))
            }
            DatabaseBackend::WalRedb => {
                let (store, fresh) = RedbBackingStore::open(path, &config.redb)?;
                Ok((Self::WalRedb(store), fresh))
            }
            DatabaseBackend::Alvar => {
                let (store, fresh) = AlvarBackingStore::open(path)?;
                Ok((Self::Alvar(store), fresh))
            }
        }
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
                Ok(KvPartition::WalRedb {
                    store: store.clone(),
                    relation,
                })
            }
            Self::Alvar(store) => {
                let relation =
                    DatabaseRelation::named(name).ok_or_else(|| DatabaseOpenError::Keyspace {
                        path: db_path.to_path_buf(),
                        keyspace: name,
                        detail: format!("unknown relation '{name}' for alvar"),
                    })?;
                Ok(KvPartition::Alvar {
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
            Self::WalRedb(store) => Ok(KvPartition::WalRedb {
                store: store.clone(),
                relation: DatabaseRelation::ObjectLocation,
            }),
            Self::Alvar(store) => Ok(KvPartition::Alvar {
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
            Self::Alvar(store) => store.disk_bytes(),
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
            Self::Alvar(store) => StorageMaintenanceStats {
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
                fjall_backend::maintenance::major_compact(relation, keyspace)
            }
            (Self::Redb(redb), KvPartition::Redb { .. }) => {
                let bytes = redb.disk_space();
                RelationCompactionResult::completed(relation, bytes, bytes)
            }
            _ => unreachable!("mismatched database and partition backend"),
        }
    }
}

/// Handle to one key-value relation partition/table.
///
/// On direct backends (`Fjall`, `Redb`), partitions are used during startup seeding, snapshot
/// export, and `BatchWriter` batch application. They are not hit on normal runtime reads once
/// relations are marked `fully_loaded`.
///
/// On WAL-fronted backends (`WalRedb`, `Alvar`), startup seeding, WAL apply, and snapshot export
/// bypass `KvPartition` completely (going through `BackingStore`, `WalCoordinator`, and
/// `InMemorySnapshotLoader`). The `WalRedb` and `Alvar` variants are retained only to satisfy
/// `Relations` construction and ad-hoc point lookups; direct write/scan methods return errors.
#[derive(Clone)]
pub(crate) enum KvPartition {
    Fjall(fjall::Keyspace),
    Redb {
        db: Arc<RwLock<redb::Database>>,
        name: &'static str,
    },
    WalRedb {
        store: RedbBackingStore,
        relation: DatabaseRelation,
    },
    Alvar {
        store: AlvarBackingStore,
        relation: DatabaseRelation,
    },
}

impl KvPartition {
    /// Point lookup for cold/unseeded reads and unit tests.
    ///
    /// Not called on the runtime transaction hot path once startup seeding completes. On `Redb`,
    /// each call opens a short-lived read transaction.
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
            Self::WalRedb { store, relation } => store.get(*relation, key),
            Self::Alvar { store, relation } => store.get(*relation, key),
        }
    }

    /// Direct single-key write for tests and `Provider::put` (direct backends only).
    ///
    /// Runtime commits do not call this: direct backends write batched commits via `BatchWriter`,
    /// and WAL-backed stores reject direct partition inserts.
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
            Self::WalRedb { .. } | Self::Alvar { .. } => {
                Err("direct partition insert is unsupported on WAL-backed stores".to_string())
            }
        }
    }

    /// Direct single-key delete for tests and `Provider::del` (direct backends only).
    ///
    /// Runtime commits do not call this: direct backends write batched commits via `BatchWriter`,
    /// and WAL-backed stores reject direct partition deletes.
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
            Self::WalRedb { .. } | Self::Alvar { .. } => {
                Err("direct partition remove is unsupported on WAL-backed stores".to_string())
            }
        }
    }

    /// Full sorted partition scan used during startup seeding on direct backends (`Fjall`, `Redb`).
    ///
    /// WAL-backed stores seed via `BackingStore::scan_all` instead.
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
            Self::WalRedb { .. } | Self::Alvar { .. } => Err(
                "direct partition iter is unsupported on WAL-backed stores (uses BackingStore::scan_all)"
                    .to_string(),
            ),
        }
    }

    /// Inclusive key-range scan used for property-value record chains on direct backends.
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
            Self::WalRedb { .. } | Self::Alvar { .. } => {
                Err("direct partition range is unsupported on WAL-backed stores".to_string())
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn as_fjall(&self) -> Option<&fjall::Keyspace> {
        match self {
            Self::Fjall(keyspace) => Some(keyspace),
            Self::Redb { .. } | Self::WalRedb { .. } | Self::Alvar { .. } => None,
        }
    }
}

/// Owned, sorted key-value iterator across direct KV backends (`Fjall`, `Redb`).
///
/// Used during startup relation seeding.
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

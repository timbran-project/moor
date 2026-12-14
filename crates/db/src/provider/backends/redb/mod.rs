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

//! `redb` storage backends: direct (`world.redb`) and WAL-fronted chunked (`world.wal.redb`).

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::RwLock;
use redb::{
    CompactionMode, Durability, ReadableDatabase, ReadableTable, TableDefinition, TableError,
};
use semver::Version;
use tracing::{info, warn};

use crate::{
    DatabaseOpenError, DatabaseRelation, RedbConfig,
    provider::{CURRENT_DB_VERSION, VERSION_KEY},
};

pub(crate) mod backing_store;

pub(crate) use backing_store::{RedbBackingStore, WAL_REDB_FILE_NAME};

/// File name for a direct redb database inside a mooR database directory.
pub const REDB_FILE_NAME: &str = "world.redb";

/// Table definition type used for all redb key-value tables.
pub(crate) type RedbTableDef = TableDefinition<'static, &'static [u8], &'static [u8]>;

#[inline]
pub(crate) const fn redb_table(name: &'static str) -> RedbTableDef {
    TableDefinition::new(name)
}

/// Handle to an opened direct redb database and its tuning configuration.
///
/// The `RwLock` protects exclusive `&mut Database` access for `compact()` while allowing
/// concurrent `begin_read()` / `begin_write()` handle acquisition under shared read locks.
#[derive(Clone)]
pub(crate) struct RedbDatabase {
    pub(crate) db: Arc<RwLock<redb::Database>>,
    file_path: PathBuf,
    config: RedbConfig,
}

impl RedbDatabase {
    pub(crate) fn open(
        path: &Path,
        redb_config: &RedbConfig,
    ) -> Result<(Self, bool), DatabaseOpenError> {
        let path_buf = path.to_path_buf();
        if path.exists() && !path.is_dir() {
            return Err(DatabaseOpenError::Open {
                path: path_buf,
                detail: "Database path exists and is not a directory".to_string(),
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
            Self {
                db: Arc::new(RwLock::new(db)),
                file_path,
                config: redb_config.clone(),
            },
            fresh,
        ))
    }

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

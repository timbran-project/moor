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

//! Peer storage engine backends (`fjall`, `redb`, `alvar`).
//!
//! Each backend owns its on-disk format checks, compaction/maintenance hooks, and store handles:
//! - [`fjall`]: direct LSM-tree backend (`<db_dir>/`).
//! - [`redb`]: direct B-tree backend (`<db_dir>/world.redb`) and WAL-fronted chunked
//!   `RedbBackingStore` (`<db_dir>/world.wal.redb`).
//! - [`alvar`]: `BackingStore` adapter over `moor_alvar::AlvarStore` (`<db_dir>/segments/`).
//!
//! Cross-backend directory mismatch checks are centralized here in
//! [`check_directory_backend_mismatch`] so individual backends do not need to know about each
//! other's on-disk filenames.

use std::path::Path;

use crate::{DatabaseBackend, DatabaseOpenError};

pub(crate) mod alvar;
pub(crate) mod fjall;
pub(crate) mod redb;

/// Verify that `path` does not already contain a database created by a different backend.
pub(crate) fn check_directory_backend_mismatch(
    path: &Path,
    backend: DatabaseBackend,
) -> Result<(), DatabaseOpenError> {
    let has_alvar = path.join(alvar::SEGMENTS_DIR_NAME).exists();
    let has_wal_redb = path.join(redb::WAL_REDB_FILE_NAME).exists();
    let has_redb = path.join(redb::REDB_FILE_NAME).exists();
    let has_fjall = path.join("version").exists()
        || path.join("keyspaces").exists()
        || path.join("partitions").exists()
        || path.join("journals").exists();

    let path_buf = path.to_path_buf();
    let target = match backend {
        DatabaseBackend::Fjall => "fjall",
        DatabaseBackend::Redb => "redb",
        DatabaseBackend::WalRedb => "wal-redb",
        DatabaseBackend::Alvar => "alvar",
    };

    if backend != DatabaseBackend::Alvar && has_alvar {
        return Err(DatabaseOpenError::Format {
            path: path_buf,
            detail: format!(
                "Directory contains an alvar database, but backend is configured as {target}"
            ),
        });
    }
    if backend != DatabaseBackend::WalRedb && has_wal_redb {
        return Err(DatabaseOpenError::Format {
            path: path_buf,
            detail: format!(
                "Directory contains a wal-redb database ({}), but backend is configured as {target}",
                redb::WAL_REDB_FILE_NAME
            ),
        });
    }
    if backend != DatabaseBackend::Redb && has_redb {
        return Err(DatabaseOpenError::Format {
            path: path_buf,
            detail: format!(
                "Directory contains a redb database ({}), but backend is configured as {target}",
                redb::REDB_FILE_NAME
            ),
        });
    }
    if backend != DatabaseBackend::Fjall && has_fjall {
        return Err(DatabaseOpenError::Format {
            path: path_buf,
            detail: format!(
                "Directory contains a Fjall database, but backend is configured as {target}"
            ),
        });
    }
    Ok(())
}

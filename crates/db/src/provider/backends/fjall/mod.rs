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

//! Fjall LSM-tree storage backend.

use std::path::Path;

use crate::DatabaseOpenError;

pub(crate) mod format;
pub(crate) mod maintenance;

/// Open or initialize a Fjall database at `path`, returning `(database, fresh)`.
pub(crate) fn open(path: &Path) -> Result<(fjall::Database, bool), DatabaseOpenError> {
    let path_buf = path.to_path_buf();
    format::check_format(path).map_err(|detail| DatabaseOpenError::Format {
        path: path_buf.clone(),
        detail,
    })?;

    let database = fjall::Database::builder(path)
        .open()
        .map_err(|e| DatabaseOpenError::Open {
            path: path_buf,
            detail: e.to_string(),
        })?;

    let fresh = !database.keyspace_exists("object_location");
    Ok((database, fresh))
}

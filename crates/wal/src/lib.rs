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

//! Segment-based write-ahead log (`moor-wal`).
//!
//! Pure bytes-in / bytes-out log with no domain dependencies, designed for one writer thread
//! performing natural group commit with `fdatasync`, checksummed variable-length records,
//! segment rotation and trimming, strict crash recovery, and pluggable file I/O for fault
//! injection.

pub mod format;
pub mod fs;
pub mod wal;

pub use fs::{OsDirLock, OsWalFile, OsWalFs, WalFile, WalFs};
pub use wal::{DEFAULT_MAX_SEGMENT_BYTES, RecoveryReport, Wal, WalConfig, WalError};

#[cfg(test)]
mod tests;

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

//! Log-structured, immutable-segment key-value backing store (`alvar`).

pub mod format;
pub mod fs;
mod store;

#[cfg(test)]
mod tests;

pub use format::{MANIFEST_0_NAME, MANIFEST_1_NAME, RecordKind, SegmentTier, TableId, ValueCodec};
pub use fs::{OsStoreFile, OsStoreFs, StoreFile, StoreFs};
pub use store::{
    AlvarApplyTx, AlvarCompression, AlvarConfig, AlvarError, AlvarMeta, AlvarSnapshot, AlvarStore,
    ScanAllVisitor, ScanVisitor, UnlinkPinGuard,
};

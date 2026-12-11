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

//! Store-neutral backing store traits behind `moor-wal`.

use byteview::ByteView;
use semver::Version;

use crate::{DatabaseRelation, engine::moor_db::SEQUENCE_COUNT};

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

pub(crate) fn encode_sequences(sequences: &[i64; SEQUENCE_COUNT]) -> [u8; SEQUENCE_COUNT * 8] {
    let mut out = [0u8; SEQUENCE_COUNT * 8];
    for (i, &val) in sequences.iter().enumerate() {
        out[i * 8..(i + 1) * 8].copy_from_slice(&val.to_le_bytes());
    }
    out
}

pub(crate) fn decode_sequences(bytes: &[u8]) -> Result<[i64; SEQUENCE_COUNT], String> {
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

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

//! `moor-db` adapter wiring `moor_alvar::AlvarStore` into the `BackingStore` trait.

use std::path::Path;

use byteview::ByteView;
use moor_alvar::{AlvarApplyTx, AlvarConfig, AlvarError, AlvarSnapshot, AlvarStore, TableId};
use semver::Version;

use crate::{
    DatabaseOpenError, DatabaseRelation,
    engine::moor_db::SEQUENCE_COUNT,
    provider::{
        CURRENT_DB_VERSION,
        wal::backing_store::{
            BackingApplyTx, BackingSnapshot, BackingStore, ScanAllVisitor, ScanVisitor, StoreMeta,
            decode_sequences, encode_sequences,
        },
    },
};

/// Subdirectory inside a database directory holding `alvar` manifests and `.dat` segments.
pub const SEGMENTS_DIR_NAME: &str = "segments";

const NUM_RELATIONS: u8 = 13;

/// Stable explicit mapping from `DatabaseRelation` to on-disk `alvar` table ID.
pub const fn relation_to_table_id(rel: DatabaseRelation) -> TableId {
    match rel {
        DatabaseRelation::ObjectLocation => 0,
        DatabaseRelation::ObjectParent => 1,
        DatabaseRelation::ObjectFlags => 2,
        DatabaseRelation::ObjectOwner => 3,
        DatabaseRelation::ObjectName => 4,
        DatabaseRelation::ObjectVerbdefs => 5,
        DatabaseRelation::ObjectVerbs => 6,
        DatabaseRelation::ObjectPropdefs => 7,
        DatabaseRelation::ObjectPropvalues => 8,
        DatabaseRelation::ObjectPropflags => 9,
        DatabaseRelation::EntityMetadata => 10,
        DatabaseRelation::ObjectLastMove => 11,
        DatabaseRelation::AnonymousObjectMetadata => 12,
    }
}

pub fn table_id_to_relation(tag: TableId) -> Result<DatabaseRelation, String> {
    match tag {
        0 => Ok(DatabaseRelation::ObjectLocation),
        1 => Ok(DatabaseRelation::ObjectParent),
        2 => Ok(DatabaseRelation::ObjectFlags),
        3 => Ok(DatabaseRelation::ObjectOwner),
        4 => Ok(DatabaseRelation::ObjectName),
        5 => Ok(DatabaseRelation::ObjectVerbdefs),
        6 => Ok(DatabaseRelation::ObjectVerbs),
        7 => Ok(DatabaseRelation::ObjectPropdefs),
        8 => Ok(DatabaseRelation::ObjectPropvalues),
        9 => Ok(DatabaseRelation::ObjectPropflags),
        10 => Ok(DatabaseRelation::EntityMetadata),
        11 => Ok(DatabaseRelation::ObjectLastMove),
        12 => Ok(DatabaseRelation::AnonymousObjectMetadata),
        other => Err(format!("unknown alvar relation table id {other}")),
    }
}

/// `BackingStore` adapter over `moor_alvar::AlvarStore`.
#[derive(Clone)]
pub(crate) struct AlvarBackingStore {
    inner: AlvarStore,
}

impl AlvarBackingStore {
    /// Open or create `<db_dir>/segments` as a `moor-db` alvar backing store.
    pub(crate) fn open(db_dir: &Path) -> Result<(Self, bool), DatabaseOpenError> {
        let segments_dir = db_dir.join(SEGMENTS_DIR_NAME);
        let mut config = AlvarConfig::new(NUM_RELATIONS, CURRENT_DB_VERSION);
        config.initial_user_meta = encode_sequences(&[-1i64; SEQUENCE_COUNT]).to_vec();

        let (inner, fresh) = AlvarStore::open(&segments_dir, config).map_err(|err| match err {
            AlvarError::Format { path, detail } => DatabaseOpenError::Format { path, detail },
        })?;
        Ok((Self { inner }, fresh))
    }
}

pub(crate) struct AlvarBackingApplyTx<'a> {
    inner: AlvarApplyTx<'a>,
}

impl BackingApplyTx for AlvarBackingApplyTx<'_> {
    fn put(&mut self, relation: DatabaseRelation, key: &[u8], value: &[u8]) -> Result<(), String> {
        self.inner.put(relation_to_table_id(relation), key, value)
    }

    fn delete(&mut self, relation: DatabaseRelation, key: &[u8]) -> Result<(), String> {
        self.inner.delete(relation_to_table_id(relation), key)
    }

    fn commit_durable(
        self,
        applied_version: u64,
        sequences: &[i64; SEQUENCE_COUNT],
    ) -> Result<(), String> {
        let seq_bytes = encode_sequences(sequences);
        self.inner.commit_durable(applied_version, &seq_bytes)
    }
}

pub(crate) struct AlvarBackingSnapshot {
    inner: AlvarSnapshot,
}

impl BackingSnapshot for AlvarBackingSnapshot {
    fn get(&self, relation: DatabaseRelation, key: &[u8]) -> Result<Option<ByteView>, String> {
        self.inner.get(relation_to_table_id(relation), key)
    }

    fn scan_relation(
        &self,
        relation: DatabaseRelation,
        visit: ScanVisitor<'_>,
    ) -> Result<(), String> {
        self.inner.scan_table(relation_to_table_id(relation), visit)
    }
}

impl BackingStore for AlvarBackingStore {
    type ApplyTx<'a> = AlvarBackingApplyTx<'a>;
    type Snapshot = AlvarBackingSnapshot;

    fn metadata(&self) -> Result<StoreMeta, String> {
        let meta = self.inner.metadata()?;
        let format_version = Version::parse(&meta.schema_version).map_err(|e| {
            format!(
                "invalid semver in alvar schema version '{}': {e}",
                meta.schema_version
            )
        })?;
        let sequences = decode_sequences(&meta.user_meta)?;
        Ok(StoreMeta {
            format_version,
            log_id: meta.log_id,
            applied_version: meta.applied_version,
            sequences,
        })
    }

    fn scan_relation(
        &self,
        relation: DatabaseRelation,
        visit: ScanVisitor<'_>,
    ) -> Result<(), String> {
        self.inner.scan_table(relation_to_table_id(relation), visit)
    }

    fn scan_all(&self, visit: ScanAllVisitor<'_>) -> Result<(), String> {
        self.inner.scan_all(&mut |table_id, k, v| {
            let relation = table_id_to_relation(table_id)?;
            visit(relation, k, v)
        })
    }

    fn get(&self, relation: DatabaseRelation, key: &[u8]) -> Result<Option<ByteView>, String> {
        self.inner.get(relation_to_table_id(relation), key)
    }

    fn snapshot(&self) -> Result<Self::Snapshot, String> {
        self.inner
            .snapshot()
            .map(|inner| AlvarBackingSnapshot { inner })
    }

    fn begin_apply(&self) -> Result<Self::ApplyTx<'_>, String> {
        self.inner
            .begin_apply()
            .map(|inner| AlvarBackingApplyTx { inner })
    }

    fn compact(&self) -> Result<(u64, u64), String> {
        self.inner.compact()
    }

    fn disk_bytes(&self) -> u64 {
        self.inner.disk_bytes()
    }
}

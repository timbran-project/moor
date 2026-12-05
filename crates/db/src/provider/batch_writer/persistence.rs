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

//! A storage batch and its metadata advance together through consuming states.

use super::*;
use crate::{
    RedbDurability,
    provider::{
        backends::redb::{RedbDatabase, redb_table},
        kv_store::{KvDatabase, KvPartition},
    },
};
use byteview::ByteView;

pub(super) struct PreparedPersistence<'a> {
    db: &'a fjall::Database,
    kv_db: &'a KvDatabase,
    state: &'a mut WriterState,
    write_batch: fjall::OwnedWriteBatch,
    version: u64,
    transaction: u64,
    property_value_changes: Vec<PropertyValueChainChange>,
    next_property_value_record_version: Option<u64>,
    encoding: EncodingStats,
}

/// Only a successful storage commit can create a completion capability.
pub(super) struct PersistedBatch<'a> {
    kv_db: &'a KvDatabase,
    state: &'a mut WriterState,
    version: u64,
}

impl<'a> PreparedPersistence<'a> {
    pub(super) fn prepare(
        db: &'a fjall::Database,
        kv_db: &'a KvDatabase,
        batch: EncodedCommitBatch,
        state: &'a mut WriterState,
        rollup_encoder: &RollupEncoder,
    ) -> Result<Self, String> {
        if batch.version != state.next_version {
            return Err(format!(
                "expected persistence version {}, got {}",
                state.next_version, batch.version
            ));
        }
        let EncodedCommitBatch {
            version,
            timestamp,
            operations,
            mut encoding,
        } = batch;
        let transaction = timestamp.0;
        let mut write_batch = db.batch();
        let mut property_value_changes = Vec::new();
        let property_value_record_version = state.next_property_value_record_version;

        for op in operations {
            let EncodedBatchOp { partition, op_type } = op;
            let KvPartition::Fjall(partition) = partition else {
                return Err("non-Fjall partition submitted to Fjall persistence path".to_string());
            };
            match op_type {
                EncodedBatchOpType::Insert { key, value } => {
                    write_batch.insert(&partition, key, value);
                }
                EncodedBatchOpType::Delete { key } => {
                    write_batch.remove(&partition, key);
                }
                EncodedBatchOpType::PropertyValue(op) => {
                    let EncodedPropertyValueOp { property, mutation } = op;
                    let previous_chain = state.property_value_chains.get(&property);
                    match mutation {
                        EncodedPropertyValueMutation::Replace { record } => {
                            let key = encode_property_value_record_key(
                                &property,
                                property_value_record_version,
                            );
                            write_batch.insert(&partition, key, record);
                            if let Some(chain) = previous_chain {
                                for old_version in chain.record_versions() {
                                    let key =
                                        encode_property_value_record_key(&property, old_version);
                                    write_batch.remove(&partition, key);
                                    encoding.encoded_bytes += PROPERTY_RECORD_KEY_BYTES;
                                }
                            }
                            property_value_changes.push(PropertyValueChainChange::Reset {
                                property,
                                full_version: property_value_record_version,
                            });
                        }
                        EncodedPropertyValueMutation::AppendList {
                            record,
                            payload_bytes,
                            final_value,
                        } => {
                            let Some(chain) = previous_chain else {
                                return Err(format!(
                                    "property-value append for {property} has no complete record"
                                ));
                            };
                            if chain.reaches_limit(payload_bytes, state.property_value_limits) {
                                let rollup = rollup_encoder.encode(final_value, timestamp)?;
                                db_counters().timers_rare.record_elapsed(
                                    WorldStateTimerOp::PropertyValueRollupEncode,
                                    rollup.elapsed,
                                );
                                db_counters()
                                    .counters
                                    .inc(WorldStateCountOp::PropertyValueForegroundRollup);
                                db_counters().counters.add(
                                    WorldStateCountOp::PropertyValueFullEncodedBytes,
                                    isize::try_from(rollup.record.len()).unwrap_or(isize::MAX),
                                );
                                encoding.elapsed += rollup.elapsed;
                                encoding.encoded_bytes +=
                                    PROPERTY_RECORD_KEY_BYTES + rollup.record.len();
                                let source = BatchOpSource::Property {
                                    relation: "object_propvalues",
                                    object: property.obj(),
                                    uuid: property.uuid(),
                                };
                                if encoding.slowest.as_ref().is_none_or(
                                    |(_, slowest_elapsed, _)| rollup.elapsed > *slowest_elapsed,
                                ) {
                                    encoding.slowest = Some((
                                        source,
                                        rollup.elapsed,
                                        PROPERTY_RECORD_KEY_BYTES + rollup.record.len(),
                                    ));
                                }

                                let key = encode_property_value_record_key(
                                    &property,
                                    property_value_record_version,
                                );
                                write_batch.insert(&partition, key, rollup.record);
                                for old_version in chain.record_versions() {
                                    let key =
                                        encode_property_value_record_key(&property, old_version);
                                    write_batch.remove(&partition, key);
                                    encoding.encoded_bytes += PROPERTY_RECORD_KEY_BYTES;
                                }
                                property_value_changes.push(PropertyValueChainChange::Reset {
                                    property,
                                    full_version: property_value_record_version,
                                });
                            } else {
                                let key = encode_property_value_record_key(
                                    &property,
                                    property_value_record_version,
                                );
                                write_batch.insert(&partition, key, record);
                                property_value_changes.push(PropertyValueChainChange::Append {
                                    property,
                                    record_version: property_value_record_version,
                                    payload_bytes,
                                });
                            }
                        }
                        EncodedPropertyValueMutation::Delete => {
                            if let Some(chain) = previous_chain {
                                for old_version in chain.record_versions() {
                                    let key =
                                        encode_property_value_record_key(&property, old_version);
                                    write_batch.remove(&partition, key);
                                    encoding.encoded_bytes += PROPERTY_RECORD_KEY_BYTES;
                                }
                            }
                            property_value_changes.push(PropertyValueChainChange::Delete(property));
                        }
                    }
                }
            }
        }

        let next_property_value_record_version = if property_value_changes.is_empty() {
            None
        } else {
            Some(
                property_value_record_version
                    .checked_add(1)
                    .ok_or_else(|| "property-value record version exhausted".to_string())?,
            )
        };

        Ok(Self {
            db,
            kv_db,
            state,
            write_batch,
            version,
            transaction,
            property_value_changes,
            next_property_value_record_version,
            encoding,
        })
    }

    pub(super) fn commit(self) -> Result<PersistedBatch<'a>, String> {
        self.commit_with(|batch| {
            batch
                .commit()
                .map_err(|error| format!("failed to commit Fjall write batch: {error}"))
        })
    }

    fn commit_with(
        self,
        store: impl FnOnce(fjall::OwnedWriteBatch) -> Result<(), String>,
    ) -> Result<PersistedBatch<'a>, String> {
        let Self {
            db,
            kv_db,
            state,
            write_batch,
            version,
            transaction,
            property_value_changes,
            next_property_value_record_version,
            encoding,
        } = self;
        let op_count = write_batch.len();
        let outstanding_flushes_before = db.outstanding_flushes();
        let active_compactions_before = db.active_compactions();
        let commit_start = Instant::now();
        store(write_batch)?;
        let commit_elapsed = commit_start.elapsed();
        db_counters()
            .timers_rare
            .record_elapsed(WorldStateTimerOp::BatchWriterCommit, commit_elapsed);
        for change in property_value_changes {
            match change {
                PropertyValueChainChange::Reset {
                    property,
                    full_version,
                } => {
                    state
                        .property_value_chains
                        .insert(property, PropertyValueChain::full(full_version));
                }
                PropertyValueChainChange::Append {
                    property,
                    record_version,
                    payload_bytes,
                } => {
                    state
                        .property_value_chains
                        .get_mut(&property)
                        .expect("validated property-value append chain")
                        .push_append(record_version, payload_bytes);
                }
                PropertyValueChainChange::Delete(property) => {
                    state.property_value_chains.remove(&property);
                }
            }
        }
        if let Some(next_property_value_record_version) = next_property_value_record_version {
            state.next_property_value_record_version = next_property_value_record_version;
        }

        if encoding.elapsed > ENCODE_WARNING_DURATION
            && let Some((slowest_target, slowest_encode_elapsed, slowest_encoded_bytes)) =
                encoding.slowest
        {
            warn!(
                op_count,
                encoded_bytes = encoding.encoded_bytes,
                version,
                transaction,
                encode_elapsed = ?encoding.elapsed,
                ?commit_elapsed,
                slowest_target = %slowest_target,
                ?slowest_encode_elapsed,
                slowest_encoded_bytes,
                outstanding_flushes_before,
                outstanding_flushes_after = db.outstanding_flushes(),
                active_compactions_before,
                active_compactions_after = db.active_compactions(),
                "Slow batch encoding. This value used the most encoding time. Split large property values across properties."
            );
        } else if commit_elapsed > WRITE_WARNING_DURATION {
            warn!(
                op_count,
                encoded_bytes = encoding.encoded_bytes,
                version,
                transaction,
                encode_elapsed = ?encoding.elapsed,
                ?commit_elapsed,
                outstanding_flushes_before,
                outstanding_flushes_after = db.outstanding_flushes(),
                active_compactions_before,
                active_compactions_after = db.active_compactions(),
                "Slow Fjall batch commit"
            );
        }

        Ok(PersistedBatch {
            kv_db,
            state,
            version,
        })
    }
}

enum RedbOp {
    Insert {
        table: &'static str,
        key: ByteView,
        value: ByteView,
    },
    Delete {
        table: &'static str,
        key: ByteView,
    },
}

/// Incremental builder for one or more consecutive published commits staged into a single
/// redb write transaction.
///
/// Each batch is validated and staged into temporary buffers before merging into the group,
/// so a prepare error on batch N leaves batches 0..N-1 intact and commitable as a valid prefix.
pub(super) struct RedbGroupBuilder<'a> {
    redb: &'a RedbDatabase,
    kv_db: &'a KvDatabase,
    state: &'a mut WriterState,
    ops: Vec<RedbOp>,
    first_version: u64,
    last_version: u64,
    last_transaction: u64,
    commit_count: usize,
    staged_chains: AHashMap<PropertyKey, Option<PropertyValueChain>>,
    next_property_value_record_version: u64,
    encoding: EncodingStats,
}

impl<'a> RedbGroupBuilder<'a> {
    pub(super) fn new(
        redb: &'a RedbDatabase,
        kv_db: &'a KvDatabase,
        state: &'a mut WriterState,
    ) -> Self {
        let first_version = state.next_version;
        let next_record_version = state.next_property_value_record_version;
        Self {
            redb,
            kv_db,
            state,
            ops: Vec::new(),
            first_version,
            last_version: first_version.saturating_sub(1),
            last_transaction: 0,
            commit_count: 0,
            staged_chains: AHashMap::new(),
            next_property_value_record_version: next_record_version,
            encoding: EncodingStats {
                elapsed: Duration::ZERO,
                encoded_bytes: 0,
                slowest: None,
            },
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.commit_count == 0
    }

    /// Stage one consecutive commit batch. On `Err`, the previously staged prefix is untouched.
    pub(super) fn try_push_batch(
        &mut self,
        batch: EncodedCommitBatch,
        rollup_encoder: &RollupEncoder,
    ) -> Result<(), String> {
        let expected_version = self.first_version + self.commit_count as u64;
        if batch.version != expected_version {
            return Err(format!(
                "expected persistence version {expected_version}, got {}",
                batch.version
            ));
        }

        let EncodedCommitBatch {
            version,
            timestamp,
            operations,
            encoding,
        } = batch;

        let mut batch_ops = Vec::with_capacity(operations.len());
        let mut batch_chains: AHashMap<PropertyKey, Option<PropertyValueChain>> = AHashMap::new();
        let record_version_for_batch = self.next_property_value_record_version;
        let mut batch_touched_property = false;
        let mut batch_elapsed = encoding.elapsed;
        let mut batch_encoded_bytes = encoding.encoded_bytes;
        let mut batch_slowest = encoding.slowest;

        for op in operations {
            let EncodedBatchOp { partition, op_type } = op;
            let KvPartition::Redb { name: table, .. } = partition else {
                return Err("non-redb partition submitted to redb persistence path".to_string());
            };
            match op_type {
                EncodedBatchOpType::Insert { key, value } => {
                    batch_ops.push(RedbOp::Insert { table, key, value });
                }
                EncodedBatchOpType::Delete { key } => {
                    batch_ops.push(RedbOp::Delete { table, key });
                }
                EncodedBatchOpType::PropertyValue(op) => {
                    batch_touched_property = true;
                    let EncodedPropertyValueOp { property, mutation } = op;
                    let previous_chain = match batch_chains.get(&property) {
                        Some(entry) => entry.as_ref(),
                        None => match self.staged_chains.get(&property) {
                            Some(entry) => entry.as_ref(),
                            None => self.state.property_value_chains.get(&property),
                        },
                    };
                    match mutation {
                        EncodedPropertyValueMutation::Replace { record } => {
                            let key = encode_property_value_record_key(
                                &property,
                                record_version_for_batch,
                            );
                            batch_ops.push(RedbOp::Insert {
                                table,
                                key: ByteView::from(&key[..]),
                                value: record,
                            });
                            if let Some(chain) = previous_chain {
                                for old_version in chain.record_versions() {
                                    let old_key =
                                        encode_property_value_record_key(&property, old_version);
                                    batch_ops.push(RedbOp::Delete {
                                        table,
                                        key: ByteView::from(&old_key[..]),
                                    });
                                    batch_encoded_bytes += PROPERTY_RECORD_KEY_BYTES;
                                }
                            }
                            batch_chains.insert(
                                property,
                                Some(PropertyValueChain::full(record_version_for_batch)),
                            );
                        }
                        EncodedPropertyValueMutation::AppendList {
                            record,
                            payload_bytes,
                            final_value,
                        } => {
                            let Some(chain) = previous_chain else {
                                return Err(format!(
                                    "property-value append for {property} has no complete record"
                                ));
                            };
                            if chain.reaches_limit(payload_bytes, self.state.property_value_limits)
                            {
                                let rollup = rollup_encoder.encode(final_value, timestamp)?;
                                db_counters().timers_rare.record_elapsed(
                                    WorldStateTimerOp::PropertyValueRollupEncode,
                                    rollup.elapsed,
                                );
                                db_counters()
                                    .counters
                                    .inc(WorldStateCountOp::PropertyValueForegroundRollup);
                                db_counters().counters.add(
                                    WorldStateCountOp::PropertyValueFullEncodedBytes,
                                    isize::try_from(rollup.record.len()).unwrap_or(isize::MAX),
                                );
                                batch_elapsed += rollup.elapsed;
                                batch_encoded_bytes +=
                                    PROPERTY_RECORD_KEY_BYTES + rollup.record.len();
                                let source = BatchOpSource::Property {
                                    relation: "object_propvalues",
                                    object: property.obj(),
                                    uuid: property.uuid(),
                                };
                                if batch_slowest
                                    .as_ref()
                                    .is_none_or(|(_, slowest_elapsed, _)| {
                                        rollup.elapsed > *slowest_elapsed
                                    })
                                {
                                    batch_slowest = Some((
                                        source,
                                        rollup.elapsed,
                                        PROPERTY_RECORD_KEY_BYTES + rollup.record.len(),
                                    ));
                                }

                                let key = encode_property_value_record_key(
                                    &property,
                                    record_version_for_batch,
                                );
                                batch_ops.push(RedbOp::Insert {
                                    table,
                                    key: ByteView::from(&key[..]),
                                    value: rollup.record,
                                });
                                for old_version in chain.record_versions() {
                                    let old_key =
                                        encode_property_value_record_key(&property, old_version);
                                    batch_ops.push(RedbOp::Delete {
                                        table,
                                        key: ByteView::from(&old_key[..]),
                                    });
                                    batch_encoded_bytes += PROPERTY_RECORD_KEY_BYTES;
                                }
                                batch_chains.insert(
                                    property,
                                    Some(PropertyValueChain::full(record_version_for_batch)),
                                );
                            } else {
                                let mut updated_chain = chain.clone();
                                updated_chain.push_append(record_version_for_batch, payload_bytes);
                                let key = encode_property_value_record_key(
                                    &property,
                                    record_version_for_batch,
                                );
                                batch_ops.push(RedbOp::Insert {
                                    table,
                                    key: ByteView::from(&key[..]),
                                    value: record,
                                });
                                batch_chains.insert(property, Some(updated_chain));
                            }
                        }
                        EncodedPropertyValueMutation::Delete => {
                            if let Some(chain) = previous_chain {
                                for old_version in chain.record_versions() {
                                    let old_key =
                                        encode_property_value_record_key(&property, old_version);
                                    batch_ops.push(RedbOp::Delete {
                                        table,
                                        key: ByteView::from(&old_key[..]),
                                    });
                                    batch_encoded_bytes += PROPERTY_RECORD_KEY_BYTES;
                                }
                            }
                            batch_chains.insert(property, None);
                        }
                    }
                }
            }
        }

        let next_record_version = if batch_touched_property {
            record_version_for_batch
                .checked_add(1)
                .ok_or_else(|| "property-value record version exhausted".to_string())?
        } else {
            self.next_property_value_record_version
        };

        // Batch validated cleanly; merge into the staged group.
        self.ops.extend(batch_ops);
        self.staged_chains.extend(batch_chains);
        self.next_property_value_record_version = next_record_version;
        self.last_version = version;
        self.last_transaction = timestamp.0;
        self.commit_count += 1;
        self.encoding.elapsed += batch_elapsed;
        self.encoding.encoded_bytes += batch_encoded_bytes;
        if let Some(slowest) = batch_slowest
            && self
                .encoding
                .slowest
                .as_ref()
                .is_none_or(|(_, prev, _)| slowest.1 > *prev)
        {
            self.encoding.slowest = Some(slowest);
        }
        Ok(())
    }

    pub(super) fn commit(self, force_durable: bool) -> Result<PersistedBatch<'a>, String> {
        debug_assert!(self.commit_count > 0);
        let Self {
            redb,
            kv_db,
            state,
            ops,
            first_version,
            last_version,
            last_transaction,
            commit_count,
            staged_chains,
            next_property_value_record_version,
            encoding,
        } = self;

        let sync_this_commit = redb.config().durability == RedbDurability::Immediate
            || force_durable
            || state.unsynced_redb_groups + 1 >= MAX_UNSYNCED_REDB_GROUPS
            || state.last_redb_sync.elapsed() >= redb.sync_interval();

        let durability = if sync_this_commit {
            redb::Durability::Immediate
        } else {
            redb::Durability::None
        };

        let op_count = ops.len();
        let commit_start = Instant::now();
        let mut write_txn = redb
            .begin_write()
            .map_err(|error| format!("failed to begin redb write transaction: {error}"))?;
        write_txn
            .set_durability(durability)
            .map_err(|error| format!("failed to configure redb durability: {error}"))?;

        {
            let mut open_tables: AHashMap<
                &'static str,
                redb::Table<'_, &'static [u8], &'static [u8]>,
            > = AHashMap::new();
            for op in &ops {
                match op {
                    RedbOp::Insert { table, key, value } => {
                        let tbl = match open_tables.entry(*table) {
                            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                let opened =
                                    write_txn.open_table(redb_table(table)).map_err(|error| {
                                        format!("failed to open redb table {table}: {error}")
                                    })?;
                                entry.insert(opened)
                            }
                        };
                        tbl.insert(key.as_ref(), value.as_ref()).map_err(|error| {
                            format!("failed to insert into redb table {table}: {error}")
                        })?;
                    }
                    RedbOp::Delete { table, key } => {
                        let tbl = match open_tables.entry(*table) {
                            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                let opened =
                                    write_txn.open_table(redb_table(table)).map_err(|error| {
                                        format!("failed to open redb table {table}: {error}")
                                    })?;
                                entry.insert(opened)
                            }
                        };
                        tbl.remove(key.as_ref()).map_err(|error| {
                            format!("failed to delete from redb table {table}: {error}")
                        })?;
                    }
                }
            }
        }

        write_txn
            .commit()
            .map_err(|error| format!("failed to commit redb write transaction: {error}"))?;

        let commit_elapsed = commit_start.elapsed();
        db_counters()
            .timers_rare
            .record_elapsed(WorldStateTimerOp::BatchWriterCommit, commit_elapsed);

        for (property, chain) in staged_chains {
            match chain {
                Some(chain) => {
                    state.property_value_chains.insert(property, chain);
                }
                None => {
                    state.property_value_chains.remove(&property);
                }
            }
        }
        state.next_property_value_record_version = next_property_value_record_version;
        if sync_this_commit {
            state.has_unsynced_redb_writes = false;
            state.unsynced_redb_groups = 0;
            state.last_redb_sync = Instant::now();
        } else {
            state.has_unsynced_redb_writes = true;
            state.unsynced_redb_groups += 1;
        }

        if encoding.elapsed > ENCODE_WARNING_DURATION
            && let Some((slowest_target, slowest_encode_elapsed, slowest_encoded_bytes)) =
                encoding.slowest
        {
            warn!(
                op_count,
                commit_count,
                first_version,
                last_version,
                transaction = last_transaction,
                encoded_bytes = encoding.encoded_bytes,
                encode_elapsed = ?encoding.elapsed,
                ?commit_elapsed,
                slowest_target = %slowest_target,
                ?slowest_encode_elapsed,
                slowest_encoded_bytes,
                "Slow batch encoding. This value used the most encoding time. Split large property values across properties."
            );
        } else if commit_elapsed > WRITE_WARNING_DURATION {
            warn!(
                op_count,
                commit_count,
                first_version,
                last_version,
                transaction = last_transaction,
                encoded_bytes = encoding.encoded_bytes,
                encode_elapsed = ?encoding.elapsed,
                ?commit_elapsed,
                "Slow redb batch commit"
            );
        }

        Ok(PersistedBatch {
            kv_db,
            state,
            version: last_version,
        })
    }
}

impl PersistedBatch<'_> {
    pub(super) fn complete(self, completed_version: &AtomicU64) -> Result<(), String> {
        completed_version.store(self.version, Ordering::Release);
        self.state.next_version = self.version + 1;
        BatchWriter::reply_ready_barriers(self.kv_db, self.state, self.version)?;
        BatchWriter::reply_ready_compactions(self.kv_db, self.state, self.version);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::kv_store::{KvDatabase, KvPartition};
    use fjall::KeyspaceCreateOptions;
    use moor_var::v_int;

    #[test]
    fn storage_failure_preserves_metadata_and_success_completes_waiters() {
        let directory = tempfile::tempdir().unwrap();
        let db = fjall::Database::builder(directory.path()).open().unwrap();
        let kv_db = KvDatabase::Fjall(db.clone());
        let partition = KvPartition::Fjall(
            db.keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let property = PropertyKey::new(&Obj::mk_id(42), Uuid::from_u128(7));
        let mut state = WriterState::new(AHashMap::new(), PROPERTY_VALUE_CHAIN_LIMITS);
        let completed = AtomicU64::new(0);
        let (sender, _receiver) = flume::bounded(1);
        let rollup = RollupEncoder { sender };
        let record =
            encode_full_record(&mut planus::Builder::new(), &v_int(42), Timestamp(1)).unwrap();
        let batch = || EncodedCommitBatch {
            version: 1,
            timestamp: Timestamp(1),
            operations: vec![EncodedBatchOp {
                partition: partition.clone(),
                op_type: EncodedBatchOpType::PropertyValue(EncodedPropertyValueOp {
                    property: property.clone(),
                    mutation: EncodedPropertyValueMutation::Replace {
                        record: ByteView::from(record.clone()),
                    },
                }),
            }],
            encoding: EncodingStats {
                elapsed: Duration::ZERO,
                encoded_bytes: record.len(),
                slowest: None,
            },
        };
        let (reply, barrier) = oneshot::channel();
        state.barrier_waiters.push((1, reply));
        let result = PreparedPersistence::prepare(&db, &kv_db, batch(), &mut state, &rollup)
            .unwrap()
            .commit_with(|_| Err("injected storage error".to_string()));
        assert!(matches!(result, Err(ref e) if e == "injected storage error"));
        drop(result);
        assert_eq!(state.next_version, 1);
        assert_eq!(state.next_property_value_record_version, 1);
        assert!(state.property_value_chains.is_empty());
        assert_eq!(completed.load(Ordering::Acquire), 0);
        assert!(barrier.try_recv().is_err());
        let key = encode_property_value_record_key(&property, 1);
        assert!(partition.get(&key).unwrap().is_none());

        let persisted = PreparedPersistence::prepare(&db, &kv_db, batch(), &mut state, &rollup)
            .unwrap()
            .commit()
            .unwrap();
        // Acceptance and metadata updates precede publication to waiters.
        assert_eq!(completed.load(Ordering::Acquire), 0);
        assert!(barrier.try_recv().is_err());
        persisted.complete(&completed).unwrap();
        assert_eq!(completed.load(Ordering::Acquire), 1);
        assert_eq!(state.next_version, 2);
        assert_eq!(state.next_property_value_record_version, 2);
        assert_eq!(
            state.property_value_chains[&property],
            PropertyValueChain::full(1)
        );
        barrier.recv().unwrap().unwrap();
        assert_eq!(
            partition.get(&key).unwrap().unwrap().as_ref(),
            record.as_slice()
        );
    }
}

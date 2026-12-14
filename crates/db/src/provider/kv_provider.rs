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

//! Generic key-value persistence provider backed by a [`KvPartition`].
//!
//! Used by direct KV backends (`fjall`, `redb`) for startup seeding (`Provider::seed`) and for
//! encoding committed working sets into `BatchWriter` operations (`RelationStorage`). Once
//! `MoorDB::try_open` finishes seeding and marks relations `fully_loaded`, normal runtime
//! transaction reads are served from in-memory snapshots rather than `KvProvider::get`.

use std::marker::PhantomData;

use byteview::ByteView;
use moor_common::model::WorldStateTimerOp;

use crate::{
    db_counters,
    provider::{
        Provider, RelationStorage,
        batch_writer::{BatchEncoder, BatchOp, BatchOpSource, BatchOpType, BatchValue},
        codec::{EncodeValue, ValueCodec, decode_stored_value},
        kv_store::KvPartition,
    },
    tx::{EncodeFor, Error, OpType, RelationCodomain, RelationDomain, Timestamp, WorkingSet},
};

/// Key-value backing provider used for startup reads and encoding transaction writes.
#[derive(Clone)]
pub(crate) struct KvProvider<Domain, Codomain>
where
    Domain: RelationDomain,
    Codomain: RelationCodomain,
{
    relation_name: &'static str,
    partition: KvPartition,
    marker: PhantomData<fn() -> (Domain, Codomain)>,
}

struct KvBatchValue<Codomain>
where
    Codomain: RelationCodomain,
{
    codomain: Codomain,
}

impl<Codomain> BatchValue for KvBatchValue<Codomain>
where
    Codomain: RelationCodomain,
    ValueCodec: EncodeValue<Codomain>,
{
    fn encode(
        self: Box<Self>,
        timestamp: Timestamp,
        encoder: &mut BatchEncoder,
    ) -> Result<ByteView, Error> {
        ValueCodec.encode_value(&self.codomain, timestamp, encoder)
    }
}

impl<Domain, Codomain> KvProvider<Domain, Codomain>
where
    Domain: RelationDomain,
    Codomain: RelationCodomain,
{
    pub fn new(relation_name: &'static str, partition: KvPartition) -> Self {
        Self {
            relation_name,
            partition,
            marker: PhantomData,
        }
    }

    pub fn partition(&self) -> &KvPartition {
        &self.partition
    }

    fn batch_op_source(&self, domain: &Domain) -> BatchOpSource {
        match domain.target() {
            Some(moor_common::model::ConflictTarget::Property { object, uuid, .. }) => {
                BatchOpSource::Property {
                    relation: self.relation_name,
                    object,
                    uuid,
                }
            }
            _ => BatchOpSource::Relation(self.relation_name),
        }
    }
}

impl<Domain, Codomain> RelationStorage<Domain, Codomain> for KvProvider<Domain, Codomain>
where
    Domain: RelationDomain,
    Codomain: RelationCodomain,
    Self: EncodeFor<Domain, Stored = ByteView> + EncodeFor<Codomain, Stored = ByteView>,
    ValueCodec: EncodeValue<Codomain>,
{
    fn encode_working_set(
        &self,
        working_set: WorkingSet<Domain, Codomain>,
    ) -> Result<Vec<BatchOp>, Error> {
        let mut batch_ops = Vec::with_capacity(working_set.len());
        for (domain, op) in working_set.tuples() {
            match op.operation {
                OpType::Insert(codomain) | OpType::Update(codomain) => {
                    let key_bytes = <Self as EncodeFor<Domain>>::encode(self, &domain)?;
                    let source = self.batch_op_source(&domain);
                    let batch_value: Box<dyn BatchValue> = Box::new(KvBatchValue { codomain });
                    batch_ops.push(BatchOp {
                        partition: self.partition.clone(),
                        op_type: BatchOpType::Insert {
                            key: key_bytes,
                            value: batch_value,
                        },
                        source,
                    });
                }
                OpType::Delete => {
                    let key_bytes = <Self as EncodeFor<Domain>>::encode(self, &domain)?;
                    batch_ops.push(BatchOp {
                        partition: self.partition.clone(),
                        op_type: BatchOpType::Delete { key: key_bytes },
                        source: self.batch_op_source(&domain),
                    });
                }
            }
        }
        Ok(batch_ops)
    }
}

impl<Domain, Codomain> Provider<Domain, Codomain> for KvProvider<Domain, Codomain>
where
    Domain: RelationDomain,
    Codomain: RelationCodomain,
    Self: EncodeFor<Domain, Stored = ByteView> + EncodeFor<Codomain, Stored = ByteView>,
    ValueCodec: EncodeValue<Codomain>,
{
    fn get(&self, domain: &Domain) -> Result<Option<(Timestamp, Codomain)>, Error> {
        let _t = db_counters()
            .timers_hot
            .start(WorldStateTimerOp::ProviderTupleCheck);

        let _t = db_counters()
            .timers_hot
            .start(WorldStateTimerOp::ProviderTupleLoad);
        let key_stored = <Self as EncodeFor<Domain>>::encode(self, domain)?;
        let Some(result) = self
            .partition
            .get(&key_stored)
            .map_err(Error::RetrievalFailure)?
        else {
            return Ok(None);
        };
        Ok(Some(decode_stored_value(result)?))
    }

    fn put(&self, timestamp: Timestamp, domain: &Domain, codomain: &Codomain) -> Result<(), Error> {
        let key_bytes = <Self as EncodeFor<Domain>>::encode(self, domain)?;
        let value = ValueCodec.encode_value(codomain, timestamp, &mut BatchEncoder::new())?;
        self.partition
            .insert(&key_bytes, &value)
            .map_err(Error::StorageFailure)
    }

    fn del(&self, _timestamp: Timestamp, domain: &Domain) -> Result<(), Error> {
        let key_bytes = <Self as EncodeFor<Domain>>::encode(self, domain)?;
        self.partition
            .remove(&key_bytes)
            .map_err(Error::StorageFailure)
    }

    fn scan<F>(&self, predicate: &F) -> Result<Vec<(Timestamp, Domain, Codomain)>, Error>
    where
        F: Fn(&Domain, &Codomain) -> bool,
    {
        let mut result = Vec::new();
        for entry in self.partition.iter().map_err(Error::RetrievalFailure)? {
            let (key, value) = entry.map_err(Error::RetrievalFailure)?;
            let domain = <Self as EncodeFor<Domain>>::decode(self, key)?;
            let (timestamp, codomain) = decode_stored_value(value)?;
            if predicate(&domain, &codomain) {
                result.push((timestamp, domain, codomain));
            }
        }
        Ok(result)
    }

    fn stop(&self) -> Result<(), Error> {
        Ok(())
    }
}

impl<Domain, Codomain, T> EncodeFor<T> for KvProvider<Domain, Codomain>
where
    Domain: RelationDomain,
    Codomain: RelationCodomain,
    ValueCodec: EncodeFor<T, Stored = ByteView>,
{
    type Stored = ByteView;

    fn encode(&self, value: &T) -> Result<Self::Stored, Error> {
        ValueCodec.encode(value)
    }

    fn decode(&self, stored: Self::Stored) -> Result<T, Error> {
        ValueCodec.decode(stored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EntityMetadataKey,
        provider::{Provider, codec::TIMESTAMP_BYTES},
    };
    use fjall::KeyspaceCreateOptions;
    use moor_var::{Obj, Symbol, Var, v_str};

    fn metadata_keys(variant: bool) -> Vec<EntityMetadataKey> {
        let names = if variant {
            ["RCS_ID", "STRASSE", "ς"]
        } else {
            ["rcs_id", "Straße", "σ"]
        };
        let obj = Obj::mk_id(7);
        let uuid = uuid::Uuid::from_u128(42);
        names
            .into_iter()
            .flat_map(|name| {
                let name = Symbol::mk(name);
                [
                    EntityMetadataKey::object(obj, name),
                    EntityMetadataKey::property(obj, uuid, name),
                    EntityMetadataKey::verb(obj, uuid, name),
                ]
            })
            .collect()
    }

    /// Each phase runs in a fresh process with a different symbol interning order.
    #[test]
    fn metadata_keys_survive_process_restart() {
        const PHASE_ENV: &str = "MOOR_METADATA_KEY_TEST_PHASE";
        const PATH_ENV: &str = "MOOR_METADATA_KEY_TEST_PATH";
        let Ok(phase) = std::env::var(PHASE_ENV) else {
            let directory = tempfile::tempdir().unwrap();
            for phase in 0..4 {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "provider::kv_provider::tests::metadata_keys_survive_process_restart",
                        "--nocapture",
                    ])
                    .env(PHASE_ENV, phase.to_string())
                    .env(PATH_ENV, directory.path())
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "metadata restart phase {phase} failed:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            }
            return;
        };
        let phase: usize = phase.parse().unwrap();
        for index in 0..phase * 100 {
            Symbol::mk(&format!("unrelated-{phase}-{index}"));
        }
        let database = fjall::Database::builder(std::env::var_os(PATH_ENV).unwrap())
            .open()
            .unwrap();
        let partition = KvPartition::Fjall(
            database
                .keyspace("metadata", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let provider = KvProvider::<EntityMetadataKey, Var>::new("metadata", partition);
        let keys = metadata_keys(phase == 1 || phase == 3);
        let initial = v_str("release:one");
        let updated = v_str("release:two");
        if phase == 0 {
            for key in &keys {
                provider.put(Timestamp(1), key, &initial).unwrap();
            }
            return;
        }
        let rows = provider.scan(&|_, _| true).unwrap();
        if phase == 3 {
            assert!(rows.is_empty());
            for key in &keys {
                assert_eq!(provider.get(key).unwrap(), None);
            }
            return;
        }
        assert_eq!(rows.len(), keys.len());
        let expected = if phase == 1 { initial } else { updated.clone() };
        for key in &keys {
            assert_eq!(
                provider.get(key).unwrap(),
                Some((Timestamp(phase as u64), expected.clone()))
            );
            assert!(
                rows.iter()
                    .any(|(_, stored_key, value)| stored_key == key && value == &expected)
            );
            if phase == 1 {
                provider.put(Timestamp(2), key, &updated).unwrap();
            } else {
                provider.del(Timestamp(3), key).unwrap();
            }
        }
    }

    #[test]
    fn a_previous_miss_does_not_mask_a_later_value() {
        let tempdir = tempfile::tempdir().unwrap();
        let database = fjall::Database::builder(tempdir.path()).open().unwrap();
        let partition = KvPartition::Fjall(
            database
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let provider = KvProvider::<Obj, Obj>::new("values", partition);
        let key = Obj::mk_id(7);
        let value = Obj::mk_id(8);

        assert_eq!(provider.get(&key).unwrap(), None);

        provider.put(Timestamp(17), &key, &value).unwrap();

        assert_eq!(provider.get(&key).unwrap(), Some((Timestamp(17), value)));
    }

    #[test]
    fn stored_values_suffix_the_timestamp_outside_the_codec_payload() {
        let tempdir = tempfile::tempdir().unwrap();
        let database = fjall::Database::builder(tempdir.path()).open().unwrap();
        let partition = KvPartition::Fjall(
            database
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let provider = KvProvider::<Obj, Obj>::new("values", partition.clone());
        let key = Obj::mk_id(7);
        let value = Obj::mk_id(8);

        provider.put(Timestamp(123), &key, &value).unwrap();

        let encoded_key = ValueCodec.encode(&key).unwrap();
        let encoded_value = ValueCodec.encode(&value).unwrap();
        let stored = partition.get(&encoded_key).unwrap().unwrap();
        let payload_len = stored.len() - TIMESTAMP_BYTES;
        assert_eq!(&stored[..payload_len], &*encoded_value);
        assert_eq!(&stored[payload_len..], &123_u64.to_le_bytes());
        assert_eq!(provider.get(&key).unwrap(), Some((Timestamp(123), value)));
    }

    #[test]
    fn flatbuffer_payload_remains_valid_inside_timestamp_frame() {
        let tempdir = tempfile::tempdir().unwrap();
        let database = fjall::Database::builder(tempdir.path()).open().unwrap();
        let partition = KvPartition::Fjall(
            database
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let provider = KvProvider::<Obj, Var>::new("values", partition.clone());
        let key = Obj::mk_id(7);
        let value = v_str(&"context".repeat(1_024));

        provider.put(Timestamp(456), &key, &value).unwrap();

        let encoded_key = ValueCodec.encode(&key).unwrap();
        let encoded_value = ValueCodec.encode(&value).unwrap();
        let stored = partition.get(&encoded_key).unwrap().unwrap();
        let payload_len = stored.len() - TIMESTAMP_BYTES;
        assert_eq!(&stored[..payload_len], &*encoded_value);
        assert_eq!(&stored[payload_len..], &456_u64.to_le_bytes());
        assert_eq!(provider.get(&key).unwrap(), Some((Timestamp(456), value)));
    }
}

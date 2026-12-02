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

use crate::{Error, RelationIndex, Timestamp, WorkingSet};

pub(crate) mod backing_store;
pub mod batch_writer;
pub mod fjall_format;
pub(crate) mod fjall_maintenance;
pub mod fjall_provider;
pub mod in_memory_snapshot_loader;
pub(crate) mod kv_store;
pub(crate) mod property_value_provider;
pub(crate) mod property_value_store;
pub(crate) mod segment_store;
pub(crate) mod wal_codec;
pub(crate) mod wal_coordinator;

/// The `Provider` trait is a generic interface for a value store that backs the transactional
/// front.
/// The source of canonical values, and the place where durable writes go.
/// E.g. a key-value store or some other database.
pub trait Provider<Domain, Codomain>: Clone {
    fn get(&self, domain: &Domain) -> Result<Option<(Timestamp, Codomain)>, Error>;

    fn put(&self, timestamp: Timestamp, domain: &Domain, codomain: &Codomain) -> Result<(), Error>;

    fn del(&self, timestamp: Timestamp, domain: &Domain) -> Result<(), Error>;

    /// Scan the database for all keys match the given predicate
    fn scan<F>(&self, predicate: &F) -> Result<Vec<(Timestamp, Domain, Codomain)>, Error>
    where
        F: Fn(&Domain, &Codomain) -> bool;

    // Stop any background processing that is running on this provider.
    fn stop(&self) -> Result<(), Error>;

    /// Load every stored tuple into `index` at startup, and return the highest timestamp seen.
    fn seed(&self, index: &mut dyn RelationIndex<Domain, Codomain>) -> Result<Timestamp, Error>
    where
        Domain: crate::RelationDomain,
        Codomain: crate::RelationCodomain,
    {
        let mut max_timestamp = Timestamp(0);
        for (timestamp, domain, codomain) in self.scan(&|_, _| true)? {
            max_timestamp = max_timestamp.max(timestamp);
            index.insert_entry(timestamp, domain, codomain);
        }
        Ok(max_timestamp)
    }
}

/// How a relation's committed changes become writes for the batch writer.
pub(crate) trait RelationStorage<Domain, Codomain>
where
    Domain: crate::RelationDomain,
    Codomain: crate::RelationCodomain,
{
    /// Consume a published working set into operations for the batch writer.
    fn encode_working_set(
        &self,
        working_set: WorkingSet<Domain, Codomain>,
    ) -> Result<Vec<batch_writer::BatchOp>, Error>;
}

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

//! Persistence layer backing `MoorDB`.
//!
//! `MoorDB` holds the active world state in memory for transactional reads and conflict checks,
//! and delegates startup seeding, durable writes, and checkpoint export to the persistence layer
//! sharing [`codec`]:
//!
//! - **Direct KV pipeline (`fjall`, `redb`):**
//!   - [`kv_store`], [`kv_provider`], and [`property_value_provider`] seed relations on open and
//!     encode committed working sets for [`batch_writer`].
//! - **WAL-fronted pipeline (`wal-redb`, `alvar`):**
//!   - [`wal`] (`WalCoordinator`, `wal::codec`, `wal::backing_store`) appends commits to
//!     `moor-wal` and coalesces dirty keys into periodic durable applies against a monomorphized
//!     `BackingStore`.
//! - **Checkpoint export (all backends):**
//!   - [`in_memory_snapshot_loader`] exports checkpoints directly from the published in-memory
//!     `WorldStateSnapshot` without touching or pinning the storage backend.
//!
//! Engine-specific implementations sit side-by-side under [`backends`] (`fjall`, `redb`, `alvar`).

use crate::{Error, RelationIndex, Timestamp, WorkingSet};

pub(crate) mod backends;
pub mod batch_writer;
pub(crate) mod codec;
pub mod in_memory_snapshot_loader;
pub(crate) mod kv_provider;
pub(crate) mod kv_store;
pub(crate) mod property_value_provider;
pub(crate) mod property_value_store;
pub(crate) mod wal;

/// Current database format version shared across all storage backends.
/// This version is independent of the mooR release version.
pub(crate) const CURRENT_DB_VERSION: &str = "3.0.0";

/// Database version marker key stored in backend metadata/sequences tables.
pub(crate) const VERSION_KEY: &[u8] = b"__db_version__";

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

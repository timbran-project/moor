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

use fjall::KeyspaceCreateOptions;
use serde::{Deserialize, Serialize};

/// Storage engine used to persist world state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DatabaseBackend {
    #[default]
    Fjall,
    Redb,
}

/// Commit durability policy for redb write transactions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RedbDurability {
    /// Sync every committed write transaction to stable storage.
    #[default]
    Immediate,
    /// Skip per-commit fsync; crash-consistent at the last synced point, synced on clean shutdown.
    None,
}

pub const DEFAULT_REDB_CACHE_SIZE_BYTES: usize = 32 * 1024 * 1024; // 32 MiB
pub const DEFAULT_REDB_MAX_GROUP_COMMITS: usize = 64;
pub const DEFAULT_REDB_SYNC_INTERVAL_MS: u64 = 1_000; // 1 second

/// Tuning options for the redb storage backend.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RedbConfig {
    /// Page cache size in bytes. Defaults to 32 MiB.
    pub cache_size_bytes: usize,
    /// Durability policy for committed write transactions.
    pub durability: RedbDurability,
    /// Maximum number of consecutive published commits grouped into one write transaction.
    pub max_group_commits: usize,
    /// Maximum interval in milliseconds between durable syncs when `durability` is `None`.
    pub sync_interval_ms: u64,
}

impl Default for RedbConfig {
    fn default() -> Self {
        Self {
            cache_size_bytes: DEFAULT_REDB_CACHE_SIZE_BYTES,
            durability: RedbDurability::Immediate,
            max_group_commits: DEFAULT_REDB_MAX_GROUP_COMMITS,
            sync_interval_ms: DEFAULT_REDB_SYNC_INTERVAL_MS,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DatabaseConfig {
    /// Storage backend to open or create.
    pub backend: DatabaseBackend,
    /// Options used when `backend` is `DatabaseBackend::Redb`.
    pub redb: RedbConfig,
    /// Per-table configurations (Fjall only)
    pub object_location: Option<TableConfig>,
    pub object_contents: Option<TableConfig>,
    pub object_flags: Option<TableConfig>,
    pub object_parent: Option<TableConfig>,
    pub object_children: Option<TableConfig>,
    pub object_owner: Option<TableConfig>,
    pub object_name: Option<TableConfig>,
    pub object_verbdefs: Option<TableConfig>,
    pub object_verbs: Option<TableConfig>,
    pub object_propdefs: Option<TableConfig>,
    pub object_propvalues: Option<TableConfig>,
    pub object_propflags: Option<TableConfig>,
    pub entity_metadata: Option<TableConfig>,
    pub object_last_move: Option<TableConfig>,
    pub anonymous_object_metadata: Option<TableConfig>,
}

const LARGE_MEMTABLE_SIZE: u64 = 512 * 1024 * 1024; // 512 MiB

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            backend: DatabaseBackend::Fjall,
            redb: RedbConfig::default(),
            object_location: None,
            object_contents: None,
            object_flags: None,
            object_parent: None,
            object_children: None,
            object_owner: None,
            object_name: None,
            object_verbdefs: None,
            // Verbs and propvalues are hot tables under write pressure - larger memtables
            // reduce L0 segment accumulation and fjall backpressure stalls
            object_verbs: Some(TableConfig {
                max_memtable_size: Some(LARGE_MEMTABLE_SIZE),
            }),
            object_propdefs: None,
            object_propvalues: Some(TableConfig {
                max_memtable_size: Some(LARGE_MEMTABLE_SIZE),
            }),
            object_propflags: None,
            entity_metadata: None,
            object_last_move: None,
            anonymous_object_metadata: None,
        }
    }
}

impl DatabaseConfig {
    /// Validate backend-specific configuration settings.
    pub fn validate(&self) -> Result<(), String> {
        if self.backend == DatabaseBackend::Fjall && self.redb != RedbConfig::default() {
            return Err(
                "database.redb options cannot be set when database.backend is fjall; set database.backend to redb"
                    .to_string(),
            );
        }
        if self.redb.max_group_commits == 0 {
            return Err("database.redb.max_group_commits must be at least 1".to_string());
        }
        if self.redb.sync_interval_ms == 0 {
            return Err("database.redb.sync_interval_ms must be at least 1".to_string());
        }
        Ok(())
    }
}

/// Per-table configuration.
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableConfig {
    /// Various fjall keyspace creation options.
    /// Refer to the fjall documentation for more information.
    pub max_memtable_size: Option<u64>,
}

impl TableConfig {
    pub fn keyspace_options(&self) -> KeyspaceCreateOptions {
        let mut opts = KeyspaceCreateOptions::default();
        if let Some(max_memtable_size) = self.max_memtable_size {
            opts = opts.max_memtable_size(max_memtable_size);
        }
        opts
    }
}

/// Pure-Rust overrides (e.g. from CLI arguments) to apply on top of a [`DatabaseConfig`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DatabaseConfigOverrides {
    pub backend: Option<DatabaseBackend>,
    pub redb_cache_size_mb: Option<usize>,
    pub redb_durability: Option<RedbDurability>,
    pub redb_max_group_commits: Option<usize>,
    pub redb_sync_interval_ms: Option<u64>,
}

impl DatabaseConfigOverrides {
    pub fn is_empty(&self) -> bool {
        self.backend.is_none() && !self.has_redb_overrides()
    }

    pub fn has_redb_overrides(&self) -> bool {
        self.redb_cache_size_mb.is_some()
            || self.redb_durability.is_some()
            || self.redb_max_group_commits.is_some()
            || self.redb_sync_interval_ms.is_some()
    }

    pub fn apply(&self, db_config: &mut DatabaseConfig) -> Result<(), String> {
        if let Some(backend) = self.backend {
            db_config.backend = backend;
        }
        if self.has_redb_overrides() && db_config.backend != DatabaseBackend::Redb {
            return Err(
                "--redb-* flags require --db-backend redb (or database.backend: redb in config)"
                    .to_string(),
            );
        }
        if let Some(cache_mb) = self.redb_cache_size_mb {
            db_config.redb.cache_size_bytes = cache_mb.saturating_mul(1024 * 1024);
        }
        if let Some(durability) = self.redb_durability {
            db_config.redb.durability = durability;
        }
        if let Some(max_group) = self.redb_max_group_commits {
            db_config.redb.max_group_commits = max_group;
        }
        if let Some(sync_ms) = self.redb_sync_interval_ms {
            db_config.redb.sync_interval_ms = sync_ms;
        }
        db_config.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_redb_options_on_fjall_backend() {
        let mut cfg = DatabaseConfig::default();
        cfg.redb.durability = RedbDurability::None;
        assert!(cfg.validate().unwrap_err().contains("database.redb"));

        cfg.backend = DatabaseBackend::Redb;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn overrides_reject_redb_options_when_backend_is_fjall() {
        let overrides = DatabaseConfigOverrides {
            redb_durability: Some(RedbDurability::Immediate),
            ..DatabaseConfigOverrides::default()
        };
        let mut cfg = DatabaseConfig::default();
        assert!(overrides.apply(&mut cfg).unwrap_err().contains("--redb-*"));

        let overrides = DatabaseConfigOverrides {
            backend: Some(DatabaseBackend::Redb),
            redb_durability: Some(RedbDurability::None),
            redb_sync_interval_ms: Some(250),
            ..DatabaseConfigOverrides::default()
        };
        assert!(overrides.apply(&mut cfg).is_ok());
        assert_eq!(cfg.backend, DatabaseBackend::Redb);
        assert_eq!(cfg.redb.durability, RedbDurability::None);
        assert_eq!(cfg.redb.sync_interval_ms, 250);
    }
}

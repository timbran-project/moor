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

//! Primary database engine type and lifecycle.
//!
//! `MoorDB` owns relation snapshots, transaction seeding, serialized write
//! commit application, and background durability workers.

use crate::{
    AnonymousObjectMetadata, DatabaseOpenError, EntityMetadataKey, PropertyKey,
    RelationCompactionResult, StorageMaintenanceStats, StringHolder, VerbKey,
    cache::{
        ancestry_cache::AncestryCache, prop_cache::PropResolutionCache,
        verb_cache::VerbResolutionCache,
    },
    config::DatabaseConfig,
    tx::{CheckRelation, Relation, RelationTransaction, Timestamp, Tx, WorkingSet},
};
use crate::{
    engine::relation_defs::define_relations,
    provider::{
        batch_writer::{BatchWriter, CommitAdmission, CommitAdmissionError},
        in_memory_snapshot_loader::InMemorySnapshotLoader,
        kv_provider::KvProvider,
        kv_store::{KvDatabase, KvPartition},
        property_value_provider::PropertyValueProvider,
        property_value_store::PROPERTY_VALUE_CHAIN_LIMITS,
        wal::coordinator::WalCoordinator,
    },
};
use moor_common::model::loader::SnapshotInterface;
use moor_common::util::CachePadded;
use moor_common::util::Instant;
use moor_common::{
    model::{CommitResult, ObjFlag, PropDefs, PropPerms, VerbDefs, WorldStateError},
    util::BitEnum,
};
use moor_var::{NOTHING, Obj, Symbol, Var, program::ProgramType};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicU16, AtomicU64, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tracing::{error, info};
use uuid::Uuid;

mod property_policy;
mod snapshot_planes;

use snapshot_planes::SnapshotPlanes;
pub(crate) use snapshot_planes::TxSeed;

define_relations! {
    object_location == Obj, Obj,
    object_parent == Obj, Obj,
    object_flags => Obj, BitEnum<ObjFlag>,
    object_owner == Obj, Obj,
    object_name => Obj, StringHolder,
    object_verbdefs => Obj, VerbDefs,
    object_verbs => VerbKey, ProgramType,
    object_propdefs => Obj, PropDefs,
    object_propvalues => PropertyKey, Var [PropertyValueProvider],
    object_propflags => PropertyKey, PropPerms,
    entity_metadata == EntityMetadataKey, Var,
    object_last_move => Obj, Var,
    anonymous_object_metadata => Obj, AnonymousObjectMetadata,
}

// The relation macro defines the private commit-method macro used by this module.
mod commit_pipeline;

impl WorldStateSnapshot {
    /// Resolve a property name from the immutable indexes already owned by this snapshot.
    pub(crate) fn property_name(&self, object: Obj, uuid: Uuid) -> Option<Symbol> {
        let mut current = object;
        for _ in 0..256 {
            if let Some(entry) = self.object_propdefs.index_lookup(&current)
                && let Some(definition) = entry.value.find_ref(&uuid)
            {
                return Some(definition.name());
            }

            let parent = self.object_parent.index_lookup(&current)?.value;
            if parent == NOTHING || parent == current {
                return None;
            }
            current = parent;
        }
        None
    }
}

/// A cache that a transaction forks for itself.
pub(crate) trait ForkableCache {
    fn fork_cache(&self) -> Self;
}

impl ForkableCache for VerbResolutionCache {
    fn fork_cache(&self) -> Self {
        self.fork()
    }
}

impl ForkableCache for PropResolutionCache {
    fn fork_cache(&self) -> Self {
        self.fork()
    }
}

impl ForkableCache for AncestryCache {
    fn fork_cache(&self) -> Self {
        self.fork()
    }
}

/// One of a transaction's caches, forked the first time the transaction uses it. A fork takes
/// reference counts that every transaction on every core shares, and many transactions never
/// consult some of their caches.
pub(crate) struct LazyCacheFork<T> {
    owner: Arc<TransactionRelations>,
    base: for<'a> fn(&'a Caches) -> &'a T,
    fork: std::cell::OnceCell<std::cell::RefCell<T>>,
}

impl<T: ForkableCache> LazyCacheFork<T> {
    pub(crate) fn new(
        owner: Arc<TransactionRelations>,
        base: for<'a> fn(&'a Caches) -> &'a T,
    ) -> Self {
        Self {
            owner,
            base,
            fork: std::cell::OnceCell::new(),
        }
    }

    fn cell(&self) -> &std::cell::RefCell<T> {
        self.fork
            .get_or_init(|| std::cell::RefCell::new((self.base)(&self.owner.caches).fork_cache()))
    }

    pub(crate) fn borrow(&self) -> std::cell::Ref<'_, T> {
        self.cell().borrow()
    }

    pub(crate) fn borrow_mut(&self) -> std::cell::RefMut<'_, T> {
        self.cell().borrow_mut()
    }

    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.cell();
        self.fork
            .get_mut()
            .expect("the cache was just forked")
            .get_mut()
    }

    pub(crate) fn into_inner(self) -> T {
        self.cell();
        self.fork
            .into_inner()
            .expect("the cache was just forked")
            .into_inner()
    }

    /// The fork, if this transaction has used this cache at all.
    pub(crate) fn if_forked(&self) -> Option<std::cell::Ref<'_, T>> {
        self.fork.get().map(std::cell::RefCell::borrow)
    }
}

/// Transaction-scoped bundle of resolution caches.
///
/// These caches are forked together at transaction start and published together
/// on commit to avoid mixed cache generations.
pub struct Caches {
    pub verb_resolution_cache: VerbResolutionCache,
    pub prop_resolution_cache: PropResolutionCache,
    pub ancestry_cache: AncestryCache,
}

impl Caches {
    /// Build empty caches for initial startup.
    pub fn new() -> Self {
        Self {
            verb_resolution_cache: VerbResolutionCache::new(),
            prop_resolution_cache: PropResolutionCache::new(),
            ancestry_cache: AncestryCache::default(),
        }
    }

    /// Fork all cache planes for use by a new transaction.
    pub fn fork(&self) -> Self {
        Self {
            verb_resolution_cache: self.verb_resolution_cache.fork(),
            prop_resolution_cache: self.prop_resolution_cache.fork(),
            ancestry_cache: self.ancestry_cache.fork(),
        }
    }

    /// Returns `true` if any cache in this bundle has staged modifications.
    pub fn has_changed(&self) -> bool {
        self.verb_resolution_cache.has_changed()
            || self.prop_resolution_cache.has_changed()
            || self.ancestry_cache.has_changed()
    }

    /// Report these caches' sizes as the published sizes.
    pub(crate) fn record_published_sizes(&self) {
        self.verb_resolution_cache.record_published_size();
        self.prop_resolution_cache.record_published_size();
        self.ancestry_cache.record_published_size();
    }
}

pub(crate) const SEQUENCE_COUNT: usize = 15;

pub(crate) struct SequenceState {
    values: [CachePadded<AtomicI64>; SEQUENCE_COUNT],
    dirty: AtomicU16,
}

impl SequenceState {
    fn new() -> Self {
        Self {
            values: [(); SEQUENCE_COUNT].map(|_| CachePadded::new(AtomicI64::new(-1))),
            dirty: AtomicU16::new(0),
        }
    }

    fn set_initial(&self, sequence: usize, value: i64) {
        self.values[sequence].store(value, Ordering::Relaxed);
    }

    pub(crate) fn load(&self, sequence: usize) -> i64 {
        self.values[sequence].load(Ordering::Relaxed)
    }

    pub(crate) fn increment(&self, sequence: usize) -> i64 {
        let value = self.values[sequence].fetch_add(1, Ordering::Relaxed) + 1;
        self.mark_dirty(sequence);
        value
    }

    pub(crate) fn update_max(&self, sequence: usize, value: i64) -> i64 {
        loop {
            let current = self.values[sequence].load(Ordering::Relaxed);
            if value <= current {
                return current;
            }
            if self.values[sequence]
                .compare_exchange(current, value, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                self.mark_dirty(sequence);
                return current;
            }
        }
    }

    fn mark_dirty(&self, sequence: usize) {
        self.dirty.fetch_or(1 << sequence, Ordering::Release);
    }

    fn claim_dirty(&self) -> u16 {
        self.dirty.swap(0, Ordering::AcqRel)
    }
}

/// Persistence backend pipeline owned by `MoorDB`.
pub(super) enum PersistencePipeline {
    /// Existing direct BatchWriter (Fjall and direct redb).
    Direct(BatchWriter),
    /// Write-ahead log + lazily applied chunked backing store.
    WalBacked(WalCoordinator),
}

impl PersistencePipeline {
    pub(super) fn is_wal_backed(&self) -> bool {
        matches!(self, Self::WalBacked(_))
    }

    pub(super) fn admit_commit(
        &self,
        transaction: Timestamp,
        estimated_bytes: u64,
    ) -> Result<CommitAdmission, CommitAdmissionError> {
        match self {
            Self::Direct(bw) => bw.admit_commit(transaction),
            Self::WalBacked(wal) => wal.admit_commit(transaction, estimated_bytes),
        }
    }

    pub(super) fn set_commit_queue_policy(&self, warn_after: Duration, timeout: Duration) {
        match self {
            Self::Direct(bw) => bw.set_commit_queue_policy(warn_after, timeout),
            Self::WalBacked(wal) => wal.set_commit_queue_policy(warn_after, timeout),
        }
    }

    pub(super) fn backlog_stats(&self) -> (usize, u64) {
        match self {
            Self::Direct(bw) => bw.backlog_stats(),
            Self::WalBacked(wal) => wal.backlog_stats(),
        }
    }

    pub(super) fn wal_disk_bytes(&self) -> u64 {
        match self {
            Self::Direct(_) => 0,
            Self::WalBacked(wal) => wal.wal_disk_bytes(),
        }
    }

    pub(super) fn wal_apply_metrics(&self) -> crate::provider::wal::coordinator::WalApplyMetrics {
        match self {
            Self::Direct(_) => Default::default(),
            Self::WalBacked(wal) => wal.apply_metrics(),
        }
    }

    pub(super) fn wait_for_version(&self, through_version: u64) -> Result<(), String> {
        match self {
            Self::Direct(bw) => bw.wait_for_version(through_version),
            Self::WalBacked(wal) => wal.wait_durable(through_version),
        }
    }

    pub(super) fn completed_version(&self) -> u64 {
        match self {
            Self::Direct(bw) => bw.completed_version(),
            Self::WalBacked(wal) => wal.wal_durable_version(),
        }
    }

    pub(super) fn stop(&self, published_version: u64) -> Result<(), String> {
        match self {
            Self::Direct(bw) => bw.stop(),
            Self::WalBacked(wal) => wal.stop(published_version),
        }
    }

    #[cfg(test)]
    pub(super) fn force_wal_fatal_for_test(&self, detail: &str) {
        match self {
            Self::Direct(_) => panic!("force_wal_fatal_for_test is WalBacked-only"),
            Self::WalBacked(wal) => wal.force_fatal_for_test(detail),
        }
    }

    #[cfg(test)]
    pub(super) fn hold_all_admission(&self) -> Vec<CommitAdmission> {
        match self {
            Self::Direct(bw) => bw.hold_all_admission(),
            Self::WalBacked(_) => panic!("hold_all_admission test helper is Direct-only"),
        }
    }
}

/// Core storage engine for transactional world-state access.
pub struct MoorDB {
    monotonic: CachePadded<AtomicU64>,
    keyspace: KvDatabase,
    relations: Arc<Relations>,
    snapshot_planes: Arc<SnapshotPlanes>,
    sequences: Arc<SequenceState>,
    sequences_partition: KvPartition,
    /// Background persistence pipeline (direct BatchWriter or WAL + lazy backing store)
    batch_writer: PersistencePipeline,
    /// Keeps temp directory alive for the lifetime of the database when using
    /// an ephemeral path. Dropped after storage shuts down in `Drop`.
    _tmpdir: Option<TempDir>,
}

impl TransactionContext for MoorDB {
    fn commit_writes(
        &self,
        ws: Box<WorkingSets>,
        enqueued_at: Instant,
    ) -> Result<CommitResult, WorldStateError> {
        self.commit_writes(ws, enqueued_at)
    }

    fn commit_read_only(&self, snapshot_version: u64, caches: Caches) {
        self.commit_read_only(snapshot_version, caches);
    }

    fn usage_bytes(&self) -> usize {
        self.usage_bytes()
    }
}

impl MoorDB {
    pub(crate) fn set_commit_queue_policy(&self, warn_after: Duration, timeout: Duration) {
        self.batch_writer
            .set_commit_queue_policy(warn_after, timeout);
    }

    /// Create an in-memory `SnapshotInterface` over the current published world state.
    pub fn create_snapshot(&self) -> Result<Box<dyn SnapshotInterface>, crate::tx::Error> {
        let root = self.snapshot_planes.load_root();
        if let PersistencePipeline::WalBacked(wal) = &self.batch_writer
            && let Err(err) = wal.wait_durable(root.version)
        {
            // The in-memory snapshot needs no storage access and may be the only copy of
            // commits that did not reach the WAL during an emergency checkpoint. Proceed
            // with a warning instead of aborting the export.
            tracing::warn!(
                version = root.version,
                error = %err,
                "WAL durability wait failed before snapshot export; exporting in-memory snapshot anyway"
            );
        }
        Ok(Box::new(InMemorySnapshotLoader::new(root)))
    }

    /// Wait for the current published world state to be committed into storage (or WAL-durable).
    pub fn wait_for_persistence(&self) -> Result<(), String> {
        let published_version = self.snapshot_planes.load_root().version;
        self.batch_writer.wait_for_version(published_version)
    }

    /// Create a transaction bound to the current published snapshot.
    pub(crate) fn start_transaction(self: &Arc<Self>) -> WorldStateTransaction {
        self.relations
            .start_transaction(self.clone(), self.acquire_tx_seed())
    }

    /// Stop background workers and drain queued persistence work.
    pub fn stop(&self) -> Result<(), String> {
        let published_version = self.snapshot_planes.load_root().version;

        info!(
            "Stopping persistence pipeline (published version: {})",
            published_version
        );
        let stop_result = self.batch_writer.stop(published_version);

        let final_completed = self.batch_writer.completed_version();
        if published_version > 0 && final_completed < published_version {
            let detail = format!(
                "persistence pipeline stopped before completing all writes: expected {published_version}, got {final_completed}"
            );
            error!("{detail}");
            self.relations.stop_all();
            return Err(stop_result.err().unwrap_or(detail));
        }
        if published_version > 0 {
            info!("All writes completed up to version {}", final_completed);
        }

        self.relations.stop_all();
        stop_result
    }

    /// Open (or initialize) a database and return `(db, fresh)`.
    ///
    /// `fresh` indicates no existing relation keyspaces were found.
    pub fn try_open(
        path: Option<&Path>,
        config: DatabaseConfig,
    ) -> Result<(Arc<Self>, bool), DatabaseOpenError> {
        let tmpdir = if path.is_none() {
            Some(TempDir::new().map_err(|source| DatabaseOpenError::TempDir { source })?)
        } else {
            None
        };
        let path = path.unwrap_or_else(|| tmpdir.as_ref().unwrap().path());
        let path_buf = path.to_path_buf();

        let (keyspace, mut fresh) = KvDatabase::open(path, &config)?;
        let sequences_partition = keyspace.open_sequences_partition(&path_buf)?;

        let sequences = Arc::new(SequenceState::new());
        let relations = Relations::init(&keyspace, &config, &path_buf)?;

        let (snapshot_planes, batch_writer, start_tx_num) = match &keyspace {
            KvDatabase::WalRedb(store) => {
                let wal_dir = path_buf.join("wal");
                let (initial_root, wal, recovered_dirty, store_applied_version, seq_state) =
                    relations.seed_from_wal_backing_store(
                        store,
                        &wal_dir,
                        &config.wal,
                        &sequences,
                        Arc::new(Caches::new()),
                        &path_buf,
                    )?;
                if initial_root.version > 0 || !initial_root.object_flags.is_empty() {
                    fresh = false;
                }
                let start_tx_num = initial_root
                    .committed_ts
                    .0
                    .checked_add(1)
                    .ok_or_else(|| DatabaseOpenError::TransactionTimestampExhausted {
                        path: path_buf.clone(),
                    })?
                    .max(1);
                let snapshot_planes = Arc::new(SnapshotPlanes::new(Arc::new(initial_root)));
                let wal_coordinator = WalCoordinator::start(
                    wal,
                    store.clone(),
                    Arc::clone(&snapshot_planes)
                        as Arc<dyn crate::provider::wal::coordinator::SnapshotRootSource>,
                    store_applied_version,
                    seq_state,
                    recovered_dirty,
                    config.wal.clone(),
                );
                (
                    snapshot_planes,
                    PersistencePipeline::WalBacked(wal_coordinator),
                    start_tx_num,
                )
            }
            KvDatabase::Alvar(store) => {
                let wal_dir = path_buf.join("wal");
                let (initial_root, wal, recovered_dirty, store_applied_version, seq_state) =
                    relations.seed_from_wal_backing_store(
                        store,
                        &wal_dir,
                        &config.wal,
                        &sequences,
                        Arc::new(Caches::new()),
                        &path_buf,
                    )?;
                if initial_root.version > 0 || !initial_root.object_flags.is_empty() {
                    fresh = false;
                }
                let start_tx_num = initial_root
                    .committed_ts
                    .0
                    .checked_add(1)
                    .ok_or_else(|| DatabaseOpenError::TransactionTimestampExhausted {
                        path: path_buf.clone(),
                    })?
                    .max(1);
                let snapshot_planes = Arc::new(SnapshotPlanes::new(Arc::new(initial_root)));
                let wal_coordinator = WalCoordinator::start(
                    wal,
                    store.clone(),
                    Arc::clone(&snapshot_planes)
                        as Arc<dyn crate::provider::wal::coordinator::SnapshotRootSource>,
                    store_applied_version,
                    seq_state,
                    recovered_dirty,
                    config.wal.clone(),
                );
                (
                    snapshot_planes,
                    PersistencePipeline::WalBacked(wal_coordinator),
                    start_tx_num,
                )
            }
            KvDatabase::Fjall(_) | KvDatabase::Redb(_) => {
                if !fresh {
                    // Load sequences from existing database
                    for i in 0..SEQUENCE_COUNT {
                        let seq_value = sequences_partition
                            .get(&i.to_le_bytes())
                            .map_err(|detail| DatabaseOpenError::ReadSequence {
                                path: path_buf.clone(),
                                index: i,
                                detail,
                            })?
                            .map(|b| {
                                b.get(..8)
                                    .and_then(|bytes| bytes.try_into().ok())
                                    .map(i64::from_le_bytes)
                                    .ok_or_else(|| DatabaseOpenError::DecodeSequence {
                                        path: path_buf.clone(),
                                        index: i,
                                        len: b.len(),
                                    })
                            })
                            .transpose()?
                            .unwrap_or(-1);
                        sequences.set_initial(i, seq_value);
                    }
                }

                let initial_root =
                    relations.snapshot(0, Timestamp(0), Arc::new(Caches::new()), &path_buf)?;
                // Seeding rebuilt the property-value chains; the batch writer continues from them.
                let property_value_chains =
                    relations.object_propvalues.provider().take_seeded_chains();
                let start_tx_num = initial_root
                    .committed_ts
                    .0
                    .checked_add(1)
                    .ok_or_else(|| DatabaseOpenError::TransactionTimestampExhausted {
                        path: path_buf.clone(),
                    })?
                    .max(1);
                let snapshot_planes = Arc::new(SnapshotPlanes::new(Arc::new(initial_root)));
                let batch_writer = BatchWriter::with_property_value_state(
                    keyspace.clone(),
                    property_value_chains,
                    PROPERTY_VALUE_CHAIN_LIMITS,
                );
                (
                    snapshot_planes,
                    PersistencePipeline::Direct(batch_writer),
                    start_tx_num,
                )
            }
        };

        let s = Arc::new(Self {
            monotonic: CachePadded::new(AtomicU64::new(start_tx_num)),
            relations: Arc::new(relations),
            snapshot_planes,
            sequences,
            sequences_partition,
            batch_writer,
            keyspace,
            _tmpdir: tmpdir,
        });

        if !fresh {
            crate::engine::ws_transaction::location_repair::repair_on_open(&s);
        }

        Ok((s, fresh))
    }

    /// Return current on-disk database usage in bytes.
    pub fn usage_bytes(&self) -> usize {
        self.keyspace
            .disk_space()
            .saturating_add(self.batch_writer.wal_disk_bytes()) as usize
    }

    /// Return a point-in-time view of storage maintenance state.
    pub fn storage_maintenance_stats(&self) -> StorageMaintenanceStats {
        let mut stats = self.keyspace.storage_maintenance_stats();
        let wal_bytes = self.batch_writer.wal_disk_bytes();
        stats.journal_bytes = stats.journal_bytes.saturating_add(wal_bytes);
        stats.disk_bytes = stats.disk_bytes.saturating_add(wal_bytes);
        let (pending_commits, pending_bytes) = self.batch_writer.backlog_stats();
        stats.pending_commits = pending_commits;
        stats.pending_bytes = pending_bytes;
        let apply = self.batch_writer.wal_apply_metrics();
        stats.wal_apply_cycles = apply.apply_cycles;
        stats.wal_last_apply_duration = apply.last_apply_duration;
        stats.wal_max_apply_duration = apply.max_apply_duration;
        stats.wal_last_apply_keys = apply.last_apply_keys;
        stats.wal_last_apply_bytes = apply.last_apply_bytes;
        stats.wal_total_apply_keys = apply.total_apply_keys;
        stats.wal_total_apply_bytes = apply.total_apply_bytes;
        stats.wal_unapplied_bytes = apply.unapplied_bytes;
        stats
    }

    /// Flush and major-compact only the selected relation keyspaces.
    pub fn compact_relations(
        &self,
        relations: &[DatabaseRelation],
    ) -> Result<Vec<RelationCompactionResult>, String> {
        match (&self.keyspace, &self.batch_writer) {
            (KvDatabase::Fjall(_), PersistencePipeline::Direct(_)) => {
                self.wait_for_persistence()?;
                Ok(self.relations.compact_relations(&self.keyspace, relations))
            }
            (KvDatabase::Redb(redb), PersistencePipeline::Direct(bw)) => {
                if relations.is_empty() {
                    return Ok(Vec::new());
                }
                let published_version = self.snapshot_planes.load_root().version;
                match bw.compact_redb(published_version) {
                    Ok((bytes_before, bytes_after)) => Ok(relations
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(index, relation)| {
                            if index == 0 {
                                RelationCompactionResult::completed(
                                    relation,
                                    bytes_before,
                                    bytes_after,
                                )
                            } else {
                                // redb compacts the entire database file once; report reclaimed
                                // bytes on the first entry only to avoid double-counting.
                                RelationCompactionResult::completed(
                                    relation,
                                    bytes_after,
                                    bytes_after,
                                )
                            }
                        })
                        .collect()),
                    Err(error) => {
                        let bytes = redb.disk_space();
                        Ok(relations
                            .iter()
                            .copied()
                            .map(|relation| {
                                RelationCompactionResult::failed(
                                    relation,
                                    bytes,
                                    bytes,
                                    error.clone(),
                                )
                            })
                            .collect())
                    }
                }
            }
            (
                KvDatabase::WalRedb(_) | KvDatabase::Alvar(_),
                PersistencePipeline::WalBacked(wal),
            ) => {
                if relations.is_empty() {
                    return Ok(Vec::new());
                }
                match wal.compact() {
                    Ok((bytes_before, bytes_after)) => Ok(relations
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(index, relation)| {
                            if index == 0 {
                                RelationCompactionResult::completed(
                                    relation,
                                    bytes_before,
                                    bytes_after,
                                )
                            } else {
                                RelationCompactionResult::completed(
                                    relation,
                                    bytes_after,
                                    bytes_after,
                                )
                            }
                        })
                        .collect()),
                    Err(error) => {
                        let bytes = self.keyspace.disk_space();
                        Ok(relations
                            .iter()
                            .copied()
                            .map(|relation| {
                                RelationCompactionResult::failed(
                                    relation,
                                    bytes,
                                    bytes,
                                    error.clone(),
                                )
                            })
                            .collect())
                    }
                }
            }
            _ => unreachable!("mismatched keyspace and persistence pipeline"),
        }
    }

    /// Mark all relations as fully loaded from their backing providers.
    /// Call this after bulk import operations to enable optimized reads.
    pub fn mark_all_fully_loaded(&self) {
        self.snapshot_planes.mark_all_fully_loaded(&self.relations);
    }
}

impl MoorDB {
    /// Capture timestamp, snapshot, sequence handles, and forked caches for startup.
    fn acquire_tx_seed(&self) -> TxSeed {
        let (snapshot, caches) = self.snapshot_planes.acquire_seed_caches();
        TxSeed {
            tx: Tx {
                ts: Timestamp(
                    self.monotonic
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                ),
                visible_ts: snapshot.committed_ts,
                snapshot_version: snapshot.version,
            },
            snapshot,
            sequences: self.sequences.clone(),
            caches,
        }
    }
}

impl Drop for MoorDB {
    fn drop(&mut self) {
        info!("MoorDB::drop() called - initiating shutdown");
        if let Err(error) = self.stop() {
            error!("MoorDB shutdown failed: {error}");
        }
        info!("MoorDB shutdown complete");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Provider;
    use crate::provider::property_value_store::{
        PropertyValueRecordKind, decode_property_value_record, decode_property_value_record_key,
    };
    use fjall::{Database, KeyspaceCreateOptions, PersistMode};
    use moor_common::model::HasUuid;
    use moor_common::{
        model::{CommitResult, ObjAttrs, ObjectKind, PropFlag},
        util::BitEnum,
    };
    use moor_var::{IndexMode, NOTHING, Obj, Symbol, v_int, v_list, v_str};

    fn property_value_records(
        db: &MoorDB,
    ) -> Vec<(PropertyKey, u64, PropertyValueRecordKind, Timestamp)> {
        db.relations
            .object_propvalues
            .provider()
            .partition()
            .iter()
            .unwrap()
            .map(|entry| {
                let (key, value) = entry.unwrap();
                let key = decode_property_value_record_key(&key).unwrap();
                let value = decode_property_value_record(&value).unwrap();
                (
                    key.property,
                    key.record_version,
                    value.kind,
                    value.logical_timestamp,
                )
            })
            .collect()
    }

    #[test]
    fn sequence_increment_returns_each_reserved_value_once() {
        let sequences = Arc::new(SequenceState::new());
        let mut threads = Vec::new();
        for _ in 0..8 {
            let sequences = sequences.clone();
            threads.push(std::thread::spawn(move || {
                (0..1_000)
                    .map(|_| sequences.increment(SEQUENCE_MAX_OBJECT))
                    .collect::<Vec<_>>()
            }));
        }

        let mut values = threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        values.sort_unstable();
        assert_eq!(values, (0..8_000).collect::<Vec<_>>());

        let dirty = sequences.claim_dirty();
        assert_ne!(dirty & (1 << SEQUENCE_MAX_OBJECT), 0);
        assert_eq!(sequences.claim_dirty(), 0);
    }

    #[test]
    fn reopen_recovers_tuple_timestamps_before_starting_new_transactions() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;

        for _ in 0..40 {
            drop(db.start_transaction());
        }
        let mut tx = db.start_transaction();
        tx.set_object_name(&Obj::mk_id(1), "persisted".to_string())
            .unwrap();
        let CommitResult::Success {
            timestamp: committed_timestamp,
            ..
        } = tx.commit().unwrap()
        else {
            panic!("write transaction did not commit");
        };
        db.stop().unwrap();
        drop(db);

        let reopened = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        let root = reopened.snapshot_planes.load_root();
        let entry = root.object_name.index_lookup(&Obj::mk_id(1)).unwrap();
        assert_eq!(entry.ts, Timestamp(committed_timestamp));

        let tx = reopened.start_transaction();
        assert!(tx.tx.ts.0 > committed_timestamp);
    }

    #[test]
    fn property_append_chain_survives_snapshot_export_and_reopen() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;

        let mut tx = db.start_transaction();
        let object = tx
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(NOTHING, NOTHING, NOTHING, BitEnum::new(), "append test"),
            )
            .unwrap();
        let property_uuid = tx
            .define_property(
                &object,
                &object,
                Symbol::mk("values"),
                &object,
                BitEnum::new(),
                Some(v_list(&[v_int(1), v_int(2)])),
            )
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        let mut tx = db.start_transaction();
        let current = tx
            .retrieve_property(&object, property_uuid)
            .unwrap()
            .0
            .unwrap();
        let appended = current.push(&v_int(3)).unwrap();
        tx.set_property(&object, property_uuid, appended.clone())
            .unwrap();
        let CommitResult::Success {
            timestamp: append_timestamp,
            ..
        } = tx.commit().unwrap()
        else {
            panic!("append transaction did not commit");
        };
        db.wait_for_persistence().unwrap();

        let property = PropertyKey::new(&object, property_uuid);
        let records = property_value_records(&db);
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|(stored, ..)| stored == &property));
        assert_eq!(records[0].2, PropertyValueRecordKind::Full);
        assert_eq!(records[1].2, PropertyValueRecordKind::ListAppend);
        assert_eq!(records[1].3, Timestamp(append_timestamp));

        let snapshot = db.create_snapshot().unwrap();
        assert_eq!(
            snapshot
                .get_property_value(&object, property_uuid)
                .unwrap()
                .0,
            Some(appended.clone())
        );
        let mut export = snapshot.begin_export(&[]).unwrap();
        let exported = export.next_object().unwrap().unwrap();
        let exported_property = exported
            .properties
            .iter()
            .find(|property| property.definition.uuid() == property_uuid)
            .unwrap();
        assert_eq!(exported_property.value, Some(appended.clone()));
        assert!(export.next_object().unwrap().is_none());
        drop(export);
        drop(snapshot);

        let old_max_version = records.iter().map(|record| record.1).max().unwrap();
        db.stop().unwrap();
        drop(db);

        let reopened = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        let root = reopened.snapshot_planes.load_root();
        let recovered = root.object_propvalues.index_lookup(&property).unwrap();
        assert_eq!(recovered.value, appended);
        assert_eq!(recovered.ts, Timestamp(append_timestamp));

        let mut tx = reopened.start_transaction();
        let current = tx
            .retrieve_property(&object, property_uuid)
            .unwrap()
            .0
            .unwrap();
        let appended_again = current.push(&v_int(4)).unwrap();
        tx.set_property(&object, property_uuid, appended_again.clone())
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        reopened.wait_for_persistence().unwrap();

        let records = property_value_records(&reopened);
        assert_eq!(records.len(), 3);
        assert_eq!(records[2].2, PropertyValueRecordKind::ListAppend);
        assert!(records[2].1 > old_max_version);
        assert_eq!(
            reopened
                .create_snapshot()
                .unwrap()
                .get_property_value(&object, property_uuid)
                .unwrap()
                .0,
            Some(appended_again)
        );

        let mut tx = reopened.start_transaction();
        tx.set_property(&object, property_uuid, v_list(&[v_int(99)]))
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        reopened.wait_for_persistence().unwrap();
        let records = property_value_records(&reopened);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].2, PropertyValueRecordKind::Full);

        let mut tx = reopened.start_transaction();
        tx.clear_property(&object, property_uuid).unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        reopened.wait_for_persistence().unwrap();
        assert!(property_value_records(&reopened).is_empty());
    }

    #[test]
    fn property_list_preserves_case_edit_followed_by_append_after_reopen() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;

        let mut tx = db.start_transaction();
        let object = tx
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(NOTHING, NOTHING, NOTHING, BitEnum::new(), "case test"),
            )
            .unwrap();
        let property = tx
            .define_property(
                &object,
                &object,
                Symbol::mk("names"),
                &object,
                BitEnum::new(),
                Some(v_list(&[v_str("Ada")])),
            )
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        let mut tx = db.start_transaction();
        let base = tx.retrieve_property(&object, property).unwrap().0.unwrap();
        let edited = base
            .index_set_owned(&v_int(1), &v_str("ADA"), IndexMode::OneBased)
            .unwrap();
        tx.set_property(&object, property, edited.push(&v_int(7)).unwrap())
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.stop().unwrap();
        drop(db);

        let reopened = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        let tx = reopened.start_transaction();
        let restored = tx.retrieve_property(&object, property).unwrap().0.unwrap();
        let items = restored.as_list().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1], v_int(7));
        assert_eq!(items[0].as_string(), Some("ADA"));
    }

    #[test]
    fn property_adjacent_edits_with_an_append_survive_reopen() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;

        let mut tx = db.start_transaction();
        let object = tx
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(NOTHING, NOTHING, NOTHING, BitEnum::new(), "overlap test"),
            )
            .unwrap();
        let property = tx
            .define_property(
                &object,
                &object,
                Symbol::mk("values"),
                &object,
                BitEnum::new(),
                Some(v_list(&(0..4096).map(v_int).collect::<Vec<_>>())),
            )
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        // An edit at 1021 is stored, then an edit one item earlier is added to it and an item is
        // pushed on. The stored value and the candidate differ at 1020 and 1021, and the append
        // must keep both edits.
        let stored = db
            .start_transaction()
            .retrieve_property(&object, property)
            .unwrap()
            .0
            .unwrap();
        let later = stored
            .index_set_owned(&v_int(1021), &v_int(-1), IndexMode::ZeroBased)
            .unwrap();
        let mut tx = db.start_transaction();
        tx.set_property(&object, property, later.clone()).unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        let mut tx = db.start_transaction();
        let earlier = tx.retrieve_property(&object, property).unwrap().0.unwrap();
        assert_eq!(
            earlier
                .clone()
                .index_set_owned(&v_int(1021), &v_int(-1), IndexMode::ZeroBased),
            Ok(later.clone())
        );
        let longer = earlier
            .index_set_owned(&v_int(1020), &v_int(-2), IndexMode::ZeroBased)
            .unwrap();
        let candidate = longer.push(&v_int(-7)).unwrap();
        tx.set_property(&object, property, candidate.clone())
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.wait_for_persistence().unwrap();

        db.stop().unwrap();
        drop(db);

        let reopened = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        let tx = reopened.start_transaction();
        let restored = tx.retrieve_property(&object, property).unwrap().0.unwrap();
        let items = restored.as_list().unwrap();
        assert_eq!(items.iter_ref().count(), 4097);
        assert_eq!(items[1020], v_int(-2));
        assert_eq!(items[1021], v_int(-1));
        assert_eq!(items[1022], v_int(1022));
        assert_eq!(items[4096], v_int(-7));
    }

    #[test]
    fn property_overlapping_slice_append_keeps_the_shorter_slices_items() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;

        // One item of the origin is 1; every other is 0. That item is at 1100, so it falls at
        // index 79 of the slice that starts at 1021 and at index 80 of the one that starts at
        // 1020. The two slices share the leaves they overlap.
        let origin = (0..2055)
            .map(|i| v_int(i64::from(i == 1100)))
            .collect::<moor_var::List>();
        let origin_var = moor_var::Var::from(origin.clone());
        let base = origin_var
            .range(&v_int(1021), &v_int(2054), IndexMode::ZeroBased)
            .unwrap();
        assert_eq!(base.as_list().unwrap()[79], v_int(1));

        let mut tx = db.start_transaction();
        let object = tx
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(NOTHING, NOTHING, NOTHING, BitEnum::new(), "overlap test"),
            )
            .unwrap();
        let property = tx
            .define_property(
                &object,
                &object,
                Symbol::mk("values"),
                &object,
                BitEnum::new(),
                Some(base.clone()),
            )
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        // The candidate starts one item earlier, so the 1 is at index 80, and it appends.
        let candidate = origin_var
            .range(&v_int(1020), &v_int(2054), IndexMode::ZeroBased)
            .unwrap()
            .push_owned(&v_int(-7))
            .unwrap();
        let mut tx = db.start_transaction();
        tx.set_property(&object, property, candidate.clone())
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.wait_for_persistence().unwrap();
        assert_eq!(
            db.create_snapshot()
                .unwrap()
                .get_property_value(&object, property)
                .unwrap()
                .0,
            Some(candidate.clone())
        );
        db.stop().unwrap();
        drop(db);

        let reopened = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        let tx = reopened.start_transaction();
        let restored = tx.retrieve_property(&object, property).unwrap().0.unwrap();
        let items = restored.as_list().unwrap();
        // The candidate is the base plus one item at the front and one at the end.
        assert_eq!(items.iter_ref().count(), 1036);
        assert_eq!(items[79], v_int(0));
        assert_eq!(items[80], v_int(1));
        assert_eq!(items[1035], v_int(-7));
    }

    #[test]
    fn property_front_drop_and_edit_survives_snapshot_export_and_reopen() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;

        let mut tx = db.start_transaction();
        let object = tx
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(NOTHING, NOTHING, NOTHING, BitEnum::new(), "front drop test"),
            )
            .unwrap();
        let property = tx
            .define_property(
                &object,
                &object,
                Symbol::mk("values"),
                &object,
                BitEnum::new(),
                Some(v_list(&(0..2056).map(v_int).collect::<Vec<_>>())),
            )
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        let mut tx = db.start_transaction();
        let base = tx.retrieve_property(&object, property).unwrap().0.unwrap();
        let shortened = base
            .remove_at_owned(&v_int(0), IndexMode::ZeroBased)
            .unwrap();
        tx.set_property(&object, property, shortened.clone())
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        // Drop the first item, so the tree starts at slot one. Then change logical index 1023,
        // the last item of the leaf before the first branch both trees share, and append. The
        // append is made from the value the commit reads, as a verb reads the property back
        // before it pushes.
        let shortened = db
            .start_transaction()
            .retrieve_property(&object, property)
            .unwrap()
            .0
            .unwrap();
        let edited = shortened
            .clone()
            .index_set_owned(&v_int(1024), &v_int(-1), IndexMode::OneBased)
            .unwrap();
        let candidate = edited.push(&v_int(-7)).unwrap();
        let mut tx = db.start_transaction();
        let current = tx.retrieve_property(&object, property).unwrap().0.unwrap();
        assert_eq!(current, shortened);
        tx.set_property(&object, property, candidate.clone())
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.wait_for_persistence().unwrap();

        let snapshot = db.create_snapshot().unwrap();
        assert_eq!(
            snapshot.get_property_value(&object, property).unwrap().0,
            Some(candidate.clone())
        );
        let mut export = snapshot.begin_export(&[]).unwrap();
        let exported = export.next_object().unwrap().unwrap();
        let exported_property = exported
            .properties
            .iter()
            .find(|definition| definition.definition.uuid() == property)
            .unwrap();
        assert_eq!(exported_property.value, Some(candidate.clone()));
        drop(export);
        drop(snapshot);

        db.stop().unwrap();
        drop(db);

        let reopened = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        let tx = reopened.start_transaction();
        let restored = tx.retrieve_property(&object, property).unwrap().0.unwrap();
        let items = restored.as_list().unwrap();
        assert_eq!(items.iter_ref().count(), 2056);
        assert_eq!(items[1023], v_int(-1));
        assert_eq!(items[1024], v_int(1025));
        assert_eq!(items[2055], v_int(-7));
    }

    #[test]
    fn property_value_provider_reads_match_the_seeded_index() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;

        let mut tx = db.start_transaction();
        let mut properties = Vec::new();
        for name in ["first", "second"] {
            let object = tx
                .create_object(
                    ObjectKind::NextObjid,
                    ObjAttrs::new(NOTHING, NOTHING, NOTHING, BitEnum::new(), name),
                )
                .unwrap();
            for property in ["appended", "replaced", "cleared"] {
                let uuid = tx
                    .define_property(
                        &object,
                        &object,
                        Symbol::mk(property),
                        &object,
                        BitEnum::new(),
                        Some(v_list(&[v_int(1)])),
                    )
                    .unwrap();
                properties.push((object, property, uuid));
            }
        }
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        for value in 2..5 {
            let mut tx = db.start_transaction();
            for (object, property, uuid) in &properties {
                match *property {
                    "appended" => {
                        let current = tx.retrieve_property(object, *uuid).unwrap().0.unwrap();
                        tx.set_property(object, *uuid, current.push(&v_int(value)).unwrap())
                            .unwrap();
                    }
                    "replaced" => {
                        tx.set_property(object, *uuid, v_list(&[v_int(value * 10)]))
                            .unwrap();
                    }
                    _ => {}
                }
            }
            assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        }
        let mut tx = db.start_transaction();
        for (object, property, uuid) in &properties {
            if *property == "cleared" {
                tx.clear_property(object, *uuid).unwrap();
            }
        }
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.stop().unwrap();
        drop(db);

        let reopened = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        assert!(
            property_value_records(&reopened)
                .iter()
                .any(|record| record.2 == PropertyValueRecordKind::ListAppend)
        );
        let root = reopened.snapshot_planes.load_root();
        let provider = reopened.relations.object_propvalues.provider();
        for (object, property, uuid) in &properties {
            let key = PropertyKey::new(object, *uuid);
            let seeded = root
                .object_propvalues
                .index_lookup(&key)
                .map(|entry| (entry.ts, entry.value.clone()));
            assert_eq!(provider.get(&key).unwrap(), seeded, "{object}.{property}");
            assert_eq!(seeded.is_none(), *property == "cleared");
        }

        let mut scanned = provider.scan(&|_, _| true).unwrap();
        let mut seeded = root
            .object_propvalues
            .iter()
            .map(|(key, entry)| (entry.ts, key.clone(), entry.value.clone()))
            .collect::<Vec<_>>();
        scanned.sort_by_key(|(_, key, _)| (key.obj(), key.uuid()));
        seeded.sort_by_key(|(_, key, _)| (key.obj(), key.uuid()));
        assert_eq!(scanned, seeded);
        assert_eq!(scanned.len(), 4);
    }

    #[test]
    fn reopen_rejects_a_corrupt_property_value_chain() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;

        let mut tx = db.start_transaction();
        let object = tx
            .create_object(ObjectKind::NextObjid, ObjAttrs::default())
            .unwrap();
        tx.define_property(
            &object,
            &object,
            Symbol::mk("value"),
            &object,
            BitEnum::new(),
            Some(v_int(1)),
        )
        .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.stop().unwrap();
        drop(db);

        let database = Database::builder(path).open().unwrap();
        let values = database
            .keyspace("object_propvalues", KeyspaceCreateOptions::default)
            .unwrap();
        let (key, _) = values.iter().next().unwrap().into_inner().unwrap();
        values.insert(key, b"corrupt").unwrap();
        database.persist(PersistMode::SyncAll).unwrap();
        drop(values);
        drop(database);

        let Err(error) = MoorDB::try_open(Some(path), DatabaseConfig::default()) else {
            panic!("database with a corrupt property-value chain was accepted");
        };
        assert!(matches!(
            error,
            DatabaseOpenError::SeedRelation {
                relation: "object_propvalues",
                ..
            }
        ));
    }

    #[test]
    fn reopen_rejects_a_missing_database_format_marker() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        db.stop().unwrap();
        drop(db);

        let database = Database::builder(path).open().unwrap();
        let sequences = database
            .keyspace("sequences", KeyspaceCreateOptions::default)
            .unwrap();
        sequences.remove(b"__db_version__").unwrap();
        database.persist(PersistMode::SyncAll).unwrap();
        drop(sequences);
        drop(database);

        let Err(error) = MoorDB::try_open(Some(path), DatabaseConfig::default()) else {
            panic!("database without a format marker was accepted");
        };
        assert!(matches!(error, DatabaseOpenError::Format { .. }));
    }

    #[test]
    fn relation_compaction_only_rotates_selected_relation() {
        let db = MoorDB::try_open(None, DatabaseConfig::default()).unwrap().0;
        let mut tx = db.start_transaction();
        let object = tx
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(NOTHING, NOTHING, NOTHING, BitEnum::new(), "test"),
            )
            .unwrap();
        tx.define_property(
            &object,
            &object,
            Symbol::mk("value"),
            &object,
            PropFlag::all_flags(),
            Some(v_int(1)),
        )
        .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.wait_for_persistence().unwrap();

        let selected = db
            .relations
            .object_propvalues
            .provider()
            .partition()
            .as_fjall()
            .unwrap();
        let unrelated = db
            .relations
            .object_name
            .provider()
            .partition()
            .as_fjall()
            .unwrap();
        let selected_tables_before = selected.table_count();
        let unrelated_tables_before = unrelated.table_count();

        let results = db
            .compact_relations(&[DatabaseRelation::ObjectPropvalues])
            .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].relation, DatabaseRelation::ObjectPropvalues);
        assert_eq!(results[0].error, None);
        assert!(selected.table_count() > selected_tables_before);
        assert_eq!(unrelated.table_count(), unrelated_tables_before);
    }

    #[test]
    fn relation_compaction_returns_one_ordered_result_per_selection() {
        let db = MoorDB::try_open(None, DatabaseConfig::default()).unwrap().0;
        let selected = [
            DatabaseRelation::ObjectPropvalues,
            DatabaseRelation::ObjectPropflags,
        ];

        let results = db.compact_relations(&selected).unwrap();

        assert_eq!(results.len(), selected.len());
        assert_eq!(results[0].relation, selected[0]);
        assert_eq!(results[1].relation, selected[1]);
    }

    #[test]
    fn commit_admission_timeout_does_not_publish_transaction() {
        let db = MoorDB::try_open(None, DatabaseConfig::default()).unwrap().0;
        db.set_commit_queue_policy(Duration::ZERO, Duration::from_millis(10));
        let admission = db.batch_writer.hold_all_admission();
        let root_version = db.snapshot_planes.load_root().version;
        let object = Obj::mk_id(1);
        let mut tx = db.start_transaction();
        tx.set_object_name(&object, "rejected".to_string()).unwrap();

        let error = tx.commit().unwrap_err();

        assert!(matches!(error, WorldStateError::DatabaseOverloaded(_)));
        assert_eq!(db.snapshot_planes.load_root().version, root_version);
        assert!(matches!(
            db.start_transaction().get_object_name(&object),
            Err(WorldStateError::ObjectNotFound(_))
        ));

        drop(admission);
        let mut tx = db.start_transaction();
        tx.set_object_name(&object, "accepted".to_string()).unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        assert_eq!(
            db.start_transaction().get_object_name(&object).unwrap(),
            "accepted"
        );
    }

    #[test]
    fn in_memory_snapshot_isolates_concurrent_writes_and_exports_cleanly() {
        let db = MoorDB::try_open(None, DatabaseConfig::default()).unwrap().0;
        let meta_key = Symbol::mk("import_export_id");

        let mut tx = db.start_transaction();
        let parent = tx
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(NOTHING, NOTHING, NOTHING, BitEnum::new(), "parent"),
            )
            .unwrap();
        let child = tx
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(NOTHING, parent, NOTHING, BitEnum::new(), "child"),
            )
            .unwrap();
        let prop_uuid = tx
            .define_property(
                &parent,
                &parent,
                Symbol::mk("payload"),
                &parent,
                BitEnum::new(),
                Some(v_int(1)),
            )
            .unwrap();
        tx.set_property(&child, prop_uuid, v_int(2)).unwrap();
        tx.set_object_metadata(&parent, meta_key, v_int(100))
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        let snapshot = db.create_snapshot().unwrap();

        // Mutate live state and run Fjall compaction while the snapshot is held.
        let mut tx = db.start_transaction();
        tx.set_object_name(&parent, "parent-mutated".to_string())
            .unwrap();
        tx.set_property(&parent, prop_uuid, v_int(10)).unwrap();
        tx.set_property(&child, prop_uuid, v_int(20)).unwrap();
        tx.clear_object_metadata(&parent, meta_key).unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
        db.wait_for_persistence().unwrap();

        let compact = db
            .compact_relations(&[DatabaseRelation::ObjectPropvalues])
            .unwrap();
        assert_eq!(compact.len(), 1);
        assert_eq!(compact[0].error, None);

        // Held snapshot must still observe the pre-mutation state and export both objects.
        assert_eq!(
            snapshot.get_object(&parent).unwrap().name().as_deref(),
            Some("parent")
        );
        assert_eq!(
            snapshot.get_property_value(&parent, prop_uuid).unwrap().0,
            Some(v_int(1))
        );
        assert_eq!(
            snapshot.get_property_value(&child, prop_uuid).unwrap().0,
            Some(v_int(2))
        );
        let mut export = snapshot.begin_export(&[meta_key]).unwrap();
        assert_eq!(export.object_count(), 2);
        let mut exported = Vec::new();
        while let Some(obj) = export.next_object().unwrap() {
            exported.push(obj);
        }
        let exp_parent = exported.iter().find(|o| o.oid == parent).unwrap();
        assert_eq!(exp_parent.name, "parent");
        assert_eq!(exp_parent.metadata, vec![(meta_key, v_int(100))]);
        assert_eq!(
            exp_parent
                .properties
                .iter()
                .find(|p| p.definition.uuid() == prop_uuid)
                .unwrap()
                .value,
            Some(v_int(1))
        );
        let exp_child = exported.iter().find(|o| o.oid == child).unwrap();
        assert_eq!(exp_child.name, "child");
        assert_eq!(
            exp_child
                .properties
                .iter()
                .find(|p| p.definition.uuid() == prop_uuid)
                .unwrap()
                .value,
            Some(v_int(2))
        );
    }

    #[test]
    fn wal_emergency_checkpoint_exports_in_memory_root_after_fatal_storage_error() {
        let cfg = DatabaseConfig {
            backend: crate::DatabaseBackend::WalRedb,
            ..DatabaseConfig::default()
        };
        let db = MoorDB::try_open(None, cfg).unwrap().0;

        let mut tx = db.start_transaction();
        let obj = tx
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(
                    NOTHING,
                    NOTHING,
                    NOTHING,
                    BitEnum::new_with(ObjFlag::Read),
                    "rescued",
                ),
            )
            .unwrap();
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));

        // Simulate a fatal storage failure (e.g. disk full on WAL or backing store).
        db.batch_writer
            .force_wal_fatal_for_test("injected disk full");

        // Emergency checkpoint export must still succeed from the in-memory root.
        let snapshot = db
            .create_snapshot()
            .expect("emergency checkpoint export must succeed even when WAL is fatal");
        let attrs = snapshot.get_object(&obj).unwrap();
        assert_eq!(attrs.name().as_deref(), Some("rescued"));
    }
}

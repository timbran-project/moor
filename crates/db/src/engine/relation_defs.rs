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

/// Result of checking whether prepared writes can be rebased onto a CAS winner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RebaseCheck {
    /// The cumulative bloom filter proves the write sets are disjoint.
    BloomDisjoint,
    /// Snapshot indexes prove the write sets are disjoint after a bloom hit.
    ExactlyDisjoint,
    /// At least one written key changed after the transaction was prepared.
    ActualOverlap(moor_common::model::ConflictInfo),
}

/// Return whether a key has the same authoritative state in two relation indexes.
pub(crate) fn relation_key_unchanged<Domain, Codomain>(
    checked: &dyn crate::tx::RelationIndex<Domain, Codomain>,
    winner: &dyn crate::tx::RelationIndex<Domain, Codomain>,
    key: &Domain,
) -> bool
where
    Domain: crate::tx::RelationDomain,
    Codomain: crate::tx::RelationCodomain,
{
    // Snapshot indexes are normally fully loaded. If that invariant is ever
    // relaxed, absence is not authoritative and exact rebase must fail safe.
    if !checked.is_provider_fully_loaded() || !winner.is_provider_fully_loaded() {
        return false;
    }

    let checked_ts = checked.index_lookup(key).map(|entry| entry.ts);
    let winner_ts = winner.index_lookup(key).map(|entry| entry.ts);
    checked_ts == winner_ts
}

/// Generates database relation boilerplate code.
///
/// This macro takes a list of relation definitions and generates all the necessary
/// boilerplate code including:
/// - `Relations` wrapper struct with helper methods
/// - `RelationCheckers` for transaction commit processing
/// - `WorkingSets` for transaction working sets
/// - `RelationWorkingSets` for separating caches from working sets
/// - `WorldStateTransaction` struct definition
///
/// # Syntax
///
/// ```rust,ignore
/// define_relations! {
///     field_name => DomainType, CodomainType,      // Normal relation (primary index only)
///     field_name == DomainType, CodomainType,      // Bidirectional secondary indexed relation
///     field_name => DomainType, CodomainType [ProviderType], // Stored by ProviderType
///     // ... more relations
/// }
/// ```
///
/// # Generated Code
///
/// For each relation `field_name: Domain => Codomain`, the macro generates:
/// - A field in the `Relations` struct of type `Relation<Domain, Codomain, Provider>`, where
///   `Provider` is the bracketed provider type, or `KvProvider<Domain, Codomain>` if none is given
/// - A field in the `RelationCheckers` struct for commit checking
/// - A field in the `WorkingSets` struct for transaction working sets
/// - A field in the `WorldStateTransaction` struct for relation transactions
///
/// # Generated Methods
///
/// ## Relations
/// - `init(keyspace, config)` - Initialize all relations from keyspace and config
/// - `stop_all()` - Stop all relation providers
/// - `begin_check_all()` - Begin checking phase for all relations
/// - `start_transaction(...)` - Create a new WorldStateTransaction
///
/// ## RelationCheckers
/// - `check_all(ws)` - Check all relations for conflicts
/// - `all_clean()` - Check if any relations are dirty
/// - `apply_all(ws)` - Apply all working sets to relations
/// - `commit_all(relations)` - Commit all changes with appropriate locking
///
/// ## WorkingSets
/// - `total_tuples()` - Count total tuples across all working sets
/// - `extract_relation_working_sets()` - Separate relation working sets from caches
///
/// # Example
///
/// ```rust,ignore
/// define_relations! {
///     object_location == Obj, Obj,
///     object_contents => Obj, ObjSet,
///     object_flags => Obj, BitEnum<ObjFlag>,
/// }
/// ```
///
/// This generates all the necessary boilerplate for three relations, eliminating
/// hundreds of lines of repetitive code that would otherwise need to be maintained
/// manually.
///
/// # Providers
///
/// A relation's provider stores its tuples. The provider type must implement
/// `Provider<Domain, Codomain>` and have `new(relation_name, keyspace)` and `partition()`.
///
/// # Dependencies
///
/// The macro requires the `pastey` crate for token concatenation to generate
/// unique variable names for each relation during initialization.
macro_rules! define_relations {
    // The provider a relation declares in brackets, or `KvProvider` by default.
    (@provider_type [$provider:ty], $domain:ty, $codomain:ty) => { $provider };
    (@provider_type [], $domain:ty, $codomain:ty) => { KvProvider<$domain, $codomain> };

    // Entry point: parse all items
    (
        $(
            $field:ident $arrow:tt $domain:ty, $codomain:ty $([$provider:ty])?
        ),* $(,)?
    ) => {
        define_relations!(@process [ $( ($field, $domain, $codomain, $arrow, [$($provider)?]) ),* ]);
    };

    // Main processing rule
    (@process [ $( ($field:ident, $domain:ty, $codomain:ty, $arrow:tt, $provider:tt) ),* ]) => {
        pastey::paste! {

            /// Stable identifier for a persisted database relation.
            #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
            pub enum DatabaseRelation {
                $( [<$field:camel>], )*
            }

            impl DatabaseRelation {
                pub const ALL: &'static [Self] = &[
                    $( Self::[<$field:camel>], )*
                ];

                #[must_use]
                pub const fn as_str(self) -> &'static str {
                    match self {
                        $( Self::[<$field:camel>] => stringify!($field), )*
                    }
                }

                #[must_use]
                pub fn named(name: &str) -> Option<Self> {
                    match name {
                        $( stringify!($field) => Some(Self::[<$field:camel>]), )*
                        _ => None,
                    }
                }
            }

            /// Wrapper struct containing all database relations.
            ///
            /// This struct groups all relations together and provides convenience
            /// methods for operations that need to be performed across all relations.
            pub(crate) struct Relations {
                $( $field: Relation<$domain, $codomain, define_relations!(@provider_type $provider, $domain, $codomain)>, )*
            }

            /// What one transaction's relations borrow their indexes and sources from.
            pub(crate) struct TransactionRelations {
                snapshot: std::sync::Arc<WorldStateSnapshot>,
                relations: std::sync::Arc<Relations>,
                caches: std::sync::Arc<crate::engine::moor_db::Caches>,
            }

            /// Wrapper struct for relation checkers during transaction commit.
            ///
            /// This struct holds the checking state for all relations during the
            /// commit process, allowing batch operations across all relations.
            pub(crate) struct RelationCheckers {
                $( $field: Option<CheckRelation<$domain, $codomain, define_relations!(@provider_type $provider, $domain, $codomain)>>, )*
            }

            #[derive(Clone)]
            pub(crate) struct WorldStateSnapshot {
                pub(crate) version: u64,
                pub(crate) committed_ts: crate::tx::Timestamp,
                pub(crate) caches: std::sync::Arc<crate::engine::moor_db::Caches>,
                $( pub(crate) $field: std::sync::Arc<dyn crate::tx::RelationIndex<$domain, $codomain>>, )*
                /// Cumulative bloom filter of keys modified since `bloom_since_version`.
                /// Used for fast conflict detection: if a transaction's written keys
                /// don't intersect this bloom, check_all can be skipped entirely.
                /// Also used for key-level rebase after CAS failure.
                pub(crate) commit_bloom: Option<crate::tx::CommitBloom>,
                /// The snapshot version from which `commit_bloom` has been accumulating.
                /// A transaction with `snapshot_version >= bloom_since_version` can trust
                /// the bloom filter covers all intervening commits. Otherwise, fall back
                /// to check_all.
                pub(crate) bloom_since_version: u64,
            }

            /// Trait defining the interface for processing transaction commits.
            ///
            /// This trait decouples the WorldStateTransaction from the concrete
            /// database implementation, allowing for different commit backends
            /// (e.g., real database vs. mock/in-memory for testing).
            pub(crate) trait TransactionContext: Send + Sync {
                /// Commit a write transaction with its working sets.
                fn commit_writes(
                    &self,
                    ws: Box<WorkingSets>,
                    enqueued_at: Instant,
                ) -> Result<moor_common::model::CommitResult, moor_common::model::WorldStateError>;
                /// Commit a read-only transaction, potentially updating caches.
                fn commit_read_only(&self, snapshot_version: u64, caches: crate::engine::moor_db::Caches);
                /// Get the current database disk usage in bytes.
                fn usage_bytes(&self) -> usize;
            }

            // Instantiate these private methods inside the commit state module.
            // The outer pipeline cannot check and build snapshots independently.
            macro_rules! define_relation_commit_methods {
                () => {
                    impl RelationCheckers {
                        /// Check all relations for conflicts with the given working sets.
                        ///
                        /// Returns `Ok(())` if all relations pass conflict checking,
                        /// `Err(ConflictInfo)` if any relation has a conflict.
                        fn check_all(&mut self, ws: &mut RelationWorkingSets) -> Result<(), moor_common::model::ConflictInfo> {
                            $(
                                if !ws.$field.is_empty() {
                                    let checker = self.$field.as_mut().expect("nonempty working set must have a checker");
                                    if let Err(e) = define_relations!(@check_relation $field, checker, ws) {
                                        if let crate::tx::Error::Conflict(info) = e {
                                            return Err(info);
                                        }
                                        // For other errors, create a generic conflict info
                                        return Err(moor_common::model::ConflictInfo {
                                            relation_name: checker.relation_name(),
                                            domain_key: "<unknown>".to_string(),
                                            target: None,
                                            conflict_type: moor_common::model::ConflictType::ConcurrentWrite,
                                        });
                                    }
                                }
                            )*
                            Ok(())
                        }

                        /// Update imbl indexes from working sets without touching providers.
                        /// Returns a bloom filter of modified keys for fast rebase conflict detection.
                        fn prepare_apply_all(
                            &mut self,
                            ws: &RelationWorkingSets,
                        ) -> crate::tx::CommitBloom {
                            let mut bloom = crate::tx::CommitBloom::new();
                            $(
                                if !ws.$field.is_empty() {
                                    // Insert all keys from this relation into the bloom filter
                                    for key in ws.$field.tuples_ref().keys() {
                                        bloom.insert(key);
                                    }
                                    self.$field
                                        .as_mut()
                                        .expect("nonempty working set must have a checker")
                                        .prepare_indexes(&ws.$field);
                                }
                            )*
                            bloom
                        }

                        /// Build a candidate snapshot from the updated indexes without consuming self.
                        /// The bloom filter is cumulative: this commit's keys OR'd with the
                        /// previous snapshot's bloom, covering all commits since `bloom_since_version`.
                        /// Resets when the bloom has accumulated too many versions (saturation guard).
                        fn build_snapshot(
                            &self,
                            current_root: &std::sync::Arc<WorldStateSnapshot>,
                            committed_ts: crate::tx::Timestamp,
                            combined_caches: crate::engine::moor_db::Caches,
                            mut bloom: crate::tx::CommitBloom,
                        ) -> std::sync::Arc<WorldStateSnapshot> {
                            // Decide whether to accumulate or reset the bloom.
                            // Reset if the previous bloom covers more than 32 versions —
                            // beyond that, most bits are set and the filter is useless.
                            // After reset, bloom_since_version advances to current_root.version,
                            // meaning only transactions newer than that can use the bloom skip.
                            const MAX_BLOOM_SPAN: u64 = 32;
                            let bloom_since_version = if let Some(ref prev_bloom) = current_root.commit_bloom {
                                let span = current_root.version.saturating_sub(current_root.bloom_since_version);
                                if span < MAX_BLOOM_SPAN {
                                    bloom.merge(prev_bloom);
                                    current_root.bloom_since_version
                                } else {
                                    // Reset: bloom covers only this commit
                                    current_root.version
                                }
                            } else {
                                // No previous bloom (initial snapshot). Start fresh.
                                current_root.version
                            };

                            let caches = if combined_caches.has_changed() {
                                std::sync::Arc::new(combined_caches)
                            } else {
                                current_root.caches.clone()
                            };

                            std::sync::Arc::new(WorldStateSnapshot {
                                version: current_root.version + 1,
                                committed_ts: current_root.committed_ts.max(committed_ts),
                                caches,
                                $( $field: self.$field.as_ref().map_or_else(
                                    || current_root.$field.clone(),
                                    |checker| checker.snapshot_index_or(&current_root.$field),
                                ), )*
                                commit_bloom: Some(bloom),
                                bloom_since_version,
                            })
                        }

                        /// Determine whether prepared operations can be rebased after a CAS loss.
                        ///
                        /// A bloom miss proves disjointness without index lookups. On a bloom hit
                        /// or unavailable coverage, compare the written keys in the snapshot that
                        /// was checked with the CAS winner. This exact fallback is read-only and
                        /// does not clone or rewrite the working set.
                        fn rebase_check(
                            &self,
                            ws: &RelationWorkingSets,
                            checked: &std::sync::Arc<WorldStateSnapshot>,
                            winner: &std::sync::Arc<WorldStateSnapshot>,
                        ) -> $crate::engine::relation_defs::RebaseCheck {
                            if let Err(info) = ws.check_property_policies(winner) {
                                return $crate::engine::relation_defs::RebaseCheck::ActualOverlap(info);
                            }
                            let bloom_proves_disjoint = checked.version >= winner.bloom_since_version
                                && winner.commit_bloom.as_ref().is_some_and(|winner_bloom| {
                                    true $(&& ws.$field.tuples_ref().keys().all(|key| {
                                        !winner_bloom.might_contain(key)
                                    }))*
                                });

                            if bloom_proves_disjoint {
                                return $crate::engine::relation_defs::RebaseCheck::BloomDisjoint;
                            }

                            $(
                                for key in ws.$field.tuples_ref().keys() {
                                    if define_relations!(@can_clobber $field, ws, key) {
                                        continue;
                                    }
                                    if !$crate::engine::relation_defs::relation_key_unchanged(
                                        &*checked.$field,
                                        &*winner.$field,
                                        key,
                                    ) {
                                        return $crate::engine::relation_defs::RebaseCheck::ActualOverlap(
                                            $crate::tx::make_conflict_info(
                                                self.$field
                                                    .as_ref()
                                                    .expect("nonempty working set must have a checker")
                                                    .relation_name(),
                                                key,
                                                moor_common::model::ConflictType::ConcurrentWrite,
                                            ),
                                        );
                                    }
                                }
                            )*

                            $crate::engine::relation_defs::RebaseCheck::ExactlyDisjoint
                        }

                        /// Rebuild prepared indexes on top of a winner proven disjoint from the
                        /// transaction's working set.
                        fn build_rebased_snapshot(
                            &self,
                            ws: &RelationWorkingSets,
                            winner: &std::sync::Arc<WorldStateSnapshot>,
                            committed_ts: crate::tx::Timestamp,
                            combined_caches: crate::engine::moor_db::Caches,
                            our_bloom: &crate::tx::CommitBloom,
                        ) -> std::sync::Arc<WorldStateSnapshot> {
                            // Apply the same span guard as build_snapshot: if the winner's
                            // bloom has accumulated too many versions, reset instead of merging.
                            const MAX_BLOOM_SPAN: u64 = 32;
                            let span = winner.version.saturating_sub(winner.bloom_since_version);
                            let (merged_bloom, bloom_since_version) = if span < MAX_BLOOM_SPAN {
                                let mut merged = our_bloom.clone();
                                if let Some(ref winner_bloom) = winner.commit_bloom {
                                    merged.merge(winner_bloom);
                                }
                                (merged, winner.bloom_since_version)
                            } else {
                                // Reset: bloom covers only our commit
                                (our_bloom.clone(), winner.version)
                            };

                            let caches = if combined_caches.has_changed() {
                                std::sync::Arc::new(combined_caches)
                            } else {
                                winner.caches.clone()
                            };

                            std::sync::Arc::new(WorldStateSnapshot {
                                version: winner.version + 1,
                                committed_ts: winner.committed_ts.max(committed_ts),
                                caches,
                                $( $field: self.$field.as_ref().map_or_else(
                                    || winner.$field.clone(),
                                    |checker| checker.rebased_snapshot_index(&winner.$field, &ws.$field),
                                ), )*
                                commit_bloom: Some(merged_bloom),
                                bloom_since_version,
                            })
                        }
                    }

                };
            }

            impl Relations {
                /// Initialize all relations from the given keyspace and configuration.
                ///
                /// This method creates keyspaces, providers, and relations for each
                /// defined relation, and seeds them by scanning for existing data.
                ///
                /// # Parameters
                /// - `keyspace`: The backing key-value database to open relation partitions in
                /// - `config`: Database configuration containing per-table options
                fn init(
                    keyspace: &crate::provider::kv_store::KvDatabase,
                    config: &DatabaseConfig,
                    db_path: &std::path::Path,
                ) -> Result<Self, crate::DatabaseOpenError> {
                    $(
                        // Create or open partition using field name as partition name
                        let [<$field _partition>] = keyspace.open_partition(
                            stringify!($field),
                            config.$field.as_ref(),
                            db_path,
                        )?;

                        // Create the provider for this relation keyspace.
                        let [<$field _provider>] = <define_relations!(@provider_type $provider, $domain, $codomain)>::new(
                            stringify!($field),
                            [<$field _partition>],
                        );

                        // Create relation with symbolized field name
                        let [<$field _relation>] = define_relations!(@create_relation $arrow, $field, [<$field _provider>]);

                    )*

                    let relations = Relations {
                        $( $field: [<$field _relation>], )*
                    };
                    Ok(relations)
                }

                fn snapshot(
                    &self,
                    version: u64,
                    committed_ts: crate::tx::Timestamp,
                    caches: std::sync::Arc<crate::engine::moor_db::Caches>,
                    db_path: &std::path::Path,
                ) -> Result<WorldStateSnapshot, crate::DatabaseOpenError> {
                    let mut committed_ts = committed_ts;
                    $(
                        let ([<$field _index>], max_timestamp) = self.$field
                            .seeded_index_with_max_timestamp()
                            .map_err(|e| crate::DatabaseOpenError::SeedRelation {
                                path: db_path.to_path_buf(),
                                relation: stringify!($field),
                                detail: e.to_string(),
                            })?;
                        committed_ts = committed_ts.max(max_timestamp);
                    )*

                    Ok(WorldStateSnapshot {
                        version,
                        committed_ts,
                        caches,
                        $( $field: std::sync::Arc::from([<$field _index>]), )*
                        commit_bloom: None,
                        bloom_since_version: version,
                    })
                }

                fn snapshot_with_all_fully_loaded(
                    &self,
                    current_root: &std::sync::Arc<WorldStateSnapshot>,
                ) -> std::sync::Arc<WorldStateSnapshot> {
                    std::sync::Arc::new(WorldStateSnapshot {
                        version: current_root.version,
                        committed_ts: current_root.committed_ts,
                        caches: current_root.caches.clone(),
                        $(
                            $field: {
                                let mut index = current_root.$field.fork();
                                index.set_provider_fully_loaded(true);
                                std::sync::Arc::from(index)
                            },
                        )*
                        commit_bloom: None,
                        bloom_since_version: current_root.version,
                    })
                }

                /// Seed all relation indexes from a WAL-backed
                /// [`crate::provider::wal::backing_store::BackingStore`], then replay
                /// WAL records above `store_meta.applied_version` directly onto the seeded indexes.
                fn seed_from_wal_backing_store<S: crate::provider::wal::backing_store::BackingStore>(
                    &self,
                    store: &S,
                    wal_dir: &std::path::Path,
                    wal_cfg: &crate::config::WalConfig,
                    sequences: &crate::engine::moor_db::SequenceState,
                    caches: std::sync::Arc<crate::engine::moor_db::Caches>,
                    db_path: &std::path::Path,
                ) -> Result<
                    (
                        WorldStateSnapshot,
                        moor_wal::Wal<moor_wal::OsWalFs>,
                        Vec<(u64, crate::provider::wal::coordinator::DirtyVersion)>,
                        u64,
                        [i64; crate::engine::moor_db::SEQUENCE_COUNT],
                    ),
                    crate::DatabaseOpenError,
                > {
                    use crate::provider::codec::{ValueCodec, decode_stored_value};
                    use crate::provider::wal::codec::{
                        ChangedKey, WalOpKind, decode_wal_commit,
                    };
                    use crate::provider::wal::coordinator::DirtyVersion;
                    use crate::tx::EncodeFor;
                    use byteview::ByteView;

                    let meta = store.metadata().map_err(|detail| crate::DatabaseOpenError::Format {
                        path: db_path.to_path_buf(),
                        detail,
                    })?;

                    for (i, &val) in meta.sequences.iter().enumerate() {
                        sequences.set_initial(i, val);
                    }

                    let mut committed_ts = crate::tx::Timestamp(0);
                    $(
                        let mut [<$field _index>] = self.$field.new_empty_index();
                    )*
                    store
                        .scan_all(&mut |relation, k_bytes, v_bytes| match relation {
                            $(
                                DatabaseRelation::[<$field:camel>] => {
                                    let domain: $domain = ValueCodec
                                        .decode(ByteView::from(k_bytes))
                                        .map_err(|e| format!("decode key failed: {e}"))?;
                                    let (ts, codomain): (crate::tx::Timestamp, $codomain) =
                                        decode_stored_value(ByteView::from(v_bytes))
                                            .map_err(|e| format!("decode value failed: {e}"))?;
                                    committed_ts = committed_ts.max(ts);
                                    [<$field _index>].insert_entry(ts, domain, codomain);
                                    Ok(())
                                }
                            )*
                        })
                        .map_err(|detail| crate::DatabaseOpenError::SeedRelation {
                            path: db_path.to_path_buf(),
                            relation: "all",
                            detail,
                        })?;

                    let mut recovered_dirty: Vec<(u64, DirtyVersion)> = Vec::new();
                    let mut seq_state = meta.sequences;
                    let moor_wal_cfg = moor_wal::WalConfig {
                        max_segment_bytes: wal_cfg.segment_size_bytes,
                        ..Default::default()
                    };

                    let (wal, recovery) = moor_wal::Wal::open(
                        wal_dir,
                        moor_wal_cfg,
                        meta.log_id,
                        meta.applied_version,
                        |version, payload| {
                            let commit = decode_wal_commit(payload)?;
                            let ts = commit.timestamp;
                            committed_ts = committed_ts.max(ts);

                            for &(slot, val) in &commit.sequences {
                                let idx = slot as usize;
                                if idx < crate::engine::moor_db::SEQUENCE_COUNT {
                                    sequences.update_max(idx, val);
                                    if val > seq_state[idx] {
                                        seq_state[idx] = val;
                                    }
                                }
                            }

                            let mut changed_keys = Vec::with_capacity(commit.ops.len());
                            for op in commit.ops {
                                changed_keys.push(ChangedKey {
                                    relation: op.relation,
                                    key: op.key.clone(),
                                });
                                match op.relation {
                                    $(
                                        DatabaseRelation::[<$field:camel>] => {
                                            let domain: $domain = ValueCodec
                                                .decode(op.key)
                                                .map_err(|e| format!("WAL replay key decode: {e}"))?;
                                            match op.kind {
                                                WalOpKind::Put => {
                                                    let val: $codomain = ValueCodec
                                                        .decode(op.value)
                                                        .map_err(|e| format!("WAL replay value decode: {e}"))?;
                                                    [<$field _index>].insert_entry(ts, domain, val);
                                                }
                                                WalOpKind::Delete => {
                                                    [<$field _index>].remove_entry(&domain);
                                                }
                                                WalOpKind::AppendListSuffix => {
                                                    define_relations!(@wal_replay_append $field, [<$field _index>], ts, domain, op.value)?;
                                                }
                                            }
                                        }
                                    )*
                                }
                            }

                            recovered_dirty.push((
                                version,
                                DirtyVersion {
                                    keys: changed_keys,
                                    sequences: commit.sequences,
                                    wal_bytes: (payload.len() + moor_wal::format::RECORD_HEADER_LEN) as u64,
                                },
                            ));
                            Ok(())
                        },
                    )
                    .map_err(|e| crate::DatabaseOpenError::Open {
                        path: db_path.to_path_buf(),
                        detail: format!("WAL open/recovery failed: {e}"),
                    })?;

                    if recovery.truncated_tail_bytes > 0 {
                        tracing::warn!(
                            path = ?wal_dir,
                            truncated_tail_bytes = recovery.truncated_tail_bytes,
                            last_version = recovery.last_version,
                            replayed_records = recovery.replayed_records,
                            "WAL recovery truncated torn/corrupt tail bytes from final segment"
                        );
                    }
                    if recovery.replayed_records > 0 {
                        tracing::info!(
                            path = ?wal_dir,
                            store_applied_version = meta.applied_version,
                            recovered_version = recovery.last_version,
                            replayed_records = recovery.replayed_records,
                            "Replayed unapplied commits from WAL"
                        );
                    }

                    $(
                        [<$field _index>].set_provider_fully_loaded(true);
                    )*

                    let recovered_version = recovery.last_version;
                    let snapshot = WorldStateSnapshot {
                        version: recovered_version,
                        committed_ts,
                        caches,
                        $( $field: std::sync::Arc::from([<$field _index>]), )*
                        commit_bloom: None,
                        bloom_since_version: recovered_version,
                    };

                    Ok((snapshot, wal, recovered_dirty, meta.applied_version, seq_state))
                }

                fn compact_relations(
                    &self,
                    keyspace: &crate::provider::kv_store::KvDatabase,
                    relations: &[DatabaseRelation],
                ) -> Vec<crate::RelationCompactionResult> {
                    relations
                        .iter()
                        .copied()
                        .map(|relation| match relation {
                            $(
                                DatabaseRelation::[<$field:camel>] =>
                                    keyspace.compact_partition(
                                        relation,
                                        self.$field.provider().partition(),
                                    ),
                            )*
                        })
                        .collect()
                }

                /// Consume published working sets into a Fjall commit batch.
                fn working_sets_to_batch(
                    &self,
                    working_sets: RelationWorkingSets,
                    version: u64,
                    timestamp: crate::tx::Timestamp,
                ) -> Result<crate::provider::batch_writer::CommitBatch, crate::tx::Error> {
                    let mut all_ops = Vec::new();
                    $(
                        if !working_sets.$field.is_empty() {
                            all_ops.extend(crate::provider::RelationStorage::encode_working_set(
                                self.$field.provider(),
                                working_sets.$field,
                            )?);
                        }
                    )*
                    Ok(crate::provider::batch_writer::CommitBatch::from_ops(
                        version,
                        timestamp,
                        all_ops,
                    ))
                }

                /// Stop all relation providers.
                ///
                /// This method stops background processing for all relation providers.
                /// Should be called during database shutdown.
                fn stop_all(&self) {
                    $( self.$field.stop_provider().unwrap(); )*
                }

                /// Begin the checking phase for all relations.
                ///
                /// Creates RelationCheckers for all relations, which can then be used
                /// to check for conflicts during transaction commit.
                fn begin_check_all(
                    &self,
                    snapshot: &WorldStateSnapshot,
                    working_sets: &RelationWorkingSets,
                ) -> RelationCheckers {
                    RelationCheckers {
                        $( $field: (!working_sets.$field.is_empty()).then(|| {
                            self.$field.begin_check_from_index(&*snapshot.$field)
                        }), )*
                    }
                }

                /// Start a new transaction across all relations.
                ///
                /// Creates a WorldStateTransaction with relation transactions for all
                /// defined relations, along with the necessary caches.
                ///
                /// # Parameters
                /// - `db`: Database handle used for direct commit processing
                /// - `seed`: Transaction startup context with tx metadata, snapshot, sequences,
                ///   and forked resolution caches.
                fn start_transaction(
                    self: &std::sync::Arc<Self>,
                    db: std::sync::Arc<dyn TransactionContext>,
                    seed: crate::engine::moor_db::TxSeed,
                ) -> WorldStateTransaction {
                    let crate::engine::moor_db::TxSeed {
                        tx,
                        snapshot,
                        sequences,
                        caches,
                    } = seed;
                    let owner = std::sync::Arc::new(TransactionRelations {
                        snapshot,
                        relations: self.clone(),
                        caches,
                    });
                    WorldStateTransaction {
                        tx,
                        db,
                        $( $field: self.$field.start_borrowed(
                            &tx,
                            &owner,
                            |owner| &owner.snapshot.$field,
                            |owner| owner.relations.$field.shared_source(),
                        ), )*
                        sequences,
                        verb_resolution_cache: crate::engine::moor_db::LazyCacheFork::new(
                            owner.clone(),
                            |caches| &caches.verb_resolution_cache,
                        ),
                        prop_resolution_cache: crate::engine::moor_db::LazyCacheFork::new(
                            owner.clone(),
                            |caches| &caches.prop_resolution_cache,
                        ),
                        ancestry_cache: crate::engine::moor_db::LazyCacheFork::new(
                            owner,
                            |caches| &caches.ancestry_cache,
                        ),
                        prop_perm_memo: crate::engine::ws_transaction::PropertyPermMemo::new(),
                        inherited_policy_reads: std::collections::HashSet::new(),
                        owner_change_reads: std::collections::HashSet::new(),
                        verb_program_revision: 0,
                    }
                }
            }

            /// Working sets for all relations, including caches.
            ///
            /// This struct contains the working sets for all relations along with
            /// the resolution caches used during transaction processing.
            pub(crate) struct WorkingSets {
                pub(crate) owner_change_reads: std::collections::HashSet<moor_var::Obj>,
                pub(crate) inherited_policy_reads: std::collections::HashSet<crate::model::PropertyKey>,
                #[allow(dead_code)]
                pub(crate) tx: Tx,
                $( pub(crate) $field: WorkingSet<$domain, $codomain>, )*
                pub(crate) verb_resolution_cache: VerbResolutionCache,
                pub(crate) prop_resolution_cache: PropResolutionCache,
                pub(crate) ancestry_cache: AncestryCache,
                pub(crate) has_mutations: bool,
                /// Bloom filter of all keys written in this transaction.
                pub(crate) tx_bloom: crate::tx::CommitBloom,
            }

            impl WorkingSets {
                /// Count the total number of tuples across all working sets.
                ///
                /// This is useful for logging and performance monitoring during commits.
                pub fn total_tuples(&self) -> usize {
                    0 $( + self.$field.len() )*
                }

                /// Extract relation working sets from caches.
                ///
                /// Separates the relation working sets from the resolution caches,
                /// returning them as separate values to handle ownership properly
                /// during the commit process.
                ///
                /// # Returns
                /// A tuple containing:
                /// - `RelationWorkingSets`: Working sets for all relations
                /// - `VerbResolutionCache`: Verb resolution cache
                /// - `PropResolutionCache`: Property resolution cache
                /// - `AncestryCache`: Ancestry cache
                fn extract_relation_working_sets(self) -> (RelationWorkingSets, VerbResolutionCache, PropResolutionCache, AncestryCache) {
                    let ws = RelationWorkingSets {
                        owner_change_reads: self.owner_change_reads,
                        inherited_policy_reads: self.inherited_policy_reads,
                        prepared_wal_propvalues: None,
                        $( $field: self.$field, )*
                    };
                    (ws, self.verb_resolution_cache, self.prop_resolution_cache, self.ancestry_cache)
                }
            }

            /// Working sets for relations only, without caches.
            ///
            /// This struct contains only the working sets for relations, with caches
            /// separated out to handle ownership during commit processing.
            pub(crate) struct RelationWorkingSets {
                pub(crate) owner_change_reads: std::collections::HashSet<moor_var::Obj>,
                pub(crate) inherited_policy_reads: std::collections::HashSet<crate::model::PropertyKey>,
                prepared_wal_propvalues: Option<crate::provider::property_value_store::PreparedWalPropertyValues>,
                $( $field: WorkingSet<$domain, $codomain>, )*
            }

            /// Transaction state for all database relations.
            ///
            /// This struct represents an active transaction that can read from and write to
            /// all defined database relations. It contains relation transactions for each
            /// relation, along with caches needed for transaction processing.
            pub struct WorldStateTransaction {
                /// Invalidates executable program lookups independently of resolution cache fills.
                pub(crate) verb_program_revision: u64,
                pub(crate) owner_change_reads: std::collections::HashSet<moor_var::Obj>,
                pub(crate) inherited_policy_reads: std::collections::HashSet<crate::model::PropertyKey>,
                #[allow(dead_code)]
                pub(crate) tx: Tx,
                /// Database handle used for direct commit processing.
                pub(crate) db: std::sync::Arc<dyn TransactionContext>,
                /// Relation transactions for each defined relation
                $( pub(crate) $field: RelationTransaction<$domain, $codomain, define_relations!(@provider_type $provider, $domain, $codomain), TransactionRelations>, )*
                /// Array of sequence counters for object ID generation
                pub(crate) sequences: Arc<crate::engine::moor_db::SequenceState>,
                /// Local fork of the verb resolution cache
                pub(crate) verb_resolution_cache: crate::engine::moor_db::LazyCacheFork<VerbResolutionCache>,
                /// Local fork of the property resolution cache
                pub(crate) prop_resolution_cache: crate::engine::moor_db::LazyCacheFork<PropResolutionCache>,
                /// Local fork of the ancestry cache
                pub(crate) ancestry_cache: crate::engine::moor_db::LazyCacheFork<AncestryCache>,
                /// Per-transaction memo state for property permission lookups.
                pub(crate) prop_perm_memo: crate::engine::ws_transaction::PropertyPermMemo,
            }

            /// A mutation view cannot perform cached resolution while its caches are borrowed.
            pub(crate) struct WorldStateEdit<'a> {
                // Generate the whole relation view, including relations without cached readers.
                $( #[allow(dead_code)] pub(crate) $field: &'a mut RelationTransaction<$domain, $codomain, define_relations!(@provider_type $provider, $domain, $codomain), TransactionRelations>, )*
                _invalidation: crate::engine::ws_transaction::edit::EditInvalidation<'a>,
            }

            impl WorldStateTransaction {
                pub(crate) fn has_mutations(&self) -> bool {
                    false $( || self.$field.has_mutations() )*
                }

                pub(crate) fn edit(&mut self, scope: crate::engine::ws_transaction::edit::EditScope) -> WorldStateEdit<'_> {
                    use crate::engine::ws_transaction::edit::EditScope;
                    if matches!(&scope, EditScope::Verbs(_) | EditScope::Remove { .. } | EditScope::Renumber { .. }) {
                        self.verb_program_revision = self.verb_program_revision.checked_add(1)
                            .expect("verb program revision exhausted");
                    }
                    WorldStateEdit {
                        $( $field: &mut self.$field, )*
                        _invalidation: crate::engine::ws_transaction::edit::EditInvalidation::new(
                            scope,
                            self.verb_resolution_cache.get_mut(),
                            self.prop_resolution_cache.get_mut(),
                            self.ancestry_cache.get_mut(),
                            &mut self.prop_perm_memo,
                        ),
                    }
                }

                /// Extract working sets from all relation transactions.
                ///
                /// This method collects the working sets from all relation transactions
                /// and packages them into a WorkingSets struct for commit processing.
                ///
                /// # Errors
                /// Returns an error if any relation transaction fails to produce a working set.
                pub(crate) fn into_working_sets(self) -> Result<Box<WorkingSets>, moor_common::model::WorldStateError> {
                    let has_mutations = self.has_mutations();
                    $(
                        let $field = self.$field.working_set()?;
                    )*

                    // Build bloom filter from all written keys across all relations.
                    let mut tx_bloom = crate::tx::CommitBloom::new();
                    $(
                        for key in $field.tuples_ref().keys() {
                            tx_bloom.insert(key);
                        }
                    )*

                    let ws = Box::new(WorkingSets {
                        owner_change_reads: self.owner_change_reads,
                        inherited_policy_reads: self.inherited_policy_reads,
                        tx: self.tx,
                        $( $field, )*
                        verb_resolution_cache: self.verb_resolution_cache.into_inner(),
                        prop_resolution_cache: self.prop_resolution_cache.into_inner(),
                        ancestry_cache: self.ancestry_cache.into_inner(),
                        has_mutations,
                        tx_bloom,
                    });

                    Ok(ws)
                }
            }

            impl WorldStateSnapshot {
                /// Look up `(relation, key_bytes)` in this immutable snapshot and return its
                /// encoded `(value, timestamp)` bytes for the backing store, or `None` if absent.
                pub(crate) fn encode_entry_for_store(
                    &self,
                    relation: DatabaseRelation,
                    key_bytes: &[u8],
                    encoder: &mut crate::provider::batch_writer::BatchEncoder,
                ) -> Result<Option<byteview::ByteView>, String> {
                    use crate::provider::codec::{EncodeValue, ValueCodec};
                    use crate::tx::EncodeFor;
                    use byteview::ByteView;

                    match relation {
                        $(
                            DatabaseRelation::[<$field:camel>] => {
                                let domain: $domain = ValueCodec
                                    .decode(ByteView::from(key_bytes))
                                    .map_err(|e| format!("failed to decode key for {}: {e}", relation.as_str()))?;
                                match self.$field.index_lookup(&domain) {
                                    Some(entry) => {
                                        let encoded = EncodeValue::encode_value(
                                            &ValueCodec,
                                            &entry.value,
                                            entry.ts,
                                            encoder,
                                        )
                                        .map_err(|e| format!("failed to encode value for {}: {e}", relation.as_str()))?;
                                        Ok(Some(encoded))
                                    }
                                    None => Ok(None),
                                }
                            }
                        )*
                    }
                }
            }

            impl RelationWorkingSets {
                /// Classify `object_propvalues` list appends once for WAL admission and cache the
                /// result so WAL encoding reuses the same validated classification without walking
                /// full lists twice.
                pub(crate) fn prepare_wal_admission_bytes(&mut self) -> u64 {
                    if !self.object_propvalues.is_empty() && self.prepared_wal_propvalues.is_none() {
                        self.prepared_wal_propvalues = Some(
                            crate::provider::property_value_store::prepare_property_value_working_set_for_wal(
                                &self.object_propvalues,
                            ),
                        );
                    }
                    self.estimated_wal_bytes()
                }

                /// Fast upper-bound byte estimate of this commit's WAL payload, used for
                /// pre-publication byte-bounded admission and `u32::MAX` payload size checks.
                pub(crate) fn estimated_wal_bytes(&self) -> u64 {
                    let mut total = 64u64; // commit header + sequence framing
                    $(
                        if !self.$field.is_empty() {
                            total = total.saturating_add(define_relations!(@estimate_ws_bytes $field, self));
                        }
                    )*
                    total
                }

                /// Encode published working sets into store-neutral WAL operations, reusing any
                /// pre-classified `object_propvalues` list appends from WAL admission.
                pub(crate) fn into_wal_ops(
                    mut self,
                ) -> Result<Vec<crate::provider::wal::codec::WalEncodedOp>, crate::tx::Error> {
                    let mut out = Vec::new();
                    let mut prepared_propvalues = self.prepared_wal_propvalues.take();
                    $(
                        if !self.$field.is_empty() {
                            define_relations!(@wal_encode_ws $field, DatabaseRelation::[<$field:camel>], self.$field, prepared_propvalues, out)?;
                        }
                    )*
                    Ok(out)
                }

                #[cfg(test)]
                pub(crate) fn for_object_name_test(
                    oid: moor_var::Obj,
                    name: crate::StringHolder,
                    ts: crate::tx::Timestamp,
                ) -> Self {
                    let mut ws = Self {
                        owner_change_reads: std::collections::HashSet::new(),
                        inherited_policy_reads: std::collections::HashSet::new(),
                        prepared_wal_propvalues: None,
                        $(
                            $field: WorkingSet::new(
                                Default::default(),
                                define_relations!(@empty_index_for_test $arrow, $domain, $codomain),
                            ),
                        )*
                    };
                    let mut tuples = crate::tx::WorkingSetTuples::default();
                    tuples.insert(
                        oid,
                        crate::tx::Op {
                            read_ts: ts,
                            write_ts: ts,
                            operation: crate::tx::OpType::Insert(name),
                            guaranteed_unique: false,
                        },
                    );
                    ws.object_name = WorkingSet::new(
                        tuples,
                        Box::new(crate::tx::HashRelationIndex::<moor_var::Obj, crate::StringHolder>::new()),
                    );
                    ws
                }
            }

            #[cfg(test)]
            impl WorldStateSnapshot {
                pub(crate) fn for_object_names_test(
                    version: u64,
                    ts: crate::tx::Timestamp,
                    names: &[(moor_var::Obj, crate::StringHolder)],
                ) -> Self {
                    $(
                        let mut [<$field _idx>]: Box<dyn crate::tx::RelationIndex<$domain, $codomain>> =
                            define_relations!(@empty_index_for_test $arrow, $domain, $codomain);
                        [<$field _idx>].set_provider_fully_loaded(true);
                    )*
                    for (oid, name) in names {
                        object_name_idx.insert_entry(ts, *oid, name.clone());
                    }
                    Self {
                        version,
                        committed_ts: ts,
                        caches: std::sync::Arc::new(Caches::new()),
                        $( $field: std::sync::Arc::from([<$field _idx>]), )*
                        commit_bloom: None,
                        bloom_since_version: version,
                    }
                }
            }

            /// Sequence constant for maximum object ID tracking.
            ///
            /// This constant identifies the sequence used to track the highest object ID
            /// that has been allocated, used for generating new unique object IDs.
            pub const SEQUENCE_MAX_OBJECT: usize = 0;
        }
    };

    // Only property values can opt out of write-conflict rejection.
    (@check_relation object_propvalues, $checker:ident, $ws:ident) => {{
        let flags = &$ws.object_propflags;
        $checker.check_with_resolver(&mut $ws.object_propvalues, |conflict: &$crate::tx::PotentialConflict<crate::model::PropertyKey, moor_var::Var>| {
            if property_can_clobber(flags, &conflict.domain) {
                Ok($crate::tx::Resolution::Accept)
            } else {
                Err($crate::tx::Error::Conflict(conflict.info.clone()))
            }
        })
    }};
    (@check_relation $field:ident, $checker:ident, $ws:ident) => {
        $checker.check(&mut $ws.$field)
    };
    (@can_clobber object_propvalues, $ws:ident, $key:ident) => {
        property_can_clobber(&$ws.object_propflags, $key)
    };
    (@can_clobber $field:ident, $ws:ident, $key:ident) => { false };

    // Helper rule to create a relation based on arrow type
    (@create_relation =>, $field:ident, $provider:ident) => {
        Relation::new(Symbol::mk(stringify!($field)), Arc::new($provider))
    };

    (@create_relation ==, $field:ident, $provider:ident) => {
        Relation::new_with_secondary(
            Symbol::mk(stringify!($field)),
            Arc::new($provider)
        )
    };
    (@empty_index_for_test =>, $domain:ty, $codomain:ty) => {
        Box::new(crate::tx::HashRelationIndex::<$domain, $codomain>::new())
    };
    (@empty_index_for_test ==, $domain:ty, $codomain:ty) => {
        Box::new(crate::tx::SecondaryIndexRelation::<$domain, $codomain>::new())
    };

    // Fast byte size estimates for WAL byte-bounded admission (before publication).
    (@estimate_ws_bytes object_propvalues, $self_ws:expr) => {{
        if let Some(ref prepared) = $self_ws.prepared_wal_propvalues {
            prepared.estimated_bytes
        } else {
            crate::provider::property_value_store::prepare_property_value_working_set_for_wal(
                &$self_ws.object_propvalues,
            )
            .estimated_bytes
        }
    }};
    (@estimate_ws_bytes entity_metadata, $self_ws:expr) => {{
        use crate::tx::OpType;
        use moor_var::ByteSized;
        let mut bytes = 0u64;
        for op in $self_ws.entity_metadata.tuples_ref().values() {
            bytes = bytes.saturating_add(64);
            if let OpType::Insert(v) | OpType::Update(v) = &op.operation {
                bytes = bytes.saturating_add(v.size_bytes() as u64);
            }
        }
        bytes
    }};
    (@estimate_ws_bytes object_last_move, $self_ws:expr) => {{
        use crate::tx::OpType;
        use moor_var::ByteSized;
        let mut bytes = 0u64;
        for op in $self_ws.object_last_move.tuples_ref().values() {
            bytes = bytes.saturating_add(40);
            if let OpType::Insert(v) | OpType::Update(v) = &op.operation {
                bytes = bytes.saturating_add(v.size_bytes() as u64);
            }
        }
        bytes
    }};
    (@estimate_ws_bytes object_name, $self_ws:expr) => {{
        use crate::tx::OpType;
        let mut bytes = 0u64;
        for op in $self_ws.object_name.tuples_ref().values() {
            bytes = bytes.saturating_add(32);
            if let OpType::Insert(v) | OpType::Update(v) = &op.operation {
                bytes = bytes.saturating_add(v.0.len() as u64);
            }
        }
        bytes
    }};
    (@estimate_ws_bytes $field:ident, $self_ws:expr) => {{
        ($self_ws.$field.len() as u64).saturating_mul(256)
    }};

    // WAL working-set encoding: property values classify list appends as suffix-only records.
    (@wal_encode_ws object_propvalues, $_rel:expr, $ws:expr, $prepared_opt:ident, $out:ident) => {{
        use crate::provider::codec::ValueCodec;
        use crate::provider::property_value_store::{
            PreparedPropertyValueMutation, prepare_property_value_working_set,
        };
        use crate::provider::wal::codec::{WalEncodedOp, WalOpKind};
        use crate::tx::EncodeFor;
        use byteview::ByteView;
        use moor_var::Var;

        let prepared = match $prepared_opt.take() {
            Some(preclassified) => preclassified.into_ops_and_record_stats(),
            None => prepare_property_value_working_set($ws),
        };
        for op in prepared {
            let key = ValueCodec.encode(&op.property)?;
            match op.mutation {
                PreparedPropertyValueMutation::Replace { value } => {
                    let val = ValueCodec.encode(&value)?;
                    $out.push(WalEncodedOp {
                        relation: DatabaseRelation::ObjectPropvalues,
                        kind: WalOpKind::Put,
                        key,
                        value: val,
                    });
                }
                PreparedPropertyValueMutation::AppendList { suffix, .. } => {
                    let val = ValueCodec.encode(&Var::from(suffix))?;
                    $out.push(WalEncodedOp {
                        relation: DatabaseRelation::ObjectPropvalues,
                        kind: WalOpKind::AppendListSuffix,
                        key,
                        value: val,
                    });
                }
                PreparedPropertyValueMutation::Delete => {
                    $out.push(WalEncodedOp {
                        relation: DatabaseRelation::ObjectPropvalues,
                        kind: WalOpKind::Delete,
                        key,
                        value: ByteView::new(b""),
                    });
                }
            }
        }
        Ok::<(), crate::tx::Error>(())
    }};
    (@wal_encode_ws $field:ident, $rel:expr, $ws:expr, $_prepared_opt:ident, $out:ident) => {{
        use crate::provider::codec::ValueCodec;
        use crate::provider::wal::codec::{WalEncodedOp, WalOpKind};
        use crate::tx::{EncodeFor, OpType};
        use byteview::ByteView;

        let (ops, _) = $ws.into_parts();
        for (domain, op) in ops {
            let key = ValueCodec.encode(&domain)?;
            match op.operation {
                OpType::Insert(val) | OpType::Update(val) => {
                    let value = ValueCodec.encode(&val)?;
                    $out.push(WalEncodedOp {
                        relation: $rel,
                        kind: WalOpKind::Put,
                        key,
                        value,
                    });
                }
                OpType::Delete => {
                    $out.push(WalEncodedOp {
                        relation: $rel,
                        kind: WalOpKind::Delete,
                        key,
                        value: ByteView::new(b""),
                    });
                }
            }
        }
        Ok::<(), crate::tx::Error>(())
    }};

    // WAL replay for AppendListSuffix: only valid on object_propvalues.
    (@wal_replay_append object_propvalues, $index:ident, $ts:ident, $domain:ident, $val_bytes:expr) => {{
        use crate::provider::codec::ValueCodec;
        use crate::tx::EncodeFor;
        use moor_var::Var;

        let suffix_var: Var = ValueCodec
            .decode($val_bytes)
            .map_err(|e| format!("WAL replay suffix decode: {e}"))?;
        let Some(suffix_list) = suffix_var.as_list() else {
            return Err("WAL AppendListSuffix payload is not a List".to_string());
        };
        if suffix_list.is_empty() {
            return Err("WAL AppendListSuffix payload is empty".to_string());
        }
        let Some(existing) = $index.index_lookup(&$domain) else {
            return Err(format!("WAL AppendListSuffix target {:?} missing during recovery", $domain));
        };
        let Some(existing_list) = existing.value.as_list() else {
            return Err(format!("WAL AppendListSuffix target {:?} is not a List", $domain));
        };
        let appended = existing_list
            .clone()
            .append_owned(&suffix_var)
            .map_err(|e| format!("WAL replay list append failed: {e:?}"))?
            .with_cleared_hint();
        $index.insert_entry($ts, $domain, appended);
        Ok::<(), String>(())
    }};
    (@wal_replay_append $field:ident, $index:ident, $ts:ident, $domain:ident, $val_bytes:expr) => {{
        Err::<(), String>(format!(
            "WAL AppendListSuffix is unsupported on relation {}",
            stringify!($field)
        ))
    }};
}

// Re-export the macro for use in other modules
pub(crate) use define_relations;

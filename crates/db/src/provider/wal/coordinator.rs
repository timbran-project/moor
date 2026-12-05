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

//! Write-ahead log + lazy backing-store applier coordinator.
//!
//! Three-stage threaded pipeline (no async):
//! 1. **Encoder pool**: encodes `RelationWorkingSets` + sequence updates into store-neutral
//!    WAL payloads (`wal_codec`) and extracts key-only `ChangedKey` vectors.
//! 2. **WAL writer thread**: reorders out-of-order commits by publication version, drains
//!    everything ready in one contiguous write + `fdatasync`, immediately loops to sync any
//!    commits that arrived during the sync (continuous drain-and-sync, no timer gap), and
//!    deletes old segments when notified `TrimBelow(V)` by the applier.
//! 3. **Applier thread**: wakes on timer, unapplied WAL byte/key thresholds, compaction, or
//!    shutdown; takes one `Arc<WorldStateSnapshot>` at `V`, waits until `wal_durable_version >= V`,
//!    deduplicates changed keys across `(store_applied_version, V]`, applies their current values
//!    durably to `BackingStore`, drops the snapshot, and trims the WAL below `V`.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use ahash::AHashSet;
use flume::{Receiver, Sender};
use moor_common::{
    model::{WorldStateCountOp, WorldStateTimerOp},
    threading::spawn_efficient,
    util::Instant,
};
use moor_wal::{Wal, WalFs};
use parking_lot::{Condvar, Mutex};
use tracing::{error, info, warn};

use crate::{
    DEFAULT_COMMIT_QUEUE_TIMEOUT, DEFAULT_COMMIT_QUEUE_WARN, WalCommitAck, WalConfig,
    api::world_state::db_counters,
    engine::moor_db::{RelationWorkingSets, SEQUENCE_COUNT, WorldStateSnapshot},
    provider::{
        batch_writer::{
            BatchEncoder, CommitAdmission, CommitAdmissionError, CommitAdmissionGate,
            CommitAdmissionPolicy, ENCODE_QUEUE_CAPACITY,
        },
        wal::{
            backing_store::{BackingApplyTx, BackingStore},
            codec::{ChangedKey, encode_wal_commit},
        },
    },
    tx::Timestamp,
};

const MAX_WAL_ENCODER_THREADS: usize = 8;
const WAL_WRITER_CHANNEL_CAPACITY: usize = 256;
const MAX_APPLY_RETRIES: usize = 3;
const APPLY_RETRY_BACKOFFS_MS: [u64; MAX_APPLY_RETRIES] = [50, 150, 300];

fn early_wake_bytes(config: &WalConfig) -> u64 {
    let half_max = (config.max_unapplied_wal_bytes / 2).max(1);
    if config.apply_wal_bytes == 0 {
        half_max
    } else {
        config.apply_wal_bytes.min(half_max)
    }
}

/// Source of published in-memory snapshots for the lazy applier.
pub(crate) trait SnapshotRootSource: Send + Sync + 'static {
    fn load_root(&self) -> Arc<WorldStateSnapshot>;
}

/// Dirty metadata retained per version between lazy backing-store applies (keys only, no values).
pub(crate) struct DirtyVersion {
    pub keys: Vec<ChangedKey>,
    pub sequences: Vec<(u8, i64)>,
    pub wal_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WalApplyMetrics {
    pub apply_cycles: u64,
    pub last_apply_duration: Duration,
    pub max_apply_duration: Duration,
    pub last_apply_keys: u64,
    pub last_apply_bytes: u64,
    pub total_apply_keys: u64,
    pub total_apply_bytes: u64,
    pub unapplied_bytes: u64,
}

#[derive(Default)]
struct WalBacklog {
    pending_commits: AtomicUsize,
    pending_bytes: AtomicU64,
    wal_disk_bytes: AtomicU64,
    wal_durable_version: AtomicU64,
    store_applied_version: AtomicU64,
    apply_cycles: AtomicU64,
    last_apply_duration_us: AtomicU64,
    max_apply_duration_us: AtomicU64,
    last_apply_keys: AtomicU64,
    last_apply_bytes: AtomicU64,
    total_apply_keys: AtomicU64,
    total_apply_bytes: AtomicU64,
}

impl WalBacklog {
    fn acquire(self: &Arc<Self>) -> WalPendingTicket {
        self.pending_commits.fetch_add(1, Ordering::Relaxed);
        WalPendingTicket {
            backlog: Arc::clone(self),
            encoded_bytes: 0,
        }
    }

    fn snapshot(&self) -> (usize, u64) {
        (
            self.pending_commits.load(Ordering::Relaxed),
            self.pending_bytes.load(Ordering::Relaxed),
        )
    }
}

struct WalPendingTicket {
    backlog: Arc<WalBacklog>,
    encoded_bytes: u64,
}

impl WalPendingTicket {
    fn record_bytes(&mut self, bytes: u64) {
        self.encoded_bytes = self.encoded_bytes.saturating_add(bytes);
        self.backlog
            .pending_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }
}

impl Drop for WalPendingTicket {
    fn drop(&mut self) {
        self.backlog.pending_commits.fetch_sub(1, Ordering::Relaxed);
        if self.encoded_bytes > 0 {
            self.backlog
                .pending_bytes
                .fetch_sub(self.encoded_bytes, Ordering::Relaxed);
        }
    }
}

struct ApplyState {
    wal_durable_version: u64,
    store_applied_version: u64,
    dirty_log: BTreeMap<u64, DirtyVersion>,
    current_sequences: [i64; SEQUENCE_COUNT],
    unapplied_wal_bytes: u64,
    in_flight_wal_bytes: u64,
    unapplied_dirty_keys: usize,
    fatal_error: Option<String>,
}

/// RAII byte-budget reservation held from `admit_commit` until WAL durability.
///
/// Dropping before WAL sync refunds `in_flight_wal_bytes` and wakes blocked committers.
/// On WAL sync, `release_under_lock` atomically transfers accounting into `unapplied_wal_bytes`.
pub(crate) struct WalByteReservation {
    bytes: u64,
    apply_state: Arc<(Mutex<ApplyState>, Condvar)>,
}

impl WalByteReservation {
    fn release_under_lock(mut self, st: &mut ApplyState) {
        if self.bytes > 0 {
            st.in_flight_wal_bytes = st.in_flight_wal_bytes.saturating_sub(self.bytes);
            self.bytes = 0;
        }
    }
}

impl Drop for WalByteReservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let (lock, cvar) = &*self.apply_state;
            let mut st = lock.lock();
            st.in_flight_wal_bytes = st.in_flight_wal_bytes.saturating_sub(self.bytes);
            self.bytes = 0;
            cvar.notify_all();
        }
    }
}

enum WalEncoderMsg {
    Commit {
        version: u64,
        timestamp: Timestamp,
        working_sets: Box<RelationWorkingSets>,
        sequences: Vec<(u8, i64)>,
        admission: CommitAdmission,
        ticket: WalPendingTicket,
    },
    Stop,
}

struct EncodedWalCommit {
    version: u64,
    payload: Vec<u8>,
    changed_keys: Vec<ChangedKey>,
    sequences: Vec<(u8, i64)>,
    wal_reservation: Option<WalByteReservation>,
    _ticket: WalPendingTicket,
}

struct PendingSyncCommit {
    version: u64,
    changed_keys: Vec<ChangedKey>,
    sequences: Vec<(u8, i64)>,
    wal_bytes: u64,
    reservation: Option<WalByteReservation>,
    _ticket: WalPendingTicket,
}

enum WalWriterMsg {
    Commit(Result<EncodedWalCommit, (u64, String)>),
    WaitDurable {
        through_version: u64,
        reply: oneshot::Sender<Result<(), String>>,
    },
    TrimBelow(u64),
    Stop,
}

enum ApplierMsg {
    Wake,
    Compact {
        reply: oneshot::Sender<Result<(u64, u64), String>>,
    },
    Stop {
        through_version: u64,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

struct WorkerHandles {
    encoders: Vec<JoinHandle<()>>,
    wal_writer: Option<JoinHandle<()>>,
    applier: Option<JoinHandle<()>>,
}

/// Persistence coordinator pairing `moor-wal` with a lazily applied [`BackingStore`].
pub(crate) struct WalCoordinator {
    encoder_sender: Sender<WalEncoderMsg>,
    wal_sender: Sender<WalWriterMsg>,
    applier_sender: Sender<ApplierMsg>,
    apply_state: Arc<(Mutex<ApplyState>, Condvar)>,
    admission: Arc<CommitAdmissionGate>,
    backlog: Arc<WalBacklog>,
    config: WalConfig,
    workers: Mutex<Option<WorkerHandles>>,
}

impl WalCoordinator {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start<FS: WalFs, S: BackingStore>(
        wal: Wal<FS>,
        store: S,
        root_source: Arc<dyn SnapshotRootSource>,
        store_applied_version: u64,
        initial_sequences: [i64; SEQUENCE_COUNT],
        recovered_dirty: Vec<(u64, DirtyVersion)>,
        config: WalConfig,
    ) -> Self {
        let recovered_wal_version = wal.last_version();
        let initial_wal_bytes = wal.total_bytes();

        let backlog = Arc::new(WalBacklog {
            wal_disk_bytes: AtomicU64::new(initial_wal_bytes),
            wal_durable_version: AtomicU64::new(recovered_wal_version),
            store_applied_version: AtomicU64::new(store_applied_version),
            ..WalBacklog::default()
        });

        let mut dirty_log = BTreeMap::new();
        let mut unapplied_wal_bytes = 0u64;
        let mut unapplied_dirty_keys = 0usize;
        for (v, dv) in recovered_dirty {
            unapplied_wal_bytes = unapplied_wal_bytes.saturating_add(dv.wal_bytes);
            unapplied_dirty_keys = unapplied_dirty_keys.saturating_add(dv.keys.len());
            dirty_log.insert(v, dv);
        }

        let apply_state = Arc::new((
            Mutex::new(ApplyState {
                wal_durable_version: recovered_wal_version,
                store_applied_version,
                dirty_log,
                current_sequences: initial_sequences,
                unapplied_wal_bytes,
                in_flight_wal_bytes: 0,
                unapplied_dirty_keys,
                fatal_error: None,
            }),
            Condvar::new(),
        ));

        let (encoder_sender, encoder_receiver) =
            flume::bounded::<WalEncoderMsg>(ENCODE_QUEUE_CAPACITY);
        let (wal_sender, wal_receiver) =
            flume::bounded::<WalWriterMsg>(WAL_WRITER_CHANNEL_CAPACITY);
        let (applier_sender, applier_receiver) = flume::bounded::<ApplierMsg>(16);

        let admission = Arc::new(CommitAdmissionGate::new(
            ENCODE_QUEUE_CAPACITY,
            CommitAdmissionPolicy {
                warn_after: DEFAULT_COMMIT_QUEUE_WARN,
                timeout: DEFAULT_COMMIT_QUEUE_TIMEOUT,
            },
        ));

        let wal_apply_state = Arc::clone(&apply_state);
        let wal_backlog = Arc::clone(&backlog);
        let wal_applier_tx = applier_sender.clone();
        let wal_cfg = config.clone();
        let wal_handle = spawn_efficient("moor-wal-writer", move || {
            Self::wal_writer_loop(
                wal,
                wal_receiver,
                wal_apply_state,
                wal_backlog,
                wal_applier_tx,
                wal_cfg,
            );
        })
        .expect("failed to spawn WAL writer thread");

        let app_apply_state = Arc::clone(&apply_state);
        let app_backlog = Arc::clone(&backlog);
        let app_wal_tx = wal_sender.clone();
        let app_cfg = config.clone();
        let applier_handle = spawn_efficient("moor-wal-applier", move || {
            Self::applier_loop(
                store,
                root_source,
                applier_receiver,
                app_apply_state,
                app_backlog,
                app_wal_tx,
                app_cfg,
            );
        })
        .expect("failed to spawn WAL applier thread");

        let encoder_count = std::thread::available_parallelism()
            .map(|c| c.get().div_ceil(8).clamp(1, MAX_WAL_ENCODER_THREADS))
            .unwrap_or(1);
        let mut encoders = Vec::with_capacity(encoder_count);
        for index in 0..encoder_count {
            let rx = encoder_receiver.clone();
            let tx = wal_sender.clone();
            let handle =
                moor_common::threading::spawn_perf(format!("moor-wal-enc-{index}"), move || {
                    Self::encoder_loop(rx, tx);
                })
                .expect("failed to spawn WAL encoder thread");
            encoders.push(handle);
        }

        // If recovery replayed unapplied commits above store_applied_version, nudge the applier.
        if recovered_wal_version > store_applied_version {
            let _ = applier_sender.try_send(ApplierMsg::Wake);
        }

        Self {
            encoder_sender,
            wal_sender,
            applier_sender,
            apply_state,
            admission,
            backlog,
            config,
            workers: Mutex::new(Some(WorkerHandles {
                encoders,
                wal_writer: Some(wal_handle),
                applier: Some(applier_handle),
            })),
        }
    }

    pub(crate) fn admit_commit(
        &self,
        transaction: Timestamp,
        estimated_bytes: u64,
    ) -> Result<CommitAdmission, CommitAdmissionError> {
        let max_record_bytes = moor_wal::format::MAX_RECORD_PAYLOAD_BYTES as u64;
        if estimated_bytes > max_record_bytes {
            return Err(CommitAdmissionError::TooLarge {
                bytes: estimated_bytes,
                max_bytes: max_record_bytes,
            });
        }
        let reservation = self.wait_for_unapplied_budget(transaction, estimated_bytes)?;
        let mut permit = self.admission.acquire(transaction)?;
        if self.apply_state.0.lock().fatal_error.is_some() {
            return Err(CommitAdmissionError::Unavailable);
        }
        permit.set_wal_reservation(reservation);
        Ok(permit)
    }

    fn wait_for_unapplied_budget(
        &self,
        transaction: Timestamp,
        estimated_bytes: u64,
    ) -> Result<WalByteReservation, CommitAdmissionError> {
        let limit = self.config.max_unapplied_wal_bytes;
        let can_admit = |st: &ApplyState| -> bool {
            let used = st
                .unapplied_wal_bytes
                .saturating_add(st.in_flight_wal_bytes);
            // Always allow a single commit through an idle pipeline so large imports exceeding
            // `max_unapplied_wal_bytes` still make forward progress instead of deadlocking.
            used == 0 || (used < limit && used.saturating_add(estimated_bytes) <= limit)
        };

        let (lock, cvar) = &*self.apply_state;
        let mut st = lock.lock();
        if st.fatal_error.is_some() {
            return Err(CommitAdmissionError::Unavailable);
        }
        if can_admit(&st) {
            st.in_flight_wal_bytes = st.in_flight_wal_bytes.saturating_add(estimated_bytes);
            return Ok(WalByteReservation {
                bytes: estimated_bytes,
                apply_state: Arc::clone(&self.apply_state),
            });
        }

        // Unapplied + in-flight WAL bytes hit the ceiling: wake the applier immediately and apply
        // backpressure through the same overload counters and timeout policy as the commit queue.
        let _ = self.applier_sender.try_send(ApplierMsg::Wake);
        db_counters()
            .counters
            .inc(WorldStateCountOp::BatchWriterBackpressure);
        let started_at = Instant::now();
        let mut warned = false;

        loop {
            if st.fatal_error.is_some() {
                db_counters().timers_rare.record_elapsed(
                    WorldStateTimerOp::BatchWriterBackpressureBlock,
                    started_at.elapsed(),
                );
                return Err(CommitAdmissionError::Unavailable);
            }
            if can_admit(&st) {
                st.in_flight_wal_bytes = st.in_flight_wal_bytes.saturating_add(estimated_bytes);
                db_counters().timers_rare.record_elapsed(
                    WorldStateTimerOp::BatchWriterBackpressureBlock,
                    started_at.elapsed(),
                );
                return Ok(WalByteReservation {
                    bytes: estimated_bytes,
                    apply_state: Arc::clone(&self.apply_state),
                });
            }

            let policy = self.admission.policy();
            let waited = started_at.elapsed();
            if waited >= policy.timeout {
                if !warned {
                    warn!(
                        transaction = transaction.0,
                        ?waited,
                        estimated_bytes,
                        in_flight_wal_bytes = st.in_flight_wal_bytes,
                        unapplied_wal_bytes = st.unapplied_wal_bytes,
                        max_unapplied_wal_bytes = limit,
                        "WAL unapplied + in-flight bytes remain at backpressure limit"
                    );
                }
                db_counters()
                    .counters
                    .inc(WorldStateCountOp::CommitQueueTimeout);
                db_counters()
                    .timers_rare
                    .record_elapsed(WorldStateTimerOp::BatchWriterBackpressureBlock, waited);
                return Err(CommitAdmissionError::Timeout { waited });
            }

            if !warned && waited >= policy.warn_after {
                warn!(
                    transaction = transaction.0,
                    ?waited,
                    estimated_bytes,
                    in_flight_wal_bytes = st.in_flight_wal_bytes,
                    unapplied_wal_bytes = st.unapplied_wal_bytes,
                    max_unapplied_wal_bytes = limit,
                    "WAL unapplied + in-flight bytes remain at backpressure limit"
                );
                warned = true;
            }

            let until_warning = if warned {
                Duration::MAX
            } else {
                policy.warn_after.saturating_sub(waited)
            };
            let until_timeout = policy.timeout.saturating_sub(waited);
            let wait_for = until_warning
                .min(until_timeout)
                .max(Duration::from_millis(1));
            let _ = self.applier_sender.try_send(ApplierMsg::Wake);
            cvar.wait_for(&mut st, wait_for);
        }
    }

    pub(crate) fn set_commit_queue_policy(&self, warn_after: Duration, timeout: Duration) {
        self.admission.set_policy(warn_after, timeout);
    }

    pub(crate) fn write(
        &self,
        version: u64,
        timestamp: Timestamp,
        working_sets: RelationWorkingSets,
        sequences: Vec<(u8, i64)>,
        admission: CommitAdmission,
    ) -> Result<(), String> {
        if let Some(err) = self.apply_state.0.lock().fatal_error.clone() {
            return Err(err);
        }
        let ticket = self.backlog.acquire();
        if let Err(err) = self.encoder_sender.try_send(WalEncoderMsg::Commit {
            version,
            timestamp,
            working_sets: Box::new(working_sets),
            sequences,
            admission,
            ticket,
        }) {
            let detail = match err {
                flume::TrySendError::Full(_) => {
                    format!(
                        "WAL encoder queue full after admission was reserved for version {version}"
                    )
                }
                flume::TrySendError::Disconnected(_) => {
                    format!("WAL encoder channel disconnected while enqueuing version {version}")
                }
            };
            // Mark storage fatal immediately so the WAL writer, wait_durable, and stop()
            // never block forever waiting for a missing version in the sequence.
            Self::mark_apply_fatal(detail.clone(), &self.apply_state);
            return Err(detail);
        }

        if self.config.commit_ack == WalCommitAck::Durable {
            self.wait_durable(version)?;
        }
        Ok(())
    }

    pub(crate) fn wait_durable(&self, through_version: u64) -> Result<(), String> {
        if let Some(err) = self.apply_state.0.lock().fatal_error.clone() {
            return Err(err);
        }
        if self.backlog.wal_durable_version.load(Ordering::Acquire) >= through_version {
            return Ok(());
        }
        let (reply, rx) = oneshot::channel();
        self.wal_sender
            .send(WalWriterMsg::WaitDurable {
                through_version,
                reply,
            })
            .map_err(|_| "WAL writer channel disconnected".to_string())?;
        rx.recv()
            .map_err(|e| format!("failed waiting for WAL durability at {through_version}: {e}"))?
    }

    pub(crate) fn compact(&self) -> Result<(u64, u64), String> {
        if let Some(err) = self.apply_state.0.lock().fatal_error.clone() {
            return Err(err);
        }
        let (reply, rx) = oneshot::channel();
        self.applier_sender
            .send(ApplierMsg::Compact { reply })
            .map_err(|_| "WAL applier channel disconnected".to_string())?;
        rx.recv()
            .map_err(|e| format!("WAL applier failed to reply to compact: {e}"))?
    }

    #[cfg(test)]
    pub(crate) fn force_fatal_for_test(&self, detail: &str) {
        Self::mark_apply_fatal(detail.to_string(), &self.apply_state);
    }

    #[cfg(test)]
    pub(crate) fn fatal_error(&self) -> Option<String> {
        self.apply_state.0.lock().fatal_error.clone()
    }

    #[cfg(test)]
    pub(crate) fn store_applied_version(&self) -> u64 {
        self.backlog.store_applied_version.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn unapplied_wal_bytes(&self) -> u64 {
        self.apply_state.0.lock().unapplied_wal_bytes
    }

    #[cfg(test)]
    pub(crate) fn in_flight_wal_bytes(&self) -> u64 {
        self.apply_state.0.lock().in_flight_wal_bytes
    }

    pub(crate) fn apply_metrics(&self) -> WalApplyMetrics {
        WalApplyMetrics {
            apply_cycles: self.backlog.apply_cycles.load(Ordering::Relaxed),
            last_apply_duration: Duration::from_micros(
                self.backlog.last_apply_duration_us.load(Ordering::Relaxed),
            ),
            max_apply_duration: Duration::from_micros(
                self.backlog.max_apply_duration_us.load(Ordering::Relaxed),
            ),
            last_apply_keys: self.backlog.last_apply_keys.load(Ordering::Relaxed),
            last_apply_bytes: self.backlog.last_apply_bytes.load(Ordering::Relaxed),
            total_apply_keys: self.backlog.total_apply_keys.load(Ordering::Relaxed),
            total_apply_bytes: self.backlog.total_apply_bytes.load(Ordering::Relaxed),
            unapplied_bytes: self.apply_state.0.lock().unapplied_wal_bytes,
        }
    }

    pub(crate) fn backlog_stats(&self) -> (usize, u64) {
        self.backlog.snapshot()
    }

    pub(crate) fn wal_disk_bytes(&self) -> u64 {
        self.backlog.wal_disk_bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn wal_durable_version(&self) -> u64 {
        self.backlog.wal_durable_version.load(Ordering::Acquire)
    }

    pub(crate) fn stop(&self, published_version: u64) -> Result<(), String> {
        let Some(mut handles) = self.workers.lock().take() else {
            return Ok(());
        };

        // 1. Stop and join encoder threads so all submitted commits reach the WAL channel.
        for _ in 0..handles.encoders.len() {
            let _ = self.encoder_sender.send(WalEncoderMsg::Stop);
        }
        for h in handles.encoders.drain(..) {
            let _ = h.join();
        }

        // 2. Ensure WAL is synced through `published_version`.
        let mut first_err: Option<String> = None;
        if published_version > 0
            && let Err(err) = self.wait_durable(published_version)
        {
            first_err = Some(err);
        }

        // 3. Ask applier to flush a final apply through `published_version` and exit.
        let (app_reply, app_rx) = oneshot::channel();
        if self
            .applier_sender
            .send(ApplierMsg::Stop {
                through_version: published_version,
                reply: app_reply,
            })
            .is_ok()
            && let Ok(Err(err)) = app_rx.recv()
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        if let Some(h) = handles.applier.take() {
            let _ = h.join();
        }

        // 4. Stop WAL writer thread (processes final TrimBelow sent by applier).
        let _ = self.wal_sender.send(WalWriterMsg::Stop);
        if let Some(h) = handles.wal_writer.take() {
            let _ = h.join();
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn encoder_loop(rx: Receiver<WalEncoderMsg>, tx: Sender<WalWriterMsg>) {
        while let Ok(msg) = rx.recv() {
            let WalEncoderMsg::Commit {
                version,
                timestamp,
                working_sets,
                sequences,
                mut admission,
                mut ticket,
            } = msg
            else {
                return;
            };
            // Keep the byte reservation alive through encoding and WAL sync; release only the
            // encoder-channel slot now that this commit has been dequeued from `encoder_sender`.
            let wal_reservation = admission.take_wal_reservation();
            drop(admission);

            let encoded = working_sets
                .into_wal_ops()
                .map_err(|e| e.to_string())
                .and_then(|ops| encode_wal_commit(timestamp, &sequences, &ops))
                .map(|(payload, changed_keys)| {
                    ticket.record_bytes(payload.len() as u64);
                    EncodedWalCommit {
                        version,
                        payload,
                        changed_keys,
                        sequences,
                        wal_reservation,
                        _ticket: ticket,
                    }
                })
                .map_err(|err| (version, err));

            if tx.send(WalWriterMsg::Commit(encoded)).is_err() {
                return;
            }
        }
    }

    fn wal_writer_loop<FS: WalFs>(
        mut wal: Wal<FS>,
        rx: Receiver<WalWriterMsg>,
        apply_state: Arc<(Mutex<ApplyState>, Condvar)>,
        backlog: Arc<WalBacklog>,
        applier_tx: Sender<ApplierMsg>,
        config: WalConfig,
    ) {
        let sync_interval = Duration::from_millis(config.sync_interval_ms);
        let immediate_sync = sync_interval.is_zero() || config.commit_ack == WalCommitAck::Durable;
        let wake_bytes = early_wake_bytes(&config);

        let mut reorder: BTreeMap<u64, EncodedWalCommit> = BTreeMap::new();
        let mut unsynced: Vec<PendingSyncCommit> = Vec::new();
        let mut unsynced_since: Option<Instant> = None;
        let mut unsynced_bytes: u64 = 0;
        let mut waiters: Vec<(u64, oneshot::Sender<Result<(), String>>)> = Vec::new();
        let mut durable_ver = wal.last_version();
        let mut next_version = durable_ver + 1;
        let mut stopping = false;

        let fail_all = |detail: String,
                        waiters: &mut Vec<(u64, oneshot::Sender<Result<(), String>>)>,
                        apply_state: &(Mutex<ApplyState>, Condvar)| {
            error!("FATAL WAL writer failure: {detail}");
            #[cfg(not(test))]
            moor_common::util::signal_fatal_db_error("WAL persistence", &detail);
            for (_, reply) in waiters.drain(..) {
                let _ = reply.send(Err(detail.clone()));
            }
            let (lock, cvar) = apply_state;
            let mut st = lock.lock();
            if st.fatal_error.is_none() {
                st.fatal_error = Some(detail);
            }
            cvar.notify_all();
        };

        let handle_msg = |msg: WalWriterMsg,
                          wal: &mut Wal<FS>,
                          reorder: &mut BTreeMap<u64, EncodedWalCommit>,
                          waiters: &mut Vec<(u64, oneshot::Sender<Result<(), String>>)>,
                          stopping: &mut bool,
                          durable_ver: u64|
         -> bool {
            match msg {
                WalWriterMsg::Commit(Ok(c)) => {
                    reorder.insert(c.version, c);
                }
                WalWriterMsg::Commit(Err((ver, err))) => {
                    fail_all(
                        format!("commit {ver} encoding failed: {err}"),
                        waiters,
                        &apply_state,
                    );
                    return false;
                }
                WalWriterMsg::WaitDurable {
                    through_version,
                    reply,
                } => {
                    if durable_ver >= through_version {
                        let _ = reply.send(Ok(()));
                    } else {
                        waiters.push((through_version, reply));
                    }
                }
                WalWriterMsg::TrimBelow(v) => {
                    if let Err(err) = wal.trim_below(v) {
                        fail_all(
                            format!("WAL trim_below({v}) failed: {err}"),
                            waiters,
                            &apply_state,
                        );
                        return false;
                    }
                    backlog
                        .wal_disk_bytes
                        .store(wal.total_bytes(), Ordering::Relaxed);
                }
                WalWriterMsg::Stop => {
                    *stopping = true;
                }
            }
            true
        };

        loop {
            // If nothing is ready to append, wait for a message or for the batched sync deadline.
            if !reorder.contains_key(&next_version) {
                if stopping && unsynced.is_empty() {
                    break;
                }
                if !unsynced.is_empty() && !immediate_sync && !stopping {
                    let rem = unsynced_since
                        .map(|t| sync_interval.saturating_sub(t.elapsed()))
                        .unwrap_or(Duration::ZERO);
                    if !rem.is_zero() {
                        match rx.recv_timeout(rem) {
                            Ok(msg) => {
                                if !handle_msg(
                                    msg,
                                    &mut wal,
                                    &mut reorder,
                                    &mut waiters,
                                    &mut stopping,
                                    durable_ver,
                                ) {
                                    return;
                                }
                            }
                            Err(flume::RecvTimeoutError::Timeout) => {}
                            Err(flume::RecvTimeoutError::Disconnected) => {
                                stopping = true;
                            }
                        }
                    }
                } else if unsynced.is_empty() {
                    match rx.recv() {
                        Ok(msg) => {
                            if !handle_msg(
                                msg,
                                &mut wal,
                                &mut reorder,
                                &mut waiters,
                                &mut stopping,
                                durable_ver,
                            ) {
                                return;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }

            // Non-blocking drain of everything currently queued so concurrent commits coalesce
            // into one contiguous write (and single fdatasync when syncing).
            while let Ok(msg) = rx.try_recv() {
                if !handle_msg(
                    msg,
                    &mut wal,
                    &mut reorder,
                    &mut waiters,
                    &mut stopping,
                    durable_ver,
                ) {
                    return;
                }
            }

            // Collect all contiguous ready commits starting at `next_version`.
            let mut batch: Vec<EncodedWalCommit> = Vec::new();
            while let Some(commit) = reorder.remove(&next_version) {
                batch.push(commit);
                next_version += 1;
            }

            if !batch.is_empty() {
                let record_refs: Vec<(u64, &[u8])> = batch
                    .iter()
                    .map(|c| (c.version, c.payload.as_slice()))
                    .collect();

                if let Err(err) = wal.append_batch_unsynced(&record_refs) {
                    fail_all(
                        format!("WAL append_batch_unsynced failed: {err}"),
                        &mut waiters,
                        &apply_state,
                    );
                    return;
                }
                backlog
                    .wal_disk_bytes
                    .store(wal.total_bytes(), Ordering::Relaxed);
                if unsynced_since.is_none() {
                    unsynced_since = Some(Instant::now());
                }
                for c in batch {
                    let wal_bytes = (c.payload.len() + moor_wal::format::RECORD_HEADER_LEN) as u64;
                    unsynced_bytes = unsynced_bytes.saturating_add(wal_bytes);
                    // `c.payload` drops here, freeing encoded payload RAM immediately while
                    // keeping `reservation` and `_ticket` alive until `wal.sync()` completes.
                    unsynced.push(PendingSyncCommit {
                        version: c.version,
                        changed_keys: c.changed_keys,
                        sequences: c.sequences,
                        wal_bytes,
                        reservation: c.wal_reservation,
                        _ticket: c._ticket,
                    });
                }
            }

            let should_sync = !unsynced.is_empty()
                && (immediate_sync
                    || stopping
                    || !waiters.is_empty()
                    || unsynced_bytes >= wake_bytes
                    || unsynced_bytes >= config.segment_size_bytes
                    || unsynced_since.is_some_and(|t| t.elapsed() >= sync_interval));

            if should_sync {
                if let Err(err) = wal.sync() {
                    fail_all(
                        format!("WAL sync failed: {err}"),
                        &mut waiters,
                        &apply_state,
                    );
                    return;
                }

                durable_ver = wal.last_version();
                backlog
                    .wal_durable_version
                    .store(durable_ver, Ordering::Release);
                backlog
                    .wal_disk_bytes
                    .store(wal.total_bytes(), Ordering::Relaxed);

                // Feed dirty keys and sequence updates into ApplyState, atomically releasing
                // `in_flight_wal_bytes` into `unapplied_wal_bytes` under the same lock.
                let should_wake_applier = {
                    let (lock, cvar) = &*apply_state;
                    let mut st = lock.lock();
                    for c in unsynced.drain(..) {
                        if let Some(res) = c.reservation {
                            res.release_under_lock(&mut st);
                        }
                        let key_count = c.changed_keys.len();
                        st.dirty_log.insert(
                            c.version,
                            DirtyVersion {
                                keys: c.changed_keys,
                                sequences: c.sequences,
                                wal_bytes: c.wal_bytes,
                            },
                        );
                        st.unapplied_wal_bytes = st.unapplied_wal_bytes.saturating_add(c.wal_bytes);
                        st.unapplied_dirty_keys = st.unapplied_dirty_keys.saturating_add(key_count);
                        // `c._ticket` drops here, decrementing `pending_commits` / `pending_bytes`.
                    }
                    st.wal_durable_version = durable_ver;
                    let wake = st.unapplied_wal_bytes >= wake_bytes
                        || st.unapplied_dirty_keys >= config.apply_dirty_keys;
                    cvar.notify_all();
                    wake
                };
                unsynced_since = None;
                unsynced_bytes = 0;

                // Notify any durability waiters satisfied by `durable_ver`.
                let mut remaining = Vec::with_capacity(waiters.len());
                for (ver, reply) in waiters.drain(..) {
                    if ver <= durable_ver {
                        let _ = reply.send(Ok(()));
                    } else {
                        remaining.push((ver, reply));
                    }
                }
                waiters = remaining;

                if should_wake_applier {
                    let _ = applier_tx.try_send(ApplierMsg::Wake);
                }
            }
        }
    }

    fn mark_apply_fatal(detail: String, apply_state: &(Mutex<ApplyState>, Condvar)) {
        error!("FATAL WAL backing-store apply failure: {detail}");
        #[cfg(not(test))]
        moor_common::util::signal_fatal_db_error("WAL backing-store apply", &detail);
        let (lock, cvar) = apply_state;
        let mut st = lock.lock();
        if st.fatal_error.is_none() {
            st.fatal_error = Some(detail);
        }
        cvar.notify_all();
    }

    fn run_apply_with_retries<S: BackingStore>(
        store: &S,
        root_source: &dyn SnapshotRootSource,
        apply_state: &(Mutex<ApplyState>, Condvar),
        backlog: &WalBacklog,
        wal_tx: &Sender<WalWriterMsg>,
        min_target: Option<u64>,
    ) -> Result<(), String> {
        let mut last_err = match Self::run_apply_cycle(
            store,
            root_source,
            apply_state,
            backlog,
            wal_tx,
            min_target,
        ) {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };

        // If storage was already marked fatal (e.g. WAL write failed), don't retry.
        if apply_state.0.lock().fatal_error.is_some() {
            return Err(last_err);
        }

        for (attempt, &backoff_ms) in APPLY_RETRY_BACKOFFS_MS.iter().enumerate() {
            warn!(
                attempt = attempt + 1,
                max_retries = MAX_APPLY_RETRIES,
                backoff_ms,
                error = %last_err,
                "WAL backing-store apply failed; retrying after backoff"
            );
            std::thread::sleep(Duration::from_millis(backoff_ms));
            match Self::run_apply_cycle(
                store,
                root_source,
                apply_state,
                backlog,
                wal_tx,
                min_target,
            ) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if apply_state.0.lock().fatal_error.is_some() {
                        return Err(err);
                    }
                    last_err = err;
                }
            }
        }

        let detail = format!(
            "WAL backing-store apply failed after {} attempts: {last_err}",
            MAX_APPLY_RETRIES + 1
        );
        Self::mark_apply_fatal(detail.clone(), apply_state);
        Err(detail)
    }

    fn applier_loop<S: BackingStore>(
        store: S,
        root_source: Arc<dyn SnapshotRootSource>,
        rx: Receiver<ApplierMsg>,
        apply_state: Arc<(Mutex<ApplyState>, Condvar)>,
        backlog: Arc<WalBacklog>,
        wal_tx: Sender<WalWriterMsg>,
        config: WalConfig,
    ) {
        let interval = Duration::from_secs(config.apply_interval_secs.max(1));
        let wake_bytes = early_wake_bytes(&config);

        loop {
            let needs_immediate_catchup = {
                let st = apply_state.0.lock();
                st.fatal_error.is_none()
                    && (st.unapplied_wal_bytes >= wake_bytes
                        || st.unapplied_dirty_keys >= config.apply_dirty_keys)
            };

            let msg = if needs_immediate_catchup {
                match rx.try_recv() {
                    Ok(m) => Ok(m),
                    Err(flume::TryRecvError::Empty) => Ok(ApplierMsg::Wake),
                    Err(flume::TryRecvError::Disconnected) => return,
                }
            } else {
                match rx.recv_timeout(interval) {
                    Ok(m) => Ok(m),
                    Err(flume::RecvTimeoutError::Timeout) => Err(()),
                    Err(flume::RecvTimeoutError::Disconnected) => return,
                }
            };

            match msg {
                Ok(ApplierMsg::Wake) | Err(()) => {
                    if apply_state.0.lock().fatal_error.is_some() {
                        continue;
                    }
                    let _ = Self::run_apply_with_retries(
                        &store,
                        &*root_source,
                        &apply_state,
                        &backlog,
                        &wal_tx,
                        None,
                    );
                }
                Ok(ApplierMsg::Compact { reply }) => {
                    if let Some(fatal) = apply_state.0.lock().fatal_error.clone() {
                        let _ = reply.send(Err(fatal));
                        continue;
                    }
                    // Best-effort catch-up before compacting so freed space is reflected.
                    if let Err(err) = Self::run_apply_with_retries(
                        &store,
                        &*root_source,
                        &apply_state,
                        &backlog,
                        &wal_tx,
                        None,
                    ) {
                        let _ = reply.send(Err(err));
                        continue;
                    }
                    let res = store.compact();
                    let _ = reply.send(res);
                }
                Ok(ApplierMsg::Stop {
                    through_version,
                    reply,
                }) => {
                    let res = if let Some(fatal) = apply_state.0.lock().fatal_error.clone() {
                        Err(fatal)
                    } else {
                        Self::run_apply_with_retries(
                            &store,
                            &*root_source,
                            &apply_state,
                            &backlog,
                            &wal_tx,
                            Some(through_version),
                        )
                    };
                    let _ = reply.send(res);
                    return;
                }
            }
        }
    }

    fn run_apply_cycle<S: BackingStore>(
        store: &S,
        root_source: &dyn SnapshotRootSource,
        apply_state: &(Mutex<ApplyState>, Condvar),
        backlog: &WalBacklog,
        wal_tx: &Sender<WalWriterMsg>,
        min_target: Option<u64>,
    ) -> Result<(), String> {
        let snap = root_source.load_root();
        let target_v = snap.version;

        // 1. Wait until the WAL has durably recorded every contiguous version through `target_v`
        //    (and at least `min_target` if shutting down).
        let (keys_to_apply, seq_max) = {
            let (lock, cvar) = apply_state;
            let mut st = lock.lock();
            loop {
                if let Some(ref fatal) = st.fatal_error {
                    return Err(format!("WAL is in fatal state: {fatal}"));
                }
                let needed = min_target.unwrap_or(target_v).max(target_v);
                if target_v <= st.store_applied_version
                    && min_target.is_none_or(|m| m <= st.store_applied_version)
                {
                    return Ok(());
                }
                if st.wal_durable_version >= needed {
                    break;
                }
                cvar.wait(&mut st);
            }

            if target_v <= st.store_applied_version {
                return Ok(());
            }

            // Non-destructively gather unique changed keys and monotonic sequence maxima for ..=target_v.
            let mut keys_set = AHashSet::new();
            let mut seq_max = st.current_sequences;
            for (&ver, dv) in st.dirty_log.range(..=target_v) {
                debug_assert!(ver > st.store_applied_version);
                for k in &dv.keys {
                    keys_set.insert(k.clone());
                }
                for &(slot, val) in &dv.sequences {
                    let idx = slot as usize;
                    if idx < SEQUENCE_COUNT && val > seq_max[idx] {
                        seq_max[idx] = val;
                    }
                }
            }
            (keys_set, seq_max)
        };

        // 2. Sort deduplicated keys by (relation, key) for sequential B-tree locality and stream
        //    each encoded value directly into the backing store without double-buffering values.
        let apply_started = Instant::now();
        let mut sorted_keys: Vec<ChangedKey> = keys_to_apply.into_iter().collect();
        sorted_keys.sort_unstable_by(|a, b| {
            a.relation
                .as_str()
                .cmp(b.relation.as_str())
                .then_with(|| a.key.as_ref().cmp(b.key.as_ref()))
        });
        let apply_keys = sorted_keys.len() as u64;
        let mut apply_bytes = 0u64;

        let mut apply_tx = store.begin_apply()?;
        let mut encoder = BatchEncoder::new();
        for ck in &sorted_keys {
            apply_bytes = apply_bytes.saturating_add(ck.key.len() as u64);
            match snap.encode_entry_for_store(ck.relation, &ck.key, &mut encoder)? {
                Some(encoded_val) => {
                    apply_bytes = apply_bytes.saturating_add(encoded_val.len() as u64);
                    apply_tx.put(ck.relation, &ck.key, &encoded_val)?;
                }
                None => {
                    apply_tx.delete(ck.relation, &ck.key)?;
                }
            }
        }
        apply_tx.commit_durable(target_v, &seq_max)?;
        let apply_elapsed = apply_started.elapsed();
        let elapsed_us = u64::try_from(apply_elapsed.as_micros()).unwrap_or(u64::MAX);

        // 3. Release snapshot immediately after durable commit.
        drop(snap);

        // 4. Advance applied version, prune dirty_log entries <= target_v, and wake any
        //    committers blocked on `max_unapplied_wal_bytes`.
        {
            let (lock, cvar) = apply_state;
            let mut st = lock.lock();
            let mut remaining = st.dirty_log.split_off(&(target_v + 1));
            std::mem::swap(&mut st.dirty_log, &mut remaining);
            for dv in remaining.values() {
                st.unapplied_wal_bytes = st.unapplied_wal_bytes.saturating_sub(dv.wal_bytes);
                st.unapplied_dirty_keys = st.unapplied_dirty_keys.saturating_sub(dv.keys.len());
            }
            st.store_applied_version = target_v;
            st.current_sequences = seq_max;
            cvar.notify_all();
        }
        backlog
            .store_applied_version
            .store(target_v, Ordering::Release);
        backlog.apply_cycles.fetch_add(1, Ordering::Relaxed);
        backlog
            .last_apply_duration_us
            .store(elapsed_us, Ordering::Relaxed);
        backlog
            .max_apply_duration_us
            .fetch_max(elapsed_us, Ordering::Relaxed);
        backlog.last_apply_keys.store(apply_keys, Ordering::Relaxed);
        backlog
            .last_apply_bytes
            .store(apply_bytes, Ordering::Relaxed);
        backlog
            .total_apply_keys
            .fetch_add(apply_keys, Ordering::Relaxed);
        backlog
            .total_apply_bytes
            .fetch_add(apply_bytes, Ordering::Relaxed);

        info!(
            applied_version = target_v,
            keys = apply_keys,
            bytes = apply_bytes,
            elapsed_ms = apply_elapsed.as_secs_f64() * 1000.0,
            "Completed WAL backing-store apply cycle"
        );

        // 5. Tell WAL writer thread to delete segments strictly below `target_v`.
        let _ = wal_tx.send(WalWriterMsg::TrimBelow(target_v));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    use ahash::AHashMap;
    use byteview::ByteView;
    use moor_var::Obj;
    use semver::Version;

    use crate::{
        DatabaseRelation, StringHolder,
        provider::wal::backing_store::{BackingSnapshot, ScanVisitor, StoreMeta},
    };

    const TEST_LOG_ID: [u8; 16] = *b"wal-coord-test01";

    type TestRootState = (Arc<WorldStateSnapshot>, Vec<(Obj, StringHolder)>);

    #[derive(Clone)]
    struct TestRootSource {
        state: Arc<Mutex<TestRootState>>,
    }

    impl TestRootSource {
        fn new() -> Self {
            let snap = Arc::new(WorldStateSnapshot::for_object_names_test(
                0,
                Timestamp(0),
                &[],
            ));
            Self {
                state: Arc::new(Mutex::new((snap, Vec::new()))),
            }
        }

        fn publish_name(&self, version: u64, oid: Obj, name: String) -> RelationWorkingSets {
            let holder = StringHolder(name);
            let ts = Timestamp(version);
            let mut guard = self.state.lock();
            if let Some(existing) = guard.1.iter_mut().find(|(o, _)| *o == oid) {
                existing.1 = holder.clone();
            } else {
                guard.1.push((oid, holder.clone()));
            }
            guard.0 = Arc::new(WorldStateSnapshot::for_object_names_test(
                version, ts, &guard.1,
            ));
            RelationWorkingSets::for_object_name_test(oid, holder, ts)
        }
    }

    impl SnapshotRootSource for TestRootSource {
        fn load_root(&self) -> Arc<WorldStateSnapshot> {
            Arc::clone(&self.state.lock().0)
        }
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum FailPoint {
        BeginApply,
        Put,
        CommitDurable,
    }

    #[derive(Default)]
    struct FailingStoreState {
        data: AHashMap<(DatabaseRelation, Vec<u8>), Vec<u8>>,
        applied_version: u64,
        sequences: [i64; SEQUENCE_COUNT],
        fail_point: Option<FailPoint>,
        remaining_failures: usize,
        fail_forever: bool,
        begin_calls: usize,
        put_calls: usize,
        commit_calls: usize,
        stall_begin: bool,
        in_stall: bool,
    }

    #[derive(Clone)]
    struct FailingBackingStore {
        inner: Arc<(Mutex<FailingStoreState>, Condvar)>,
    }

    impl FailingBackingStore {
        fn new() -> Self {
            let st = FailingStoreState {
                sequences: [-1; SEQUENCE_COUNT],
                ..Default::default()
            };
            Self {
                inner: Arc::new((Mutex::new(st), Condvar::new())),
            }
        }

        fn fail_n_times(&self, point: FailPoint, n: usize) {
            let mut st = self.inner.0.lock();
            st.fail_point = Some(point);
            st.remaining_failures = n;
            st.fail_forever = false;
        }

        fn fail_permanently(&self, point: FailPoint) {
            let mut st = self.inner.0.lock();
            st.fail_point = Some(point);
            st.fail_forever = true;
        }

        fn set_stall_begin(&self, stall: bool) {
            let (lock, cvar) = &*self.inner;
            let mut st = lock.lock();
            st.stall_begin = stall;
            cvar.notify_all();
        }

        fn wait_until_stalled(&self, timeout: Duration) -> bool {
            let (lock, cvar) = &*self.inner;
            let mut st = lock.lock();
            let deadline = Instant::now() + timeout;
            while !st.in_stall {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return false;
                }
                cvar.wait_for(&mut st, rem);
            }
            true
        }

        fn applied_version(&self) -> u64 {
            self.inner.0.lock().applied_version
        }

        fn applied_entry_count(&self) -> usize {
            self.inner.0.lock().data.len()
        }

        fn maybe_fail(st: &mut FailingStoreState, point: FailPoint) -> Result<(), String> {
            if st.fail_point == Some(point) {
                if st.fail_forever {
                    return Err(format!("injected permanent failure at {point:?}"));
                }
                if st.remaining_failures > 0 {
                    st.remaining_failures -= 1;
                    return Err(format!("injected transient failure at {point:?}"));
                }
            }
            Ok(())
        }
    }

    struct FailingSnapshot;

    impl BackingSnapshot for FailingSnapshot {
        fn get(
            &self,
            _relation: DatabaseRelation,
            _key: &[u8],
        ) -> Result<Option<ByteView>, String> {
            Ok(None)
        }

        fn scan_relation(
            &self,
            _relation: DatabaseRelation,
            _visit: ScanVisitor<'_>,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    struct FailingApplyTx {
        inner: Arc<(Mutex<FailingStoreState>, Condvar)>,
        staged: Vec<(DatabaseRelation, Vec<u8>, Option<Vec<u8>>)>,
    }

    impl BackingApplyTx for FailingApplyTx {
        fn put(
            &mut self,
            relation: DatabaseRelation,
            key: &[u8],
            value: &[u8],
        ) -> Result<(), String> {
            let mut st = self.inner.0.lock();
            st.put_calls += 1;
            FailingBackingStore::maybe_fail(&mut st, FailPoint::Put)?;
            self.staged
                .push((relation, key.to_vec(), Some(value.to_vec())));
            Ok(())
        }

        fn delete(&mut self, relation: DatabaseRelation, key: &[u8]) -> Result<(), String> {
            self.staged.push((relation, key.to_vec(), None));
            Ok(())
        }

        fn commit_durable(
            self,
            applied_version: u64,
            sequences: &[i64; SEQUENCE_COUNT],
        ) -> Result<(), String> {
            let mut st = self.inner.0.lock();
            st.commit_calls += 1;
            FailingBackingStore::maybe_fail(&mut st, FailPoint::CommitDurable)?;
            for (rel, k, v) in self.staged {
                match v {
                    Some(bytes) => {
                        st.data.insert((rel, k), bytes);
                    }
                    None => {
                        st.data.remove(&(rel, k));
                    }
                }
            }
            st.applied_version = applied_version;
            st.sequences = *sequences;
            Ok(())
        }
    }

    impl BackingStore for FailingBackingStore {
        type ApplyTx<'a> = FailingApplyTx;
        type Snapshot = FailingSnapshot;

        fn metadata(&self) -> Result<StoreMeta, String> {
            let st = self.inner.0.lock();
            Ok(StoreMeta {
                format_version: Version::new(2, 0, 0),
                log_id: TEST_LOG_ID,
                applied_version: st.applied_version,
                sequences: st.sequences,
            })
        }

        fn scan_relation(
            &self,
            _relation: DatabaseRelation,
            _visit: ScanVisitor<'_>,
        ) -> Result<(), String> {
            Ok(())
        }

        fn get(&self, relation: DatabaseRelation, key: &[u8]) -> Result<Option<ByteView>, String> {
            Ok(self
                .inner
                .0
                .lock()
                .data
                .get(&(relation, key.to_vec()))
                .cloned()
                .map(ByteView::from))
        }

        fn snapshot(&self) -> Result<Self::Snapshot, String> {
            Ok(FailingSnapshot)
        }

        fn begin_apply(&self) -> Result<Self::ApplyTx<'_>, String> {
            let (lock, cvar) = &*self.inner;
            let mut st = lock.lock();
            while st.stall_begin {
                st.in_stall = true;
                cvar.notify_all();
                cvar.wait(&mut st);
            }
            st.in_stall = false;
            st.begin_calls += 1;
            Self::maybe_fail(&mut st, FailPoint::BeginApply)?;
            Ok(FailingApplyTx {
                inner: Arc::clone(&self.inner),
                staged: Vec::new(),
            })
        }

        fn compact(&self) -> Result<(u64, u64), String> {
            Ok((0, 0))
        }

        fn disk_bytes(&self) -> u64 {
            0
        }
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while !pred() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn backpressure_blocks_at_max_unapplied_bytes_and_times_out_with_overload() {
        let tmp = tempfile::tempdir().unwrap();
        let wal_dir = tmp.path().join("wal");
        let (wal, _) = Wal::open(
            &wal_dir,
            moor_wal::WalConfig {
                max_segment_bytes: 64 * 1024,
                ..Default::default()
            },
            TEST_LOG_ID,
            0,
            |_, _| Ok(()),
        )
        .unwrap();

        let store = FailingBackingStore::new();
        store.set_stall_begin(true);
        let root_source = Arc::new(TestRootSource::new());

        let cfg = WalConfig {
            segment_size_bytes: 64 * 1024,
            apply_interval_secs: 3600,
            apply_wal_bytes: 256,
            apply_dirty_keys: 1000,
            max_unapplied_wal_bytes: 512,
            commit_ack: WalCommitAck::Durable,
            sync_interval_ms: 0,
        };
        let coord = WalCoordinator::start(
            wal,
            store.clone(),
            root_source.clone(),
            0,
            [-1; SEQUENCE_COUNT],
            Vec::new(),
            cfg,
        );
        coord.set_commit_queue_policy(Duration::from_millis(40), Duration::from_millis(150));

        // First commit exceeds max_unapplied_wal_bytes (512) while applier is stalled.
        let admission1 = coord.admit_commit(Timestamp(1), 1024).unwrap();
        let ws1 = root_source.publish_name(1, Obj::mk_id(1), "X".repeat(1024));
        coord
            .write(1, Timestamp(1), ws1, Vec::new(), admission1)
            .unwrap();
        assert!(store.wait_until_stalled(Duration::from_secs(2)));
        assert!(coord.unapplied_wal_bytes() >= 512);
        assert_eq!(coord.in_flight_wal_bytes(), 0);

        // Next admission must block and time out through the standard overload path.
        let bp_before = db_counters()
            .counters
            .get(WorldStateCountOp::BatchWriterBackpressure);
        let to_before = db_counters()
            .counters
            .get(WorldStateCountOp::CommitQueueTimeout);

        let err = coord.admit_commit(Timestamp(2), 128);
        assert!(
            matches!(err, Err(CommitAdmissionError::Timeout { .. })),
            "expected Timeout under WAL backpressure, got {:?}",
            err.err()
        );
        assert!(
            db_counters()
                .counters
                .get(WorldStateCountOp::BatchWriterBackpressure)
                > bp_before
        );
        assert!(
            db_counters()
                .counters
                .get(WorldStateCountOp::CommitQueueTimeout)
                > to_before
        );

        // Unblock the applier: unapplied bytes drain and admission recovers immediately.
        store.set_stall_begin(false);
        assert!(wait_until(Duration::from_secs(2), || {
            coord.store_applied_version() == 1 && coord.unapplied_wal_bytes() == 0
        }));
        let admission2 = coord.admit_commit(Timestamp(2), 128).unwrap();
        assert_eq!(coord.in_flight_wal_bytes(), 128);
        drop(admission2);
        assert_eq!(coord.in_flight_wal_bytes(), 0);
        coord.stop(1).unwrap();
    }

    #[test]
    fn early_wake_triggers_applier_at_half_limit_before_timer() {
        let tmp = tempfile::tempdir().unwrap();
        let wal_dir = tmp.path().join("wal");
        let (wal, _) = Wal::open(
            &wal_dir,
            moor_wal::WalConfig {
                max_segment_bytes: 64 * 1024,
                ..Default::default()
            },
            TEST_LOG_ID,
            0,
            |_, _| Ok(()),
        )
        .unwrap();

        let store = FailingBackingStore::new();
        let root_source = Arc::new(TestRootSource::new());

        // Set a 1-hour apply timer and a huge apply_wal_bytes, but max_unapplied_wal_bytes = 2048
        // so early_wake_bytes = 1024 wakes the applier automatically on a 1200-byte commit.
        let cfg = WalConfig {
            segment_size_bytes: 64 * 1024,
            apply_interval_secs: 3600,
            apply_wal_bytes: 100 * 1024 * 1024,
            apply_dirty_keys: 100_000,
            max_unapplied_wal_bytes: 2048,
            commit_ack: WalCommitAck::Durable,
            sync_interval_ms: 0,
        };
        let coord = WalCoordinator::start(
            wal,
            store.clone(),
            root_source.clone(),
            0,
            [-1; SEQUENCE_COUNT],
            Vec::new(),
            cfg,
        );

        let admission = coord.admit_commit(Timestamp(1), 1200).unwrap();
        let ws = root_source.publish_name(1, Obj::mk_id(1), "E".repeat(1200));
        coord
            .write(1, Timestamp(1), ws, Vec::new(), admission)
            .unwrap();

        // Applier must wake early well before the 3600s timer and trim the WAL.
        assert!(wait_until(Duration::from_secs(2), || {
            coord.store_applied_version() == 1 && coord.wal_disk_bytes() == 0
        }));
        assert_eq!(store.applied_version(), 1);
        assert_eq!(store.applied_entry_count(), 1);
        coord.stop(1).unwrap();
    }

    #[test]
    fn transient_apply_failures_at_begin_put_commit_recover_cleanly() {
        for (point, fail_count) in [
            (FailPoint::BeginApply, 1),
            (FailPoint::Put, 2),
            (FailPoint::CommitDurable, 2),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let wal_dir = tmp.path().join("wal");
            let (wal, _) = Wal::open(
                &wal_dir,
                moor_wal::WalConfig {
                    max_segment_bytes: 64 * 1024,
                    ..Default::default()
                },
                TEST_LOG_ID,
                0,
                |_, _| Ok(()),
            )
            .unwrap();

            let store = FailingBackingStore::new();
            store.fail_n_times(point, fail_count);
            let root_source = Arc::new(TestRootSource::new());

            let cfg = WalConfig {
                segment_size_bytes: 64 * 1024,
                apply_interval_secs: 3600,
                apply_wal_bytes: 64,
                apply_dirty_keys: 1,
                max_unapplied_wal_bytes: 64 * 1024,
                commit_ack: WalCommitAck::Durable,
                sync_interval_ms: 0,
            };
            let coord = WalCoordinator::start(
                wal,
                store.clone(),
                root_source.clone(),
                0,
                [-1; SEQUENCE_COUNT],
                Vec::new(),
                cfg,
            );

            let admission = coord.admit_commit(Timestamp(1), 128).unwrap();
            let ws = root_source.publish_name(1, Obj::mk_id(7), format!("ok-{point:?}"));
            coord
                .write(1, Timestamp(1), ws, Vec::new(), admission)
                .unwrap();

            assert!(
                wait_until(Duration::from_secs(3), || {
                    coord.store_applied_version() == 1 && coord.wal_disk_bytes() == 0
                }),
                "transient failure at {point:?} did not recover"
            );
            assert!(coord.fatal_error().is_none());
            assert_eq!(store.applied_version(), 1);
            assert_eq!(store.applied_entry_count(), 1);
            coord.stop(1).unwrap();
        }
    }

    #[test]
    fn persistent_apply_failure_marks_storage_unhealthy_and_rejects_commits() {
        for point in [
            FailPoint::BeginApply,
            FailPoint::Put,
            FailPoint::CommitDurable,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let wal_dir = tmp.path().join("wal");
            let (wal, _) = Wal::open(
                &wal_dir,
                moor_wal::WalConfig {
                    max_segment_bytes: 64 * 1024,
                    ..Default::default()
                },
                TEST_LOG_ID,
                0,
                |_, _| Ok(()),
            )
            .unwrap();

            let store = FailingBackingStore::new();
            store.fail_permanently(point);
            let root_source = Arc::new(TestRootSource::new());

            let cfg = WalConfig {
                segment_size_bytes: 64 * 1024,
                apply_interval_secs: 3600,
                apply_wal_bytes: 64,
                apply_dirty_keys: 1,
                max_unapplied_wal_bytes: 64 * 1024,
                commit_ack: WalCommitAck::Durable,
                sync_interval_ms: 0,
            };
            let coord = WalCoordinator::start(
                wal,
                store.clone(),
                root_source.clone(),
                0,
                [-1; SEQUENCE_COUNT],
                Vec::new(),
                cfg,
            );

            let admission = coord.admit_commit(Timestamp(1), 128).unwrap();
            let ws = root_source.publish_name(1, Obj::mk_id(9), format!("fatal-{point:?}"));
            coord
                .write(1, Timestamp(1), ws, Vec::new(), admission)
                .unwrap();

            // After retries exhaust (~500ms), storage must be marked unhealthy.
            assert!(
                wait_until(Duration::from_secs(3), || coord.fatal_error().is_some()),
                "persistent failure at {point:?} did not mark storage unhealthy"
            );

            // WAL must NOT have been trimmed and dirty data must remain preserved.
            assert_eq!(store.applied_version(), 0);
            assert!(coord.wal_disk_bytes() > 0);
            assert!(coord.unapplied_wal_bytes() > 0);

            // New commits, wait_durable, and compact are rejected immediately.
            assert!(matches!(
                coord.admit_commit(Timestamp(2), 128),
                Err(CommitAdmissionError::Unavailable)
            ));
            assert!(coord.wait_durable(1).is_err());
            assert!(coord.compact().is_err());

            // Shutdown returns Err cleanly without hanging.
            let done = Arc::new(AtomicBool::new(false));
            assert!(coord.stop(1).is_err());
            done.store(true, Ordering::Relaxed);
            assert!(done.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn post_commit_pre_trim_partial_overlap_skips_applied_and_replays_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let wal_dir = tmp.path().join("wal");
        let wal_cfg = moor_wal::WalConfig {
            max_segment_bytes: 4096,
            ..Default::default()
        };

        // Write 5 real encoded WAL commits across segments.
        let root_source = Arc::new(TestRootSource::new());
        let (mut wal, _) = Wal::open(&wal_dir, wal_cfg, TEST_LOG_ID, 0, |_, _| Ok(())).unwrap();
        for v in 1..=5u64 {
            let ws = root_source.publish_name(v, Obj::mk_id(v as i32), format!("obj-{v}"));
            let ops = ws.into_wal_ops().unwrap();
            let (payload, _) = encode_wal_commit(Timestamp(v), &[], &ops).unwrap();
            wal.append_batch(&[(v, payload.as_slice())]).unwrap();
        }
        // Crash BEFORE trimming: WAL holds versions 1..=5 while BackingStore committed version 3.
        drop(wal);

        // Reopen with store_applied_version = 3: versions 1..=3 MUST be skipped, 4..=5 replayed.
        let mut replayed_versions = Vec::new();
        let mut recovered_dirty = Vec::new();
        let (wal_reopened, report) = Wal::open(&wal_dir, wal_cfg, TEST_LOG_ID, 3, |v, payload| {
            replayed_versions.push(v);
            let commit = crate::provider::wal::codec::decode_wal_commit(payload)?;
            let keys = commit
                .ops
                .into_iter()
                .map(|op| ChangedKey {
                    relation: op.relation,
                    key: op.key,
                })
                .collect();
            recovered_dirty.push((
                v,
                DirtyVersion {
                    keys,
                    sequences: commit.sequences,
                    wal_bytes: (payload.len() + moor_wal::format::RECORD_HEADER_LEN) as u64,
                },
            ));
            Ok(())
        })
        .unwrap();
        assert_eq!(report.last_version, 5);
        assert_eq!(report.replayed_records, 2);
        assert_eq!(replayed_versions, vec![4, 5]);

        // Start coordinator with store at applied_version = 3 and recovered_dirty for 4..=5.
        // Background applier must apply 4..=5 and trim ALL segments (including stale 1..=3).
        let store = FailingBackingStore::new();
        store.inner.0.lock().applied_version = 3;
        let coord = WalCoordinator::start(
            wal_reopened,
            store.clone(),
            root_source,
            3,
            [-1; SEQUENCE_COUNT],
            recovered_dirty,
            WalConfig {
                segment_size_bytes: 4096,
                apply_interval_secs: 3600,
                apply_wal_bytes: 512 * 1024 * 1024,
                apply_dirty_keys: 100_000,
                max_unapplied_wal_bytes: 512 * 1024 * 1024,
                commit_ack: WalCommitAck::Async,
                sync_interval_ms: 0,
            },
        );

        assert!(wait_until(Duration::from_secs(3), || {
            coord.store_applied_version() == 5 && coord.wal_disk_bytes() == 0
        }));
        assert_eq!(store.applied_version(), 5);
        assert_eq!(store.applied_entry_count(), 2); // keys for versions 4 and 5
        let metrics = coord.apply_metrics();
        assert_eq!(metrics.apply_cycles, 1);
        assert_eq!(metrics.last_apply_keys, 2);
        assert!(metrics.last_apply_bytes > 0);
        assert_eq!(metrics.total_apply_keys, 2);
        assert_eq!(metrics.total_apply_bytes, metrics.last_apply_bytes);
        assert_eq!(metrics.unapplied_bytes, 0);
        coord.stop(5).unwrap();
    }

    #[test]
    fn byte_bounded_admission_caps_in_flight_burst_and_refunds_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let wal_dir = tmp.path().join("wal");
        let (wal, _) = Wal::open(
            &wal_dir,
            moor_wal::WalConfig {
                max_segment_bytes: 64 * 1024,
                ..Default::default()
            },
            TEST_LOG_ID,
            0,
            |_, _| Ok(()),
        )
        .unwrap();

        let store = FailingBackingStore::new();
        let root_source = Arc::new(TestRootSource::new());
        let cfg = WalConfig {
            segment_size_bytes: 64 * 1024,
            apply_interval_secs: 3600,
            apply_wal_bytes: 64 * 1024,
            apply_dirty_keys: 100_000,
            max_unapplied_wal_bytes: 4096,
            commit_ack: WalCommitAck::Async,
            sync_interval_ms: 0,
        };
        let coord = WalCoordinator::start(
            wal,
            store,
            root_source,
            0,
            [-1; SEQUENCE_COUNT],
            Vec::new(),
            cfg,
        );
        coord.set_commit_queue_policy(Duration::from_millis(30), Duration::from_millis(120));

        // Reserve 3000 bytes (fits within 4096).
        let adm1 = coord.admit_commit(Timestamp(1), 3000).unwrap();
        assert_eq!(coord.in_flight_wal_bytes(), 3000);

        // A second 2000-byte commit would exceed 4096 in-flight bytes and must block/time out.
        let err = coord.admit_commit(Timestamp(2), 2000);
        assert!(
            matches!(err, Err(CommitAdmissionError::Timeout { .. })),
            "expected Timeout when in-flight bytes exceed max_unapplied_wal_bytes, got {:?}",
            err.err()
        );

        // A 1096-byte commit fits exactly within remaining budget.
        let adm2 = coord.admit_commit(Timestamp(2), 1096).unwrap();
        assert_eq!(coord.in_flight_wal_bytes(), 4096);

        // Dropping an uncommitted admission immediately refunds in-flight bytes.
        drop(adm1);
        assert_eq!(coord.in_flight_wal_bytes(), 1096);

        // Now a 2000-byte commit succeeds immediately.
        let adm3 = coord.admit_commit(Timestamp(3), 2000).unwrap();
        assert_eq!(coord.in_flight_wal_bytes(), 3096);

        drop(adm2);
        drop(adm3);
        assert_eq!(coord.in_flight_wal_bytes(), 0);

        // Even a single commit larger than max_unapplied_wal_bytes is admitted when pipeline is idle.
        let big = coord.admit_commit(Timestamp(4), 16_384).unwrap();
        assert_eq!(coord.in_flight_wal_bytes(), 16_384);
        drop(big);
        assert_eq!(coord.in_flight_wal_bytes(), 0);

        coord.stop(0).unwrap();
    }

    #[test]
    fn commit_exceeding_u32_max_is_refused_before_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let wal_dir = tmp.path().join("wal");
        let (wal, _) = Wal::open(
            &wal_dir,
            moor_wal::WalConfig {
                max_segment_bytes: 64 * 1024,
                ..Default::default()
            },
            TEST_LOG_ID,
            0,
            |_, _| Ok(()),
        )
        .unwrap();

        let store = FailingBackingStore::new();
        let root_source = Arc::new(TestRootSource::new());
        let coord = WalCoordinator::start(
            wal,
            store,
            root_source,
            0,
            [-1; SEQUENCE_COUNT],
            Vec::new(),
            WalConfig::default(),
        );

        let oversized = moor_wal::format::MAX_RECORD_PAYLOAD_BYTES as u64 + 1;
        let err = coord.admit_commit(Timestamp(1), oversized);
        assert!(
            matches!(
                err,
                Err(CommitAdmissionError::TooLarge { bytes, max_bytes })
                    if bytes == oversized
                        && max_bytes == moor_wal::format::MAX_RECORD_PAYLOAD_BYTES as u64
            ),
            "expected TooLarge error, got {:?}",
            err.err()
        );
        // Oversized rejection must not latch fatal state or leak in-flight byte reservations.
        assert!(coord.fatal_error().is_none());
        assert_eq!(coord.in_flight_wal_bytes(), 0);
        let ok = coord.admit_commit(Timestamp(2), 128).unwrap();
        drop(ok);
        coord.stop(0).unwrap();
    }

    #[test]
    fn sync_interval_batches_durability_and_flushes_on_barrier() {
        let tmp = tempfile::tempdir().unwrap();
        let wal_dir = tmp.path().join("wal");
        let (wal, _) = Wal::open(
            &wal_dir,
            moor_wal::WalConfig {
                max_segment_bytes: 1024 * 1024,
                ..Default::default()
            },
            TEST_LOG_ID,
            0,
            |_, _| Ok(()),
        )
        .unwrap();

        let store = FailingBackingStore::new();
        let root_source = Arc::new(TestRootSource::new());
        let cfg = WalConfig {
            segment_size_bytes: 1024 * 1024,
            apply_interval_secs: 3600,
            apply_wal_bytes: 64 * 1024 * 1024,
            apply_dirty_keys: 100_000,
            max_unapplied_wal_bytes: 64 * 1024 * 1024,
            commit_ack: WalCommitAck::Async,
            sync_interval_ms: 80,
        };
        let coord = WalCoordinator::start(
            wal,
            store.clone(),
            root_source.clone(),
            0,
            [-1; SEQUENCE_COUNT],
            Vec::new(),
            cfg,
        );

        // Submit 5 small async commits; they should batch and become durable within ~80ms.
        for v in 1..=5u64 {
            let ws = root_source.publish_name(v, Obj::mk_id(v as i32), format!("batched-{v}"));
            let adm = coord
                .admit_commit(Timestamp(v), ws.estimated_wal_bytes())
                .unwrap();
            coord.write(v, Timestamp(v), ws, Vec::new(), adm).unwrap();
        }
        assert!(
            wait_until(Duration::from_secs(2), || {
                coord.wal_durable_version() == 5 && coord.in_flight_wal_bytes() == 0
            }),
            "sync_interval timer did not flush batched commits"
        );

        // Submit commit 6 and immediately call wait_durable(6): barrier must flush before the 80ms timer.
        let ws6 = root_source.publish_name(6, Obj::mk_id(6), "barrier-flush".to_string());
        let adm6 = coord
            .admit_commit(Timestamp(6), ws6.estimated_wal_bytes())
            .unwrap();
        let barrier_start = Instant::now();
        coord.write(6, Timestamp(6), ws6, Vec::new(), adm6).unwrap();
        coord.wait_durable(6).unwrap();
        let barrier_elapsed = barrier_start.elapsed();
        assert_eq!(coord.wal_durable_version(), 6);
        assert_eq!(coord.in_flight_wal_bytes(), 0);
        assert!(
            barrier_elapsed < Duration::from_millis(60),
            "wait_durable waited {barrier_elapsed:?} instead of flushing immediately"
        );

        coord.stop(6).unwrap();
        assert_eq!(store.applied_version(), 6);
        assert_eq!(store.applied_entry_count(), 6);
    }
}

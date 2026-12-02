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

//! Ordered background writer for atomic Fjall transaction batches.
//!
//! Published transactions may reach this thread out of order because their CAS
//! winners enqueue from different task threads. The writer holds only those
//! out-of-order transactions and commits each contiguous transaction to Fjall
//! immediately as its own cross-keyspace write batch.

mod persistence;
mod workers;

use persistence::{PreparedPersistence, RedbGroupBuilder};
use workers::{WorkerGroup, Workers};

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use ahash::AHashMap;
use byteview::ByteView;
use flume::{Receiver, Sender};
use moor_common::threading::spawn_efficient;
use moor_var::{Obj, Var};
use parking_lot::Mutex;
use tracing::{error, warn};
use uuid::Uuid;

use crate::{
    DEFAULT_COMMIT_QUEUE_TIMEOUT, DEFAULT_COMMIT_QUEUE_WARN, PropertyKey, db_counters,
    provider::{
        kv_store::{KvDatabase, KvPartition},
        property_value_store::{
            PROPERTY_RECORD_KEY_BYTES, PreparedPropertyValueMutation, PreparedPropertyValueOp,
            PropertyValueChain, PropertyValueChainLimits, encode_full_record,
            encode_list_append_record, encode_property_value_record_key,
            property_value_record_payload_bytes,
        },
    },
    tx::{Error, Timestamp},
};
use moor_common::model::{WorldStateCountOp, WorldStateTimerOp};

#[cfg(test)]
use crate::provider::property_value_store::PROPERTY_VALUE_CHAIN_LIMITS;

/// A single operation to be written to the backing key-value store.
pub struct BatchOp {
    /// The partition (keyspace/table) to write to
    pub(crate) partition: KvPartition,
    /// The operation type
    pub op_type: BatchOpType,
    /// Logical source of the operation for slow-write diagnostics.
    pub source: BatchOpSource,
}

/// Logical source of a batch operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BatchOpSource {
    Relation(&'static str),
    Property {
        relation: &'static str,
        object: Obj,
        uuid: Uuid,
    },
    Internal(&'static str),
}

impl std::fmt::Display for BatchOpSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Relation(relation) | Self::Internal(relation) => f.write_str(relation),
            Self::Property {
                relation,
                object,
                uuid,
            } => write!(f, "{relation} {object} ({uuid})"),
        }
    }
}

pub enum BatchOpType {
    Insert {
        key: ByteView,
        value: Box<dyn BatchValue>,
    },
    Delete {
        key: ByteView,
    },
    PropertyValue(PreparedPropertyValueOp),
}

/// Reusable serialization state owned by an encoding worker.
pub struct BatchEncoder {
    var_builder: planus::Builder,
}

impl BatchEncoder {
    pub(crate) fn new() -> Self {
        Self {
            var_builder: planus::Builder::new(),
        }
    }

    pub(crate) fn var_builder(&mut self) -> &mut planus::Builder {
        &mut self.var_builder
    }
}

/// Value hook used by the writer thread to produce serialized bytes.
pub trait BatchValue: Send {
    fn encode(
        self: Box<Self>,
        timestamp: Timestamp,
        encoder: &mut BatchEncoder,
    ) -> Result<ByteView, Error>;
}

struct EncodedBatchValue(ByteView);

impl BatchValue for EncodedBatchValue {
    fn encode(
        self: Box<Self>,
        _timestamp: Timestamp,
        _encoder: &mut BatchEncoder,
    ) -> Result<ByteView, Error> {
        Ok(self.0)
    }
}

/// A batch of operations from a single commit, spanning all relations.
pub struct CommitBatch {
    /// Contiguous version of the published world-state snapshot.
    pub version: u64,
    pub timestamp: Timestamp,
    pub operations: Vec<BatchOp>,
}

struct EncodedBatchOp {
    partition: KvPartition,
    op_type: EncodedBatchOpType,
}

enum EncodedBatchOpType {
    Insert { key: ByteView, value: ByteView },
    Delete { key: ByteView },
    PropertyValue(EncodedPropertyValueOp),
}

struct EncodedPropertyValueOp {
    property: PropertyKey,
    mutation: EncodedPropertyValueMutation,
}

enum EncodedPropertyValueMutation {
    Replace {
        record: ByteView,
    },
    AppendList {
        record: ByteView,
        payload_bytes: usize,
        final_value: Var,
    },
    Delete,
}

enum PropertyValueChainChange {
    Reset {
        property: PropertyKey,
        full_version: u64,
    },
    Append {
        property: PropertyKey,
        record_version: u64,
        payload_bytes: usize,
    },
    Delete(PropertyKey),
}

struct EncodingStats {
    elapsed: Duration,
    encoded_bytes: usize,
    slowest: Option<(BatchOpSource, Duration, usize)>,
}

struct EncodedCommitBatch {
    version: u64,
    timestamp: Timestamp,
    operations: Vec<EncodedBatchOp>,
    encoding: EncodingStats,
}

#[derive(Default)]
struct BacklogTracker {
    pending_commits: AtomicUsize,
    pending_bytes: AtomicU64,
}

impl BacklogTracker {
    fn acquire(self: &Arc<Self>) -> PendingTicket {
        self.pending_commits.fetch_add(1, Ordering::Relaxed);
        PendingTicket {
            tracker: Arc::clone(self),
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

struct PendingTicket {
    tracker: Arc<BacklogTracker>,
    encoded_bytes: u64,
}

impl PendingTicket {
    fn record_encoded_bytes(&mut self, bytes: u64) {
        self.encoded_bytes = self.encoded_bytes.saturating_add(bytes);
        self.tracker
            .pending_bytes
            .fetch_add(bytes, Ordering::Relaxed);
    }
}

impl Drop for PendingTicket {
    fn drop(&mut self) {
        self.tracker.pending_commits.fetch_sub(1, Ordering::Relaxed);
        if self.encoded_bytes > 0 {
            self.tracker
                .pending_bytes
                .fetch_sub(self.encoded_bytes, Ordering::Relaxed);
        }
    }
}

struct EncodedBatchResult {
    version: u64,
    result: Result<EncodedCommitBatch, String>,
    ticket: Option<PendingTicket>,
}

impl CommitBatch {
    #[allow(dead_code)]
    pub fn with_capacity(version: u64, timestamp: Timestamp, expected_operations: usize) -> Self {
        Self {
            version,
            timestamp,
            operations: Vec::with_capacity(expected_operations),
        }
    }

    pub(crate) fn insert(
        &mut self,
        partition: KvPartition,
        key: impl Into<ByteView>,
        value: Box<dyn BatchValue>,
    ) {
        self.operations.push(BatchOp {
            partition,
            op_type: BatchOpType::Insert {
                key: key.into(),
                value,
            },
            source: BatchOpSource::Internal("direct batch value"),
        });
    }

    pub(crate) fn insert_encoded(
        &mut self,
        partition: KvPartition,
        key: impl Into<ByteView>,
        value: impl Into<ByteView>,
    ) {
        self.insert(partition, key, Box::new(EncodedBatchValue(value.into())));
    }

    pub fn from_ops(version: u64, timestamp: Timestamp, operations: Vec<BatchOp>) -> Self {
        Self {
            version,
            timestamp,
            operations,
        }
    }
}

type CompactResult = Result<(u64, u64), String>;

/// Message sent to the writer thread.
enum WriterMsg {
    /// Persist one complete published transaction.
    Commit(EncodedBatchResult),
    /// Confirm that storage has committed through this publication version.
    Barrier {
        through_version: u64,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Compact the backing redb file after committing through this version.
    Compact {
        through_version: u64,
        reply: oneshot::Sender<CompactResult>,
    },
}

enum EncoderMsg {
    Commit {
        batch: CommitBatch,
        admission: CommitAdmission,
        ticket: PendingTicket,
    },
    Stop,
}

enum RollupMsg {
    Encode {
        value: Var,
        timestamp: Timestamp,
        reply: oneshot::Sender<Result<RollupResult, String>>,
    },
    Stop,
}

struct RollupResult {
    record: ByteView,
    elapsed: Duration,
}

#[derive(Clone)]
struct RollupEncoder {
    sender: Sender<RollupMsg>,
}

impl RollupEncoder {
    fn encode(&self, value: Var, timestamp: Timestamp) -> Result<RollupResult, String> {
        let (reply, receiver) = oneshot::channel();
        self.sender
            .send(RollupMsg::Encode {
                value,
                timestamp,
                reply,
            })
            .map_err(|_| "property-value rollup encoder disconnected".to_string())?;
        receiver
            .recv()
            .map_err(|error| format!("property-value rollup encoder failed to reply: {error}"))?
    }
}

const RECEIVE_POLL_INTERVAL: Duration = Duration::from_millis(10);
pub(crate) const ENCODE_QUEUE_CAPACITY: usize = 1000;
const WRITER_QUEUE_CAPACITY: usize = 64;
const MAX_ENCODER_THREADS: usize = 8;
/// Maximum number of non-durable redb commit groups before promoting a commit to immediate sync.
const MAX_UNSYNCED_REDB_GROUPS: usize = 64;

#[derive(Clone, Copy, Debug)]
pub(crate) struct CommitAdmissionPolicy {
    pub(crate) warn_after: Duration,
    pub(crate) timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CommitAdmissionError {
    #[error("database commit queue remained full for {waited:?}")]
    Timeout { waited: Duration },
    #[error("database commit queue admission is unavailable")]
    Unavailable,
    #[error("commit payload ({bytes} bytes) exceeds maximum WAL record size ({max_bytes} bytes)")]
    TooLarge { bytes: u64, max_bytes: u64 },
}

pub(crate) struct CommitAdmission {
    return_to: Sender<()>,
    wal_reservation: Option<crate::provider::wal_coordinator::WalByteReservation>,
}

impl CommitAdmission {
    pub(crate) fn set_wal_reservation(
        &mut self,
        reservation: crate::provider::wal_coordinator::WalByteReservation,
    ) {
        self.wal_reservation = Some(reservation);
    }

    pub(crate) fn take_wal_reservation(
        &mut self,
    ) -> Option<crate::provider::wal_coordinator::WalByteReservation> {
        self.wal_reservation.take()
    }
}

impl Drop for CommitAdmission {
    fn drop(&mut self) {
        let _ = self.return_to.try_send(());
    }
}

#[derive(Default)]
struct BackpressureEpisode {
    started_at: Option<Instant>,
    waiters: usize,
    rejected: usize,
    warned: bool,
}

pub(crate) struct CommitAdmissionGate {
    available: Receiver<()>,
    return_to: Sender<()>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) capacity: usize,
    warn_after_nanos: AtomicU64,
    timeout_nanos: AtomicU64,
    episode: Mutex<BackpressureEpisode>,
}

/// An unfinished wait is abandoned, not counted as a timeout rejection.
/// Only admission and timeout contribute to the existing block-time counter.
struct AdmissionWait<'a> {
    gate: &'a CommitAdmissionGate,
    started_at: Instant,
    outcome: AdmissionWaitOutcome,
}

enum AdmissionWaitOutcome {
    Abandoned,
    Admitted(Duration),
    TimedOut(Duration),
    Disconnected,
}

impl AdmissionWait<'_> {
    fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    fn admitted(mut self) -> CommitAdmission {
        self.outcome = AdmissionWaitOutcome::Admitted(self.elapsed());
        self.gate.permit()
    }

    fn timed_out(mut self, waited: Duration) -> CommitAdmissionError {
        db_counters()
            .counters
            .inc(WorldStateCountOp::CommitQueueTimeout);
        self.outcome = AdmissionWaitOutcome::TimedOut(waited);
        CommitAdmissionError::Timeout { waited }
    }

    fn disconnected(mut self) -> CommitAdmissionError {
        self.outcome = AdmissionWaitOutcome::Disconnected;
        CommitAdmissionError::Unavailable
    }
}

impl Drop for AdmissionWait<'_> {
    fn drop(&mut self) {
        self.gate
            .finish_wait(matches!(self.outcome, AdmissionWaitOutcome::TimedOut(_)));
        if let AdmissionWaitOutcome::Admitted(waited) | AdmissionWaitOutcome::TimedOut(waited) =
            self.outcome
        {
            db_counters()
                .timers_rare
                .record_elapsed(WorldStateTimerOp::BatchWriterBackpressureBlock, waited);
        }
    }
}

impl CommitAdmissionGate {
    pub(crate) fn new(capacity: usize, policy: CommitAdmissionPolicy) -> Self {
        let (return_to, available) = flume::bounded(capacity);
        for _ in 0..capacity {
            return_to
                .send(())
                .expect("commit admission token channel must accept its initial capacity");
        }
        Self {
            available,
            return_to,
            capacity,
            warn_after_nanos: AtomicU64::new(Self::duration_nanos(policy.warn_after)),
            timeout_nanos: AtomicU64::new(Self::duration_nanos(policy.timeout)),
            episode: Mutex::new(BackpressureEpisode::default()),
        }
    }

    fn duration_nanos(duration: Duration) -> u64 {
        u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
    }

    fn duration_from_nanos(nanos: u64) -> Duration {
        Duration::from_nanos(nanos)
    }

    pub(crate) fn set_policy(&self, warn_after: Duration, timeout: Duration) {
        self.warn_after_nanos
            .store(Self::duration_nanos(warn_after), Ordering::Release);
        self.timeout_nanos
            .store(Self::duration_nanos(timeout), Ordering::Release);
    }

    pub(crate) fn policy(&self) -> CommitAdmissionPolicy {
        CommitAdmissionPolicy {
            warn_after: Self::duration_from_nanos(self.warn_after_nanos.load(Ordering::Acquire)),
            timeout: Self::duration_from_nanos(self.timeout_nanos.load(Ordering::Acquire)),
        }
    }

    fn permit(&self) -> CommitAdmission {
        CommitAdmission {
            return_to: self.return_to.clone(),
            wal_reservation: None,
        }
    }

    fn begin_wait(&self) -> AdmissionWait<'_> {
        let started_at = Instant::now();
        let mut episode = self.episode.lock();
        episode.waiters += 1;
        episode.started_at.get_or_insert_with(Instant::now);
        AdmissionWait {
            gate: self,
            started_at,
            outcome: AdmissionWaitOutcome::Abandoned,
        }
    }

    fn warn_if_needed(&self, transaction: Timestamp, waited: Duration) {
        let waiters = {
            let mut episode = self.episode.lock();
            if episode.warned {
                return;
            }
            episode.warned = true;
            episode.waiters
        };
        warn!(
            transaction = transaction.0,
            ?waited,
            waiters,
            queue_used = self.capacity.saturating_sub(self.available.len()),
            queue_capacity = self.capacity,
            "Database commit queue remains full"
        );
    }

    fn finish_wait(&self, rejected: bool) {
        let finished = {
            let mut episode = self.episode.lock();
            episode.waiters = episode.waiters.saturating_sub(1);
            if rejected {
                episode.rejected += 1;
            }
            if episode.waiters != 0 {
                return;
            }
            let result = episode
                .started_at
                .map(|started_at| (started_at.elapsed(), episode.rejected, episode.warned));
            *episode = BackpressureEpisode::default();
            result
        };
        if let Some((elapsed, rejected, true)) = finished {
            warn!(
                ?elapsed,
                rejected, "Database commit queue wait episode ended"
            );
        }
    }

    pub(crate) fn acquire(
        &self,
        transaction: Timestamp,
    ) -> Result<CommitAdmission, CommitAdmissionError> {
        match self.available.try_recv() {
            Ok(()) => return Ok(self.permit()),
            Err(flume::TryRecvError::Disconnected) => {
                return Err(CommitAdmissionError::Unavailable);
            }
            Err(flume::TryRecvError::Empty) => {}
        }

        db_counters()
            .counters
            .inc(WorldStateCountOp::BatchWriterBackpressure);
        let wait = self.begin_wait();

        loop {
            let policy = self.policy();
            let waited = wait.elapsed();
            if waited >= policy.timeout {
                self.warn_if_needed(transaction, waited);
                return Err(wait.timed_out(waited));
            }

            let until_warning = policy.warn_after.saturating_sub(waited);
            let until_timeout = policy.timeout.saturating_sub(waited);
            let wait_for = if until_warning.is_zero() {
                self.warn_if_needed(transaction, waited);
                until_timeout
            } else {
                until_warning.min(until_timeout)
            };

            match self.available.recv_timeout(wait_for) {
                Ok(()) => {
                    return Ok(wait.admitted());
                }
                Err(flume::RecvTimeoutError::Timeout) => {
                    let waited = wait.elapsed();
                    if waited >= policy.warn_after {
                        self.warn_if_needed(transaction, waited);
                    }
                }
                Err(flume::RecvTimeoutError::Disconnected) => {
                    return Err(wait.disconnected());
                }
            }
        }
    }
}

struct WriterState {
    waiting_batches: BTreeMap<u64, (Result<EncodedCommitBatch, String>, Option<PendingTicket>)>,
    barrier_waiters: Vec<(u64, oneshot::Sender<Result<(), String>>)>,
    compact_waiters: Vec<(u64, oneshot::Sender<CompactResult>)>,
    next_version: u64,
    property_value_chains: AHashMap<PropertyKey, PropertyValueChain>,
    property_value_limits: PropertyValueChainLimits,
    next_property_value_record_version: u64,
    has_unsynced_redb_writes: bool,
    unsynced_redb_groups: usize,
    last_redb_sync: Instant,
}

struct WriterInit {
    property_value_chains: AHashMap<PropertyKey, PropertyValueChain>,
    property_value_limits: PropertyValueChainLimits,
    rollup_encoder: RollupEncoder,
}

impl WriterState {
    fn new(
        property_value_chains: AHashMap<PropertyKey, PropertyValueChain>,
        property_value_limits: PropertyValueChainLimits,
    ) -> Self {
        let next_property_value_record_version = property_value_chains
            .values()
            .flat_map(PropertyValueChain::record_versions)
            .max()
            .map_or(1, |version| version.saturating_add(1));
        Self {
            waiting_batches: BTreeMap::new(),
            barrier_waiters: Vec::new(),
            compact_waiters: Vec::new(),
            next_version: 1,
            property_value_chains,
            property_value_limits,
            next_property_value_record_version,
            has_unsynced_redb_writes: false,
            unsynced_redb_groups: 0,
            last_redb_sync: Instant::now(),
        }
    }

    fn add_batch(&mut self, batch: EncodedBatchResult) -> Result<(), String> {
        let version = batch.version;
        if version < self.next_version
            || self
                .waiting_batches
                .insert(version, (batch.result, batch.ticket))
                .is_some()
        {
            return Err(format!("duplicate persistence batch for version {version}"));
        }
        Ok(())
    }
}

/// Background writer that commits published transactions to storage in version order.
pub struct BatchWriter {
    sender: Sender<WriterMsg>,
    encoder_sender: Sender<EncoderMsg>,
    completed_version: Arc<AtomicU64>,
    backlog: Arc<BacklogTracker>,
    admission: Arc<CommitAdmissionGate>,
    workers: Workers,
}

// If batch writes take longer than this, give a friendly warning to alert the user that something
// might be up in I/O land.
const WRITE_WARNING_DURATION: Duration = Duration::from_secs(5);
const ENCODE_WARNING_DURATION: Duration = Duration::from_secs(1);

impl BatchWriter {
    #[cfg(test)]
    pub(crate) fn new(db: KvDatabase) -> Self {
        Self::with_property_value_state(db, AHashMap::new(), PROPERTY_VALUE_CHAIN_LIMITS)
    }

    pub(crate) fn with_property_value_state(
        db: KvDatabase,
        property_value_chains: AHashMap<PropertyKey, PropertyValueChain>,
        property_value_limits: PropertyValueChainLimits,
    ) -> Self {
        let kill_switch = Arc::new(AtomicBool::new(false));
        let completed_version = Arc::new(AtomicU64::new(0));
        let (sender, receiver) = flume::bounded::<WriterMsg>(WRITER_QUEUE_CAPACITY);
        let (encoder_sender, encoder_receiver) =
            flume::bounded::<EncoderMsg>(ENCODE_QUEUE_CAPACITY);
        let admission = Arc::new(CommitAdmissionGate::new(
            ENCODE_QUEUE_CAPACITY,
            CommitAdmissionPolicy {
                warn_after: DEFAULT_COMMIT_QUEUE_WARN,
                timeout: DEFAULT_COMMIT_QUEUE_TIMEOUT,
            },
        ));
        let (rollup_sender, rollup_receiver) = flume::bounded::<RollupMsg>(1);
        let mut workers = WorkerGroup::new(
            sender.clone(),
            encoder_sender.clone(),
            kill_switch.clone(),
            rollup_sender.clone(),
        );
        let rollup_handle = moor_common::threading::spawn_perf("moor-db-rollup-enc", move || {
            Self::rollup_encoder_loop(rollup_receiver)
        })
        .expect("failed to spawn property-value rollup encoder thread");
        workers.set_rollup(rollup_handle);
        let rollup_encoder = RollupEncoder {
            sender: rollup_sender.clone(),
        };

        let ks = kill_switch.clone();
        let completed = completed_version.clone();

        let join_handle = spawn_efficient("moor-batch-writer", move || {
            Self::writer_loop(
                db,
                receiver,
                ks,
                completed,
                WriterInit {
                    property_value_chains,
                    property_value_limits,
                    rollup_encoder,
                },
            )
        })
        .expect("failed to spawn batch writer thread");
        workers.set_writer(join_handle);

        let encoder_count = Self::encoder_thread_count();
        for index in 0..encoder_count {
            let receiver = encoder_receiver.clone();
            let sender = sender.clone();
            let handle =
                moor_common::threading::spawn_perf(format!("moor-db-enc-{index}"), move || {
                    Self::encoder_loop(receiver, sender)
                })
                .expect("failed to spawn batch encoder thread");
            workers.add_encoder(handle);
        }

        Self {
            sender,
            encoder_sender,
            completed_version,
            backlog: Arc::new(BacklogTracker::default()),
            admission,
            workers: Workers::new(workers),
        }
    }

    fn encoder_thread_count() -> usize {
        std::thread::available_parallelism()
            .map(|cores| cores.get().div_ceil(8).clamp(1, MAX_ENCODER_THREADS))
            .unwrap_or(1)
    }

    fn encoder_loop(
        receiver: Receiver<EncoderMsg>,
        sender: Sender<WriterMsg>,
    ) -> Result<(), String> {
        let mut encoder = BatchEncoder::new();
        loop {
            let msg = receiver
                .recv()
                .map_err(|_| "batch encoder channel disconnected".to_string())?;
            let EncoderMsg::Commit {
                batch,
                admission,
                mut ticket,
            } = msg
            else {
                return Ok(());
            };
            drop(admission);

            let mut encoded = Self::encode_batch(batch, &mut encoder);
            if let Ok(ref ok_batch) = encoded.result {
                ticket.record_encoded_bytes(ok_batch.encoding.encoded_bytes as u64);
            }
            encoded.ticket = Some(ticket);
            sender
                .send(WriterMsg::Commit(encoded))
                .map_err(|_| "batch writer channel disconnected".to_string())?;
        }
    }

    fn rollup_encoder_loop(receiver: Receiver<RollupMsg>) -> Result<(), String> {
        let mut encoder = BatchEncoder::new();
        loop {
            let msg = receiver
                .recv()
                .map_err(|_| "property-value rollup encoder channel disconnected".to_string())?;
            let RollupMsg::Encode {
                value,
                timestamp,
                reply,
            } = msg
            else {
                return Ok(());
            };

            let start = Instant::now();
            let result = encode_full_record(encoder.var_builder(), &value, timestamp)
                .map(|record| RollupResult {
                    record: record.into(),
                    elapsed: start.elapsed(),
                })
                .map_err(|error| format!("failed to encode property-value rollup: {error}"));
            reply.send(result).ok();
        }
    }

    fn writer_loop(
        db: KvDatabase,
        receiver: Receiver<WriterMsg>,
        kill_switch: Arc<AtomicBool>,
        completed_version: Arc<AtomicU64>,
        init: WriterInit,
    ) -> Result<(), String> {
        let result = Self::run_writer(db, receiver, kill_switch, completed_version, init);
        if let Err(error) = &result {
            error!("Batch writer failed: {error}");
            #[cfg(not(test))]
            moor_common::util::signal_fatal_db_error("batch writer", error);
        }
        result
    }

    fn run_writer(
        db: KvDatabase,
        receiver: Receiver<WriterMsg>,
        kill_switch: Arc<AtomicBool>,
        completed_version: Arc<AtomicU64>,
        init: WriterInit,
    ) -> Result<(), String> {
        let WriterInit {
            property_value_chains,
            property_value_limits,
            rollup_encoder,
        } = init;
        let mut state = WriterState::new(property_value_chains, property_value_limits);

        loop {
            if kill_switch.load(Ordering::Relaxed) {
                while let Ok(msg) = receiver.try_recv() {
                    Self::handle_message(
                        &db,
                        msg,
                        &mut state,
                        completed_version.load(Ordering::Acquire),
                    )?;
                    Self::persist_ready(&db, &mut state, &completed_version, &rollup_encoder)?;
                }

                if !state.waiting_batches.is_empty() {
                    let _ = Self::flush_redb_if_unsynced(&db, &mut state);
                    let error = format!(
                        "batch writer stopped with a gap before version {}",
                        state.next_version
                    );
                    Self::fail_waiters(&mut state, &error);
                    return Err(error);
                }

                if let Err(error) = Self::flush_redb_if_unsynced(&db, &mut state) {
                    Self::fail_waiters(&mut state, &error);
                    return Err(error);
                }

                let done = completed_version.load(Ordering::Acquire);
                if let Err(error) = Self::reply_ready_barriers(&db, &mut state, done) {
                    Self::fail_waiters(&mut state, &error);
                    return Err(error);
                }
                Self::reply_ready_compactions(&db, &mut state, done);
                return Ok(());
            }

            match receiver.recv_timeout(RECEIVE_POLL_INTERVAL) {
                Ok(msg) => {
                    Self::handle_message(
                        &db,
                        msg,
                        &mut state,
                        completed_version.load(Ordering::Acquire),
                    )?;
                    // For redb, drain additional already-queued messages before committing so
                    // consecutive commits can be grouped into a single write transaction.
                    if let KvDatabase::Redb(redb_db) = &db {
                        let max_drain = redb_db.max_group_commits().saturating_sub(1);
                        for _ in 0..max_drain {
                            let Ok(more) = receiver.try_recv() else {
                                break;
                            };
                            let stop_drain = matches!(more, WriterMsg::Compact { .. });
                            Self::handle_message(
                                &db,
                                more,
                                &mut state,
                                completed_version.load(Ordering::Acquire),
                            )?;
                            if stop_drain {
                                break;
                            }
                        }
                    }
                    Self::persist_ready(&db, &mut state, &completed_version, &rollup_encoder)?;
                }
                Err(flume::RecvTimeoutError::Timeout) => {
                    if let KvDatabase::Redb(redb_db) = &db
                        && state.has_unsynced_redb_writes
                        && state.last_redb_sync.elapsed() >= redb_db.sync_interval()
                        && let Err(error) = Self::flush_redb_if_unsynced(&db, &mut state)
                    {
                        Self::fail_waiters(&mut state, &error);
                        return Err(error);
                    }
                }
                Err(flume::RecvTimeoutError::Disconnected) => {
                    let _ = Self::flush_redb_if_unsynced(&db, &mut state);
                    let error = "batch writer channel disconnected".to_string();
                    Self::fail_waiters(&mut state, &error);
                    return Err(error);
                }
            }
        }
    }

    fn handle_message(
        db: &KvDatabase,
        msg: WriterMsg,
        state: &mut WriterState,
        completed_version: u64,
    ) -> Result<(), String> {
        match msg {
            WriterMsg::Commit(batch) => {
                if let Err(error) = state.add_batch(batch) {
                    let _ = Self::flush_redb_if_unsynced(db, state);
                    Self::fail_waiters(state, &error);
                    return Err(error);
                }
                Ok(())
            }
            WriterMsg::Barrier {
                through_version,
                reply,
            } => {
                if through_version <= completed_version {
                    if let Err(error) = Self::flush_redb_if_unsynced(db, state) {
                        reply.send(Err(error.clone())).ok();
                        Self::fail_waiters(state, &error);
                        return Err(error);
                    }
                    reply.send(Ok(())).ok();
                } else {
                    state.barrier_waiters.push((through_version, reply));
                }
                Ok(())
            }
            WriterMsg::Compact {
                through_version,
                reply,
            } => {
                if through_version <= completed_version {
                    reply.send(Self::run_redb_compaction(db, state)).ok();
                } else {
                    state.compact_waiters.push((through_version, reply));
                }
                Ok(())
            }
        }
    }

    fn persist_ready(
        db: &KvDatabase,
        state: &mut WriterState,
        completed_version: &AtomicU64,
        rollup_encoder: &RollupEncoder,
    ) -> Result<(), String> {
        match db {
            KvDatabase::Fjall(fjall_db) => {
                while let Some((batch, _ticket)) = state.waiting_batches.remove(&state.next_version)
                {
                    let batch = match batch {
                        Ok(batch) => batch,
                        Err(error) => {
                            Self::fail_waiters(state, &error);
                            return Err(error);
                        }
                    };
                    let result =
                        PreparedPersistence::prepare(fjall_db, db, batch, state, rollup_encoder)
                            .and_then(PreparedPersistence::commit)
                            .and_then(|persisted| persisted.complete(completed_version));
                    if let Err(error) = result {
                        Self::fail_waiters(state, &error);
                        return Err(error);
                    }
                }
                Ok(())
            }
            KvDatabase::Redb(redb_db) => {
                let max_group = redb_db.max_group_commits();
                while state.waiting_batches.contains_key(&state.next_version) {
                    let mut candidates = Vec::new();
                    let mut tickets = Vec::new();
                    let mut expected = state.next_version;
                    while candidates.len() < max_group {
                        let Some((batch, ticket)) = state.waiting_batches.remove(&expected) else {
                            break;
                        };
                        candidates.push(batch);
                        tickets.push(ticket);
                        expected += 1;
                    }

                    let mut builder = RedbGroupBuilder::new(redb_db, db, state);
                    let mut failed_error: Option<String> = None;

                    for batch_result in candidates {
                        match batch_result {
                            Ok(batch) => {
                                if let Err(error) = builder.try_push_batch(batch, rollup_encoder) {
                                    failed_error = Some(error);
                                    break;
                                }
                            }
                            Err(error) => {
                                failed_error = Some(error);
                                break;
                            }
                        }
                    }

                    if let Some(error) = failed_error {
                        if !builder.is_empty() {
                            if let Err(prefix_error) = builder
                                .commit(true)
                                .and_then(|persisted| persisted.complete(completed_version))
                            {
                                Self::fail_waiters(state, &prefix_error);
                                return Err(prefix_error);
                            }
                        } else {
                            drop(builder);
                            let _ = Self::flush_redb_if_unsynced(db, state);
                        }
                        drop(tickets);
                        Self::fail_waiters(state, &error);
                        return Err(error);
                    }

                    if let Err(error) = builder
                        .commit(false)
                        .and_then(|persisted| persisted.complete(completed_version))
                    {
                        let _ = Self::flush_redb_if_unsynced(db, state);
                        drop(tickets);
                        Self::fail_waiters(state, &error);
                        return Err(error);
                    }
                    drop(tickets);
                }
                Ok(())
            }
            KvDatabase::WalRedb(_) | KvDatabase::WalSegment(_) => {
                Err("BatchWriter does not support WAL-backed databases".to_string())
            }
        }
    }

    fn encode_batch(batch: CommitBatch, encoder: &mut BatchEncoder) -> EncodedBatchResult {
        let version = batch.version;
        let result = (|| {
            let CommitBatch {
                version,
                timestamp,
                operations,
            } = batch;
            let start = Instant::now();
            let mut encoded_bytes = 0usize;
            let mut slowest = None;
            let mut encoded_operations = Vec::with_capacity(operations.len());

            for op in operations {
                let BatchOp {
                    partition,
                    op_type,
                    source,
                } = op;
                let op_type = match op_type {
                    BatchOpType::Insert { key, value } => {
                        let op_start = Instant::now();
                        let value = value
                            .encode(timestamp, encoder)
                            .map_err(|error| format!("failed to encode batch value: {error}"))?;
                        let elapsed = op_start.elapsed();
                        let bytes = key.len() + value.len();
                        encoded_bytes += bytes;
                        if slowest
                            .as_ref()
                            .is_none_or(|(_, slowest_elapsed, _)| elapsed > *slowest_elapsed)
                        {
                            slowest = Some((source, elapsed, bytes));
                        }
                        EncodedBatchOpType::Insert { key, value }
                    }
                    BatchOpType::Delete { key } => {
                        encoded_bytes += key.len();
                        EncodedBatchOpType::Delete { key }
                    }
                    BatchOpType::PropertyValue(prepared) => {
                        let op_start = Instant::now();
                        let PreparedPropertyValueOp { property, mutation } = prepared;
                        let mutation = match mutation {
                            PreparedPropertyValueMutation::Replace { value } => {
                                let record =
                                    encode_full_record(encoder.var_builder(), &value, timestamp)
                                        .map_err(|error| {
                                            format!(
                                                "failed to encode complete property value: {error}"
                                            )
                                        })?;
                                db_counters().counters.add(
                                    WorldStateCountOp::PropertyValueFullEncodedBytes,
                                    isize::try_from(record.len()).unwrap_or(isize::MAX),
                                );
                                EncodedPropertyValueMutation::Replace {
                                    record: record.into(),
                                }
                            }
                            PreparedPropertyValueMutation::AppendList {
                                suffix,
                                final_value,
                            } => {
                                let record = encode_list_append_record(
                                    encoder.var_builder(),
                                    &suffix,
                                    timestamp,
                                )
                                .map_err(|error| {
                                    format!("failed to encode property list append: {error}")
                                })?;
                                let payload_bytes = property_value_record_payload_bytes(&record)
                                    .map_err(|error| {
                                        format!(
                                            "failed to inspect encoded property list append: {error}"
                                        )
                                    })?;
                                db_counters().counters.add(
                                    WorldStateCountOp::PropertyValueAppendEncodedBytes,
                                    isize::try_from(record.len()).unwrap_or(isize::MAX),
                                );
                                EncodedPropertyValueMutation::AppendList {
                                    record: record.into(),
                                    payload_bytes,
                                    final_value,
                                }
                            }
                            PreparedPropertyValueMutation::Delete => {
                                EncodedPropertyValueMutation::Delete
                            }
                        };
                        let elapsed = op_start.elapsed();
                        let bytes = match &mutation {
                            EncodedPropertyValueMutation::Replace { record }
                            | EncodedPropertyValueMutation::AppendList { record, .. } => {
                                PROPERTY_RECORD_KEY_BYTES + record.len()
                            }
                            EncodedPropertyValueMutation::Delete => PROPERTY_RECORD_KEY_BYTES,
                        };
                        encoded_bytes += bytes;
                        if slowest
                            .as_ref()
                            .is_none_or(|(_, slowest_elapsed, _)| elapsed > *slowest_elapsed)
                        {
                            slowest = Some((source, elapsed, bytes));
                        }
                        EncodedBatchOpType::PropertyValue(EncodedPropertyValueOp {
                            property,
                            mutation,
                        })
                    }
                };
                encoded_operations.push(EncodedBatchOp { partition, op_type });
            }

            let elapsed = start.elapsed();
            db_counters()
                .timers_rare
                .record_elapsed(WorldStateTimerOp::BatchWriterEncode, elapsed);

            Ok(EncodedCommitBatch {
                version,
                timestamp,
                operations: encoded_operations,
                encoding: EncodingStats {
                    elapsed,
                    encoded_bytes,
                    slowest,
                },
            })
        })();

        EncodedBatchResult {
            version,
            result,
            ticket: None,
        }
    }

    fn flush_redb_if_unsynced(db: &KvDatabase, state: &mut WriterState) -> Result<(), String> {
        if let KvDatabase::Redb(redb_db) = db
            && state.has_unsynced_redb_writes
        {
            redb_db.flush_durable()?;
            state.has_unsynced_redb_writes = false;
            state.unsynced_redb_groups = 0;
            state.last_redb_sync = Instant::now();
        }
        Ok(())
    }

    fn reply_ready_barriers(
        db: &KvDatabase,
        state: &mut WriterState,
        completed_version: u64,
    ) -> Result<(), String> {
        let mut pending = Vec::with_capacity(state.barrier_waiters.len());
        let mut ready = Vec::new();
        for (version, reply) in state.barrier_waiters.drain(..) {
            if version <= completed_version {
                ready.push(reply);
            } else {
                pending.push((version, reply));
            }
        }
        state.barrier_waiters = pending;
        if !ready.is_empty() {
            if let Err(error) = Self::flush_redb_if_unsynced(db, state) {
                for reply in ready {
                    reply.send(Err(error.clone())).ok();
                }
                return Err(error);
            }
            for reply in ready {
                reply.send(Ok(())).ok();
            }
        }
        Ok(())
    }

    fn run_redb_compaction(db: &KvDatabase, state: &mut WriterState) -> Result<(u64, u64), String> {
        let KvDatabase::Redb(redb_db) = db else {
            return Err("redb compaction requested on non-redb database".to_string());
        };
        Self::flush_redb_if_unsynced(db, state)?;
        redb_db.compact()
    }

    fn reply_ready_compactions(db: &KvDatabase, state: &mut WriterState, completed_version: u64) {
        let mut pending = Vec::with_capacity(state.compact_waiters.len());
        let mut ready = Vec::new();
        for (version, reply) in state.compact_waiters.drain(..) {
            if version <= completed_version {
                ready.push(reply);
            } else {
                pending.push((version, reply));
            }
        }
        state.compact_waiters = pending;
        for reply in ready {
            reply.send(Self::run_redb_compaction(db, state)).ok();
        }
    }

    fn fail_waiters(state: &mut WriterState, detail: &str) {
        for (_, reply) in state.barrier_waiters.drain(..) {
            reply.send(Err(detail.to_string())).ok();
        }
        for (_, reply) in state.compact_waiters.drain(..) {
            reply.send(Err(detail.to_string())).ok();
        }
    }

    pub(crate) fn admit_commit(
        &self,
        transaction: Timestamp,
    ) -> Result<CommitAdmission, CommitAdmissionError> {
        self.admission.acquire(transaction)
    }

    pub(crate) fn set_commit_queue_policy(&self, warn_after: Duration, timeout: Duration) {
        self.admission.set_policy(warn_after, timeout);
    }

    #[cfg(test)]
    pub(crate) fn hold_all_admission(&self) -> Vec<CommitAdmission> {
        (0..self.admission.capacity)
            .map(|index| {
                self.admit_commit(Timestamp(index as u64))
                    .expect("test should be able to reserve the configured admission capacity")
            })
            .collect()
    }

    pub fn write(&self, batch: CommitBatch, admission: CommitAdmission) -> Result<(), String> {
        let ticket = self.backlog.acquire();
        self.encoder_sender
            .try_send(EncoderMsg::Commit {
                batch,
                admission,
                ticket,
            })
            .map_err(|error| match error {
                flume::TrySendError::Full(_) => {
                    "batch encoder queue full after admission was reserved".to_string()
                }
                flume::TrySendError::Disconnected(_) => {
                    "batch encoder channel disconnected".to_string()
                }
            })
    }

    pub fn backlog_stats(&self) -> (usize, u64) {
        self.backlog.snapshot()
    }

    pub fn completed_version(&self) -> u64 {
        self.completed_version.load(Ordering::Acquire)
    }

    /// Wait until Fjall has accepted every transaction through `through_version`.
    ///
    /// This does not request an fsync or wait for memtable flushing or compaction.
    pub fn wait_for_version(&self, through_version: u64) -> Result<(), String> {
        let (reply, receiver) = oneshot::channel();
        self.sender
            .send(WriterMsg::Barrier {
                through_version,
                reply,
            })
            .map_err(|_| "batch writer channel disconnected".to_string())?;
        receiver.recv().map_err(|error| {
            format!("failed waiting for Fjall through version {through_version}: {error}")
        })?
    }

    pub(crate) fn compact_redb(&self, through_version: u64) -> Result<(u64, u64), String> {
        let (reply, receiver) = oneshot::channel();
        self.sender
            .send(WriterMsg::Compact {
                through_version,
                reply,
            })
            .map_err(|_| "batch writer channel disconnected".to_string())?;
        receiver.recv().map_err(|error| {
            format!("failed waiting for redb compaction through version {through_version}: {error}")
        })?
    }
    pub fn stop(&self) -> Result<(), String> {
        self.workers.stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::property_value_store::{
        PropertyValueReconstructor, encode_property_value_record_key,
    };
    use fjall::KeyspaceCreateOptions;
    use moor_var::{List, v_int, v_list};

    fn test_database() -> (tempfile::TempDir, KvDatabase, fjall::Database) {
        let tempdir = tempfile::tempdir().unwrap();
        let database = fjall::Database::builder(tempdir.path()).open().unwrap();
        (tempdir, KvDatabase::Fjall(database.clone()), database)
    }

    fn encoded_batch(
        version: u64,
        partition: &KvPartition,
        key: &[u8],
        value: &[u8],
    ) -> CommitBatch {
        let mut batch = CommitBatch::with_capacity(version, Timestamp(version), 1);
        batch.insert_encoded(partition.clone(), key.to_vec(), value.to_vec());
        batch
    }

    fn write(writer: &BatchWriter, batch: CommitBatch) -> Result<(), String> {
        let admission = writer
            .admit_commit(batch.timestamp)
            .map_err(|error| error.to_string())?;
        writer.write(batch, admission)
    }

    #[test]
    fn admission_wait_guards_close_overlapping_and_abandoned_episodes() {
        let gate = CommitAdmissionGate::new(
            1,
            CommitAdmissionPolicy {
                warn_after: Duration::from_secs(1),
                timeout: Duration::from_secs(2),
            },
        );
        let last = gate.begin_wait();
        let timed_out = gate.begin_wait();
        let disconnected = gate.begin_wait();
        gate.warn_if_needed(Timestamp(1), Duration::from_secs(1));
        assert!(matches!(
            timed_out.timed_out(Duration::from_secs(2)),
            CommitAdmissionError::Timeout { .. }
        ));
        assert!(matches!(
            disconnected.disconnected(),
            CommitAdmissionError::Unavailable
        ));
        {
            let episode = gate.episode.lock();
            assert_eq!(episode.waiters, 1);
            assert_eq!(episode.rejected, 1);
            assert!(episode.warned);
        }
        // Unwinding also drops a registered wait, without adding a rejection.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _wait = gate.begin_wait();
            panic!("abandon admission");
        }));
        assert!(result.is_err());
        assert_eq!(gate.episode.lock().waiters, 1);
        assert_eq!(gate.episode.lock().rejected, 1);
        drop(last);
        let episode = gate.episode.lock();
        assert_eq!(episode.waiters, 0);
        assert_eq!(episode.rejected, 0);
        assert!(!episode.warned);
        assert!(episode.started_at.is_none());
    }

    #[test]
    fn successful_slow_admission_closes_its_episode_and_returns_permit() {
        let gate = Arc::new(CommitAdmissionGate::new(
            1,
            CommitAdmissionPolicy {
                warn_after: Duration::from_secs(1),
                timeout: Duration::from_secs(5),
            },
        ));
        let held = gate.acquire(Timestamp(1)).unwrap();
        let waiter = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.acquire(Timestamp(2)).unwrap())
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while gate.episode.lock().waiters == 0 {
            assert!(Instant::now() < deadline, "waiter did not enter admission");
            std::thread::yield_now();
        }
        drop(held);
        let admitted = waiter.join().unwrap();
        assert_eq!(gate.episode.lock().waiters, 0);
        assert!(gate.episode.lock().started_at.is_none());
        assert!(gate.available.is_empty());
        drop(admitted);
        assert_eq!(gate.available.len(), 1);
    }

    #[test]
    fn admission_times_out_and_recovers_without_waiting_forever() {
        let gate = CommitAdmissionGate::new(
            1,
            CommitAdmissionPolicy {
                warn_after: Duration::from_millis(1),
                timeout: Duration::from_millis(10),
            },
        );
        let held = gate.acquire(Timestamp(1)).unwrap();

        let error = match gate.acquire(Timestamp(2)) {
            Ok(_) => panic!("admission unexpectedly succeeded while its only permit was held"),
            Err(error) => error,
        };
        assert!(matches!(error, CommitAdmissionError::Timeout { .. }));
        assert_eq!(gate.episode.lock().waiters, 0);
        assert!(gate.episode.lock().started_at.is_none());

        drop(held);
        assert!(gate.acquire(Timestamp(3)).is_ok());
    }

    fn property_batch(
        version: u64,
        partition: &KvPartition,
        property: &PropertyKey,
        mutation: PreparedPropertyValueMutation,
    ) -> CommitBatch {
        CommitBatch::from_ops(
            version,
            Timestamp(version),
            vec![BatchOp {
                partition: partition.clone(),
                op_type: BatchOpType::PropertyValue(PreparedPropertyValueOp {
                    property: property.clone(),
                    mutation,
                }),
                source: BatchOpSource::Property {
                    relation: "object_propvalues",
                    object: property.obj(),
                    uuid: property.uuid(),
                },
            }],
        )
    }

    #[test]
    fn persistence_barrier_waits_for_transaction() {
        let (_tempdir, database, fjall_db) = test_database();
        let partition = KvPartition::Fjall(
            fjall_db
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let writer = BatchWriter::new(database);

        write(&writer, encoded_batch(1, &partition, b"key", b"value")).unwrap();
        writer.wait_for_version(1).unwrap();

        assert_eq!(writer.completed_version(), 1);
        assert_eq!(
            partition.get(b"key").unwrap().as_deref(),
            Some(&b"value"[..])
        );
    }

    #[test]
    fn publication_versions_are_persisted_in_order() {
        let (_tempdir, database, fjall_db) = test_database();
        let partition = KvPartition::Fjall(
            fjall_db
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let writer = BatchWriter::new(database);

        write(&writer, encoded_batch(2, &partition, b"key", b"newer")).unwrap();
        assert_eq!(writer.completed_version(), 0);

        write(&writer, encoded_batch(1, &partition, b"key", b"older")).unwrap();
        writer.wait_for_version(2).unwrap();

        assert_eq!(
            partition.get(b"key").unwrap().as_deref(),
            Some(&b"newer"[..])
        );
    }

    #[test]
    fn missing_version_fails_shutdown_without_completing_waiters() {
        let (_tempdir, database, fjall_db) = test_database();
        let partition = KvPartition::Fjall(
            fjall_db
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let writer = BatchWriter::new(database);
        write(&writer, encoded_batch(2, &partition, b"key", b"later")).unwrap();
        let (reply, receiver) = oneshot::channel();
        writer
            .sender
            .send(WriterMsg::Barrier {
                through_version: 2,
                reply,
            })
            .unwrap();
        assert!(writer.stop().unwrap_err().contains("gap before version 1"));
        assert!(
            receiver
                .recv()
                .unwrap()
                .unwrap_err()
                .contains("gap before version 1")
        );
        assert_eq!(writer.completed_version(), 0);
        assert!(partition.get(b"key").unwrap().is_none());
    }

    #[test]
    fn duplicate_batches_are_rejected_before_and_after_persistence() {
        let (_tempdir, database, fjall_db) = test_database();
        let partition = KvPartition::Fjall(
            fjall_db
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let mut state = WriterState::new(AHashMap::new(), PROPERTY_VALUE_CHAIN_LIMITS);
        let mut encoder = BatchEncoder::new();
        let batch = || encoded_batch(2, &partition, b"key", b"value");
        state
            .add_batch(BatchWriter::encode_batch(batch(), &mut encoder))
            .unwrap();
        assert!(
            state
                .add_batch(BatchWriter::encode_batch(batch(), &mut encoder))
                .unwrap_err()
                .contains("duplicate persistence batch")
        );
        assert_eq!(state.next_version, 1);
        let (sender, _receiver) = flume::bounded(1);
        let completed = AtomicU64::new(0);
        state
            .add_batch(BatchWriter::encode_batch(
                encoded_batch(1, &partition, b"key", b"first"),
                &mut encoder,
            ))
            .unwrap();
        BatchWriter::persist_ready(&database, &mut state, &completed, &RollupEncoder { sender })
            .unwrap();
        let duplicate =
            BatchWriter::encode_batch(encoded_batch(1, &partition, b"key", b"wrong"), &mut encoder);
        assert!(
            state
                .add_batch(duplicate)
                .unwrap_err()
                .contains("duplicate persistence batch")
        );
        assert_eq!(completed.load(Ordering::Acquire), 2);
        assert_eq!(partition.get(b"key").unwrap().unwrap().as_ref(), b"value");
    }

    #[test]
    fn drop_drains_pending_writes_and_stop_is_repeatable() {
        let (_tempdir, database, fjall_db) = test_database();
        let partition = KvPartition::Fjall(
            fjall_db
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        {
            let writer = BatchWriter::new(database.clone());
            for version in (1..=32).rev() {
                write(
                    &writer,
                    encoded_batch(version, &partition, b"key", &version.to_be_bytes()),
                )
                .unwrap();
            }
        }
        assert_eq!(
            partition.get(b"key").unwrap().unwrap().as_ref(),
            &32_u64.to_be_bytes()
        );
        let writer = Arc::new(BatchWriter::new(database));
        let other = writer.clone();
        let stop = std::thread::spawn(move || other.stop());
        writer.stop().unwrap();
        stop.join().unwrap().unwrap();
        writer.stop().unwrap();
    }

    #[test]
    fn separate_transactions_use_separate_fjall_batches() {
        let (_tempdir, database, fjall_db) = test_database();
        let partition = KvPartition::Fjall(
            fjall_db
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let writer = BatchWriter::new(database);
        let initial_seqno = fjall_db.visible_seqno();

        write(&writer, encoded_batch(1, &partition, b"key", b"first")).unwrap();
        write(&writer, encoded_batch(2, &partition, b"key", b"second")).unwrap();
        writer.wait_for_version(2).unwrap();

        assert_eq!(fjall_db.visible_seqno(), initial_seqno + 2);
        assert_eq!(
            partition.get(b"key").unwrap().as_deref(),
            Some(&b"second"[..])
        );
    }

    #[test]
    fn one_batch_updates_multiple_relations_before_barrier() {
        let (_tempdir, database, fjall_db) = test_database();
        let first = KvPartition::Fjall(
            fjall_db
                .keyspace("first", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let second = KvPartition::Fjall(
            fjall_db
                .keyspace("second", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let writer = BatchWriter::new(database);
        let mut batch = CommitBatch::with_capacity(1, Timestamp(1), 2);
        batch.insert_encoded(first.clone(), b"key".to_vec(), b"first".to_vec());
        batch.insert_encoded(second.clone(), b"key".to_vec(), b"second".to_vec());

        write(&writer, batch).unwrap();
        writer.wait_for_version(1).unwrap();

        assert_eq!(first.get(b"key").unwrap().as_deref(), Some(&b"first"[..]));
        assert_eq!(second.get(b"key").unwrap().as_deref(), Some(&b"second"[..]));
    }

    #[test]
    fn property_appends_roll_up_in_publication_order() {
        let (_tempdir, database, fjall_db) = test_database();
        let partition = KvPartition::Fjall(
            fjall_db
                .keyspace("object_propvalues", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let limits = PropertyValueChainLimits::new(2, usize::MAX);
        let writer = BatchWriter::with_property_value_state(database, AHashMap::new(), limits);
        let property = PropertyKey::new(&Obj::mk_id(42), Uuid::from_u128(7));

        write(
            &writer,
            property_batch(
                2,
                &partition,
                &property,
                PreparedPropertyValueMutation::AppendList {
                    suffix: List::mk_list(&[v_int(2)]),
                    final_value: v_list(&[v_int(1), v_int(2)]),
                },
            ),
        )
        .unwrap();
        write(
            &writer,
            property_batch(
                1,
                &partition,
                &property,
                PreparedPropertyValueMutation::Replace {
                    value: v_list(&[v_int(1)]),
                },
            ),
        )
        .unwrap();

        writer.wait_for_version(2).unwrap();
        let full_record = partition
            .get(&encode_property_value_record_key(&property, 1))
            .unwrap()
            .expect("complete record");
        let append_record = partition
            .get(&encode_property_value_record_key(&property, 2))
            .unwrap()
            .expect("append record");
        let mut reconstructor = PropertyValueReconstructor::new(limits);
        reconstructor.push(1, &full_record).unwrap();
        reconstructor.push(2, &append_record).unwrap();
        let reconstructed = reconstructor.finish().unwrap();
        assert_eq!(reconstructed.value, v_list(&[v_int(1), v_int(2)]));
        assert_eq!(reconstructed.chain.append_count(), 1);
        assert_eq!(
            partition
                .get(&encode_property_value_record_key(&property, 3))
                .unwrap(),
            None
        );

        write(
            &writer,
            property_batch(
                3,
                &partition,
                &property,
                PreparedPropertyValueMutation::AppendList {
                    suffix: List::mk_list(&[v_int(3)]),
                    final_value: v_list(&[v_int(1), v_int(2), v_int(3)]),
                },
            ),
        )
        .unwrap();
        writer.wait_for_version(3).unwrap();
        assert_eq!(
            partition
                .get(&encode_property_value_record_key(&property, 1))
                .unwrap(),
            None
        );
        assert_eq!(
            partition
                .get(&encode_property_value_record_key(&property, 2))
                .unwrap(),
            None
        );
        let record = partition
            .get(&encode_property_value_record_key(&property, 3))
            .unwrap()
            .expect("rollup record");
        let mut reconstructor = PropertyValueReconstructor::new(limits);
        reconstructor.push(3, &record).unwrap();
        let reconstructed = reconstructor.finish().unwrap();
        assert_eq!(reconstructed.logical_timestamp, Timestamp(3));
        assert_eq!(reconstructed.value, v_list(&[v_int(1), v_int(2), v_int(3)]));
        assert_eq!(reconstructed.chain, PropertyValueChain::full(3));
    }

    #[test]
    fn rollup_encoding_does_not_use_the_writer_queue() {
        let (writer_sender, _writer_receiver) = flume::bounded::<WriterMsg>(1);
        let (barrier_reply, _barrier_receiver) = oneshot::channel();
        writer_sender
            .send(WriterMsg::Barrier {
                through_version: 1,
                reply: barrier_reply,
            })
            .unwrap();
        assert!(writer_sender.is_full());

        let (rollup_sender, rollup_receiver) = flume::bounded(1);
        let handle = std::thread::spawn(move || BatchWriter::rollup_encoder_loop(rollup_receiver));
        let encoder = RollupEncoder {
            sender: rollup_sender.clone(),
        };
        let encoded = encoder
            .encode(v_list(&[v_int(1), v_int(2)]), Timestamp(9))
            .unwrap();
        assert!(!encoded.record.is_empty());
        assert!(writer_sender.is_full());

        rollup_sender.send(RollupMsg::Stop).unwrap();
        handle.join().unwrap().unwrap();
    }

    struct FailingValue;

    impl BatchValue for FailingValue {
        fn encode(
            self: Box<Self>,
            _timestamp: Timestamp,
            _encoder: &mut BatchEncoder,
        ) -> Result<ByteView, Error> {
            Err(Error::EncodingFailure)
        }
    }

    #[test]
    fn failed_encoding_does_not_complete_barrier_boundary() {
        let (_tempdir, database, fjall_db) = test_database();
        let partition = KvPartition::Fjall(
            fjall_db
                .keyspace("values", KeyspaceCreateOptions::default)
                .unwrap(),
        );
        let writer = BatchWriter::new(database);
        let mut batch = CommitBatch::with_capacity(2, Timestamp(2), 1);
        batch.insert(partition.clone(), b"key".to_vec(), Box::new(FailingValue));

        write(&writer, batch).unwrap();

        let (reply, receiver) = oneshot::channel();
        writer
            .sender
            .send(WriterMsg::Barrier {
                through_version: 2,
                reply,
            })
            .unwrap();

        write(&writer, encoded_batch(1, &partition, b"other", b"value")).unwrap();
        let error = match receiver.recv_timeout(Duration::from_secs(1)).unwrap() {
            Ok(_) => panic!("barrier unexpectedly succeeded"),
            Err(error) => error,
        };

        assert!(error.contains("failed to encode batch value"));
        assert_eq!(writer.completed_version(), 1);
        assert_eq!(partition.get(b"key").unwrap(), None);
    }

    #[test]
    fn redb_grouped_commits_apply_property_chains_and_rollups_in_order() {
        let tempdir = tempfile::tempdir().unwrap();
        let config = crate::DatabaseConfig {
            backend: crate::DatabaseBackend::Redb,
            redb: crate::RedbConfig {
                cache_size_bytes: 4 * 1024 * 1024,
                durability: crate::RedbDurability::Immediate,
                max_group_commits: 8,
                ..crate::RedbConfig::default()
            },
            ..crate::DatabaseConfig::default()
        };
        let (database, _) = KvDatabase::open(tempdir.path(), &config).unwrap();
        let partition = database
            .open_partition("object_propvalues", None, tempdir.path())
            .unwrap();
        let limits = PropertyValueChainLimits::new(2, usize::MAX);
        let property = PropertyKey::new(&Obj::mk_id(99), Uuid::from_u128(11));

        let mut state = WriterState::new(AHashMap::new(), limits);
        let mut encoder = BatchEncoder::new();
        let (rollup_sender, rollup_receiver) = flume::bounded(1);
        let rollup_handle =
            std::thread::spawn(move || BatchWriter::rollup_encoder_loop(rollup_receiver));
        let rollup = RollupEncoder {
            sender: rollup_sender.clone(),
        };

        // Queue 3 consecutive commits into waiting_batches so persist_ready commits all 3
        // inside a single grouped redb WriteTransaction:
        //   v1: Replace [1]
        //   v2: AppendList [2]
        //   v3: AppendList [3] (exceeds max_records=2 -> foreground rollup to full [1, 2, 3])
        let batches = [
            property_batch(
                1,
                &partition,
                &property,
                PreparedPropertyValueMutation::Replace {
                    value: v_list(&[v_int(1)]),
                },
            ),
            property_batch(
                2,
                &partition,
                &property,
                PreparedPropertyValueMutation::AppendList {
                    suffix: List::mk_list(&[v_int(2)]),
                    final_value: v_list(&[v_int(1), v_int(2)]),
                },
            ),
            property_batch(
                3,
                &partition,
                &property,
                PreparedPropertyValueMutation::AppendList {
                    suffix: List::mk_list(&[v_int(3)]),
                    final_value: v_list(&[v_int(1), v_int(2), v_int(3)]),
                },
            ),
        ];
        for batch in batches {
            state
                .add_batch(BatchWriter::encode_batch(batch, &mut encoder))
                .unwrap();
        }

        let completed = AtomicU64::new(0);
        BatchWriter::persist_ready(&database, &mut state, &completed, &rollup).unwrap();

        assert_eq!(completed.load(Ordering::Acquire), 3);
        assert_eq!(state.next_version, 4);
        assert_eq!(
            state.property_value_chains[&property],
            PropertyValueChain::full(3)
        );
        // Old versions 1 and 2 were deleted by the rollup in the same group; only version 3 exists.
        assert_eq!(
            partition
                .get(&encode_property_value_record_key(&property, 1))
                .unwrap(),
            None
        );
        assert_eq!(
            partition
                .get(&encode_property_value_record_key(&property, 2))
                .unwrap(),
            None
        );
        let record = partition
            .get(&encode_property_value_record_key(&property, 3))
            .unwrap()
            .expect("rolled-up record");
        let mut reconstructor = PropertyValueReconstructor::new(limits);
        reconstructor.push(3, &record).unwrap();
        let reconstructed = reconstructor.finish().unwrap();
        assert_eq!(reconstructed.logical_timestamp, Timestamp(3));
        assert_eq!(reconstructed.value, v_list(&[v_int(1), v_int(2), v_int(3)]));

        rollup_sender.send(RollupMsg::Stop).unwrap();
        rollup_handle.join().unwrap().unwrap();
    }

    #[test]
    fn redb_prepare_failure_commits_valid_prefix_before_failing() {
        let tempdir = tempfile::tempdir().unwrap();
        let config = crate::DatabaseConfig {
            backend: crate::DatabaseBackend::Redb,
            redb: crate::RedbConfig {
                cache_size_bytes: 4 * 1024 * 1024,
                durability: crate::RedbDurability::Immediate,
                max_group_commits: 8,
                sync_interval_ms: 1_000,
            },
            ..crate::DatabaseConfig::default()
        };
        let (database, _) = KvDatabase::open(tempdir.path(), &config).unwrap();
        let values = database
            .open_partition("object_name", None, tempdir.path())
            .unwrap();
        let propvalues = database
            .open_partition("object_propvalues", None, tempdir.path())
            .unwrap();
        let missing_property = PropertyKey::new(&Obj::mk_id(77), Uuid::from_u128(99));

        let mut state = WriterState::new(AHashMap::new(), PROPERTY_VALUE_CHAIN_LIMITS);
        let mut encoder = BatchEncoder::new();
        let (rollup_sender, _rollup_receiver) = flume::bounded(1);
        let rollup = RollupEncoder {
            sender: rollup_sender,
        };

        // Batches 1 and 2 are valid; batch 3 appends to a property with no base full record,
        // which fails during RedbGroupBuilder::try_push_batch.
        state
            .add_batch(BatchWriter::encode_batch(
                encoded_batch(1, &values, b"k1", b"v1"),
                &mut encoder,
            ))
            .unwrap();
        state
            .add_batch(BatchWriter::encode_batch(
                encoded_batch(2, &values, b"k2", b"v2"),
                &mut encoder,
            ))
            .unwrap();
        state
            .add_batch(BatchWriter::encode_batch(
                property_batch(
                    3,
                    &propvalues,
                    &missing_property,
                    PreparedPropertyValueMutation::AppendList {
                        suffix: List::mk_list(&[v_int(1)]),
                        final_value: v_list(&[v_int(1)]),
                    },
                ),
                &mut encoder,
            ))
            .unwrap();

        let completed = AtomicU64::new(0);
        let err =
            BatchWriter::persist_ready(&database, &mut state, &completed, &rollup).unwrap_err();
        assert!(err.contains("has no complete record"));
        assert_eq!(completed.load(Ordering::Acquire), 2);
        assert_eq!(values.get(b"k1").unwrap().as_deref(), Some(&b"v1"[..]));
        assert_eq!(values.get(b"k2").unwrap().as_deref(), Some(&b"v2"[..]));
    }

    #[test]
    fn redb_durability_none_syncs_on_barrier_and_interval() {
        let tempdir = tempfile::tempdir().unwrap();
        let config = crate::DatabaseConfig {
            backend: crate::DatabaseBackend::Redb,
            redb: crate::RedbConfig {
                cache_size_bytes: 4 * 1024 * 1024,
                durability: crate::RedbDurability::None,
                max_group_commits: 8,
                sync_interval_ms: 25,
            },
            ..crate::DatabaseConfig::default()
        };
        let (database, _) = KvDatabase::open(tempdir.path(), &config).unwrap();
        let values = database
            .open_partition("object_name", None, tempdir.path())
            .unwrap();
        let mut state = WriterState::new(AHashMap::new(), PROPERTY_VALUE_CHAIN_LIMITS);
        let mut encoder = BatchEncoder::new();
        let (rollup_sender, _rollup_receiver) = flume::bounded(1);
        let rollup = RollupEncoder {
            sender: rollup_sender,
        };
        let completed = AtomicU64::new(0);

        // First commit within sync_interval stays unsynced.
        state
            .add_batch(BatchWriter::encode_batch(
                encoded_batch(1, &values, b"k", b"v1"),
                &mut encoder,
            ))
            .unwrap();
        BatchWriter::persist_ready(&database, &mut state, &completed, &rollup).unwrap();
        assert!(state.has_unsynced_redb_writes);
        assert_eq!(state.unsynced_redb_groups, 1);

        // A barrier forces a durable sync.
        let (reply, barrier_rx) = oneshot::channel();
        BatchWriter::handle_message(
            &database,
            WriterMsg::Barrier {
                through_version: 1,
                reply,
            },
            &mut state,
            completed.load(Ordering::Acquire),
        )
        .unwrap();
        barrier_rx.recv().unwrap().unwrap();
        assert!(!state.has_unsynced_redb_writes);
        assert_eq!(state.unsynced_redb_groups, 0);

        // Another commit after sleeping past sync_interval promotes directly to durable.
        std::thread::sleep(Duration::from_millis(35));
        state
            .add_batch(BatchWriter::encode_batch(
                encoded_batch(2, &values, b"k", b"v2"),
                &mut encoder,
            ))
            .unwrap();
        BatchWriter::persist_ready(&database, &mut state, &completed, &rollup).unwrap();
        assert!(!state.has_unsynced_redb_writes);
        assert_eq!(state.unsynced_redb_groups, 0);
    }
}

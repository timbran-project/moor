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

use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use eyre::{Result, bail};
use moor_common::{
    model::{
        CommitResult, WorldStateCountOp, WorldStateError, WorldStateSource, WorldStateTimerOp,
    },
    util::estimated_total_nanos,
};
use moor_db::{Database, DatabaseConfig, DatabaseRelation, TxDB, db_counters};
use moor_model_checker::bench_common::calculate_percentiles;
use moor_var::v_str;
use planus::Builder;
use rand::{RngExt, SeedableRng, rngs::SmallRng};

use super::{
    metrics::{
        SampleRow, ScenarioReport, bytes_to_mib, dir_size_bytes, encoded_var_size,
        measure_live_payload, sample_proc_io, sample_proc_mem, sync_dir_tree,
    },
    world::{
        WorkloadTargets, make_bg_payload, make_hot_payload, parse_hot_payload_header,
        reopen_and_verify, wizard,
    },
};

#[derive(Clone, Debug)]
pub struct ScenarioParams {
    pub profile: String,
    pub fjall_propval_memtable_mb: u64,
    pub seed: u64,
    pub concurrency: usize,
    pub hot_value_bytes: usize,
    pub unthrottled: bool,
    pub hot_mb_per_min: f64,
    pub bg_commits_per_sec: f64,
    pub bg_value_max_bytes: Option<usize>,
    pub duration_secs: Option<u64>,
    pub total_write_bytes: Option<u64>,
    pub bg_writes_per_hot: usize,
    pub snapshot_cycles: usize,
    pub snapshot_hold_ms: u64,
    pub compact_bloat_bytes: u64,
    pub sample_interval_ms: u64,
    pub settle_timeout_ms: u64,
}

impl ScenarioParams {
    pub fn rate_mode_label(&self) -> String {
        if self.unthrottled {
            "unthrottled".to_string()
        } else {
            format!(
                "{:.1} MiB/min hot, {:.1}/s bg",
                self.hot_mb_per_min, self.bg_commits_per_sec
            )
        }
    }

    fn hot_rewrite_interval(&self) -> Option<Duration> {
        if self.unthrottled || self.hot_mb_per_min <= 0.0 {
            return None;
        }
        let hot_mib = self.hot_value_bytes as f64 / (1024.0 * 1024.0);
        let mib_per_sec = self.hot_mb_per_min / 60.0;
        let secs = (hot_mib / mib_per_sec).max(0.001);
        Some(Duration::from_secs_f64(secs))
    }

    fn bg_commit_interval_per_worker(&self) -> Option<Duration> {
        if self.unthrottled || self.bg_commits_per_sec <= 0.0 {
            return None;
        }
        let per_worker_rate = self.bg_commits_per_sec / (self.concurrency.max(1) as f64);
        let secs = (1.0 / per_worker_rate).max(0.0005);
        Some(Duration::from_secs_f64(secs))
    }
}

#[derive(Debug)]
struct SamplerState {
    samples: Vec<SampleRow>,
    disk_bytes_peak: u64,
    rss_peak_bytes: u64,
    vm_hwm_bytes: u64,
    pending_commits_peak: usize,
    pending_bytes_peak: u64,
    write_buffer_peak_bytes: u64,
    journal_count_peak: usize,
}

struct SamplerHandle {
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
    state: Arc<Mutex<SamplerState>>,
}

impl SamplerHandle {
    #[allow(clippy::too_many_arguments)]
    fn start(
        db: TxDB,
        db_path: &Path,
        profile: String,
        scenario: String,
        commits: Arc<AtomicU64>,
        logical_written: Arc<AtomicU64>,
        io_start_write: u64,
        io_start_wchar: u64,
        interval: Duration,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(SamplerState {
            samples: Vec::new(),
            disk_bytes_peak: 0,
            rss_peak_bytes: 0,
            vm_hwm_bytes: 0,
            pending_commits_peak: 0,
            pending_bytes_peak: 0,
            write_buffer_peak_bytes: 0,
            journal_count_peak: 0,
        }));
        let stop_clone = stop.clone();
        let state_clone = state.clone();
        let path_owned = db_path.to_path_buf();
        let started = Instant::now();
        let counters = db_counters();
        let bw_bp_start = counters
            .counters
            .get(WorldStateCountOp::BatchWriterBackpressure);
        let timeout_start = counters.counters.get(WorldStateCountOp::CommitQueueTimeout);
        let maint_start = db.storage_maintenance_stats().unwrap_or_default();

        let join = thread::spawn(move || {
            loop {
                record_sample(
                    &db,
                    &path_owned,
                    &profile,
                    &scenario,
                    started.elapsed().as_secs_f64(),
                    commits.load(Ordering::Relaxed),
                    logical_written.load(Ordering::Relaxed),
                    io_start_write,
                    io_start_wchar,
                    bw_bp_start,
                    timeout_start,
                    maint_start.wal_apply_cycles,
                    &state_clone,
                );
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(interval);
            }
        });

        Self {
            stop,
            join: Some(join),
            state,
        }
    }

    fn finish(mut self) -> SamplerState {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
        Arc::try_unwrap(self.state)
            .expect("sampler thread finished")
            .into_inner()
            .expect("sampler lock poisoned")
    }
}

#[allow(clippy::too_many_arguments)]
fn record_sample(
    db: &TxDB,
    db_path: &Path,
    profile: &str,
    scenario: &str,
    elapsed_s: f64,
    commits: u64,
    logical_written: u64,
    io_start_write: u64,
    io_start_wchar: u64,
    bw_bp_start: isize,
    timeout_start: isize,
    wal_apply_cycles_start: u64,
    state: &Mutex<SamplerState>,
) {
    let mem = sample_proc_mem();
    let io_now = sample_proc_io();
    let dir_disk = dir_size_bytes(db_path);
    let maint = db.storage_maintenance_stats().unwrap_or_default();
    let counters = db_counters();
    let bw_bp = counters
        .counters
        .get(WorldStateCountOp::BatchWriterBackpressure)
        .saturating_sub(bw_bp_start)
        .max(0) as u64;
    let commit_timeouts = counters
        .counters
        .get(WorldStateCountOp::CommitQueueTimeout)
        .saturating_sub(timeout_start)
        .max(0) as u64;

    let mut guard = state.lock().expect("sampler lock poisoned");
    guard.disk_bytes_peak = guard.disk_bytes_peak.max(dir_disk).max(maint.disk_bytes);
    guard.rss_peak_bytes = guard.rss_peak_bytes.max(mem.vm_rss_bytes);
    guard.vm_hwm_bytes = guard.vm_hwm_bytes.max(mem.vm_hwm_bytes);
    guard.pending_commits_peak = guard.pending_commits_peak.max(maint.pending_commits);
    guard.pending_bytes_peak = guard.pending_bytes_peak.max(maint.pending_bytes);
    guard.write_buffer_peak_bytes = guard.write_buffer_peak_bytes.max(maint.write_buffer_bytes);
    guard.journal_count_peak = guard.journal_count_peak.max(maint.journal_count);
    guard.samples.push(SampleRow {
        profile: profile.to_string(),
        scenario: scenario.to_string(),
        elapsed_s,
        commits,
        logical_written_mb: bytes_to_mib(logical_written),
        vm_rss_mb: bytes_to_mib(mem.vm_rss_bytes),
        vm_hwm_mb: bytes_to_mib(mem.vm_hwm_bytes),
        pending_commits: maint.pending_commits,
        pending_mb: bytes_to_mib(maint.pending_bytes),
        dir_disk_mb: bytes_to_mib(dir_disk),
        store_disk_mb: bytes_to_mib(maint.disk_bytes),
        write_buf_mb: bytes_to_mib(maint.write_buffer_bytes),
        journals: maint.journal_count,
        journal_mb: bytes_to_mib(maint.journal_bytes),
        flushes: maint.outstanding_flushes,
        compactions: maint.compactions_completed,
        io_write_mb: bytes_to_mib(io_now.write_bytes.saturating_sub(io_start_write)),
        io_wchar_mb: bytes_to_mib(io_now.wchar_bytes.saturating_sub(io_start_wchar)),
        wal_apply_cycles: maint
            .wal_apply_cycles
            .saturating_sub(wal_apply_cycles_start),
        wal_last_apply_ms: maint.wal_last_apply_duration.as_secs_f64() * 1000.0,
        wal_max_apply_ms: maint.wal_max_apply_duration.as_secs_f64() * 1000.0,
        wal_last_apply_keys: maint.wal_last_apply_keys,
        wal_last_apply_mb: bytes_to_mib(maint.wal_last_apply_bytes),
        wal_unapplied_mb: bytes_to_mib(maint.wal_unapplied_bytes),
        bw_backpressure: bw_bp,
        commit_timeouts,
    });
}

/// Drain persistence, wait for background storage maintenance (flushes/compactions) to go
/// idle up to `timeout`, and sync the DB directory tree so rest-state RSS, disk, and
/// `/proc/self/io` `write_bytes` reflect settled storage rather than in-flight backlog.
fn wait_for_storage_rest(db: &TxDB, db_path: &Path, timeout: Duration) -> Result<Duration> {
    let started = Instant::now();
    db.wait_for_persistence()?;
    sync_dir_tree(db_path)?;

    while started.elapsed() < timeout {
        let maint = db.storage_maintenance_stats().unwrap_or_default();
        if !maint.is_active() && maint.pending_commits == 0 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    // Final sync after any background flush/compaction completes so writeback is counted.
    sync_dir_tree(db_path)?;
    Ok(started.elapsed())
}

fn sleep_until_or_stop(target: Instant, stop: &AtomicBool, deadline: Option<Instant>) {
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        if now >= target {
            return;
        }
        if let Some(dl) = deadline
            && now >= dl
        {
            return;
        }
        let step = target
            .saturating_duration_since(now)
            .min(Duration::from_millis(50));
        thread::sleep(step);
    }
}

fn should_stop_workload(
    stop: &AtomicBool,
    deadline: Option<Instant>,
    target_bytes: Option<u64>,
    logical_written: &AtomicU64,
) -> bool {
    if stop.load(Ordering::Relaxed) {
        return true;
    }
    if let Some(dl) = deadline
        && Instant::now() >= dl
    {
        return true;
    }
    if let Some(limit) = target_bytes
        && logical_written.load(Ordering::Relaxed) >= limit
    {
        return true;
    }
    false
}

fn is_timeout_error(err: &WorldStateError) -> bool {
    match err {
        WorldStateError::DatabaseError(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("timed out") || lower.contains("timeout")
        }
        _ => false,
    }
}

/// Commit a single property write with conflict retry and timeout accounting.
/// Returns `Ok(Some((commit_latency, encoded_bytes)))` on success, or `Ok(None)` if
/// the commit timed out under storage backpressure.
fn commit_property_write(
    db: &TxDB,
    obj: moor_var::Obj,
    prop: moor_var::Symbol,
    value: &moor_var::Var,
    builder: &mut Builder,
    conflicts: &AtomicU64,
    timeouts: &AtomicU64,
) -> Result<Option<(Duration, u64)>> {
    let encoded_bytes = encoded_var_size(builder, value)?;
    loop {
        let started = Instant::now();
        let mut tx = db.new_world_state()?;
        tx.update_property(&wizard(), &obj, prop, value)?;
        match tx.commit() {
            Ok(CommitResult::Success { .. }) => {
                return Ok(Some((started.elapsed(), encoded_bytes)));
            }
            Ok(CommitResult::ConflictRetry { .. }) => {
                conflicts.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            Err(err) if is_timeout_error(&err) => {
                timeouts.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Spawn rate-limited or unthrottled writer threads sharing `stop`, `deadline`, and `target_bytes`.
#[allow(clippy::too_many_arguments)]
fn spawn_workload_writers(
    db: &TxDB,
    targets: &WorkloadTargets,
    params: &ScenarioParams,
    stop: Arc<AtomicBool>,
    deadline: Option<Instant>,
    target_bytes: Option<u64>,
    commits: Arc<AtomicU64>,
    conflicts: Arc<AtomicU64>,
    timeouts: Arc<AtomicU64>,
    logical_written: Arc<AtomicU64>,
    slot_gens: Arc<Vec<AtomicU64>>,
    seed_salt: u64,
) -> Vec<thread::JoinHandle<Result<Vec<Duration>>>> {
    let mut handles = Vec::new();

    if params.unthrottled {
        for worker_id in 0..params.concurrency {
            let db = db.clone();
            let targets = targets.clone();
            let stop = stop.clone();
            let commits = commits.clone();
            let conflicts = conflicts.clone();
            let timeouts = timeouts.clone();
            let logical_written = logical_written.clone();
            let slot_gens = slot_gens.clone();
            let params = params.clone();

            handles.push(thread::spawn(move || -> Result<Vec<Duration>> {
                let mut rng = SmallRng::seed_from_u64(
                    params.seed ^ seed_salt ^ ((worker_id as u64 + 1) * 0x9e37),
                );
                let mut builder = Builder::new();
                let mut latencies = Vec::new();
                let mut bg_gen = seed_salt.wrapping_add(1);

                while !should_stop_workload(&stop, deadline, target_bytes, &logical_written) {
                    let slot = if targets.hot_props.len() >= params.concurrency {
                        (worker_id + rng.random_range(0..targets.hot_props.len()))
                            % targets.hot_props.len()
                    } else {
                        rng.random_range(0..targets.hot_props.len())
                    };
                    let generation = slot_gens[slot].fetch_add(1, Ordering::Relaxed);
                    let payload =
                        make_hot_payload(slot, generation, params.seed, params.hot_value_bytes);
                    let val = v_str(&payload);
                    if let Some((lat, bytes)) = commit_property_write(
                        &db,
                        targets.carrier_obj,
                        targets.hot_props[slot],
                        &val,
                        &mut builder,
                        &conflicts,
                        &timeouts,
                    )? {
                        commits.fetch_add(1, Ordering::Relaxed);
                        logical_written.fetch_add(bytes, Ordering::Relaxed);
                        latencies.push(lat);
                    }

                    for _ in 0..params.bg_writes_per_hot {
                        if should_stop_workload(&stop, deadline, target_bytes, &logical_written) {
                            break;
                        }
                        let bg_idx = rng.random_range(0..targets.bg_props.len());
                        let (bg_obj, bg_prop) = targets.bg_props[bg_idx];
                        let bg_size = pick_bg_size(bg_idx, params.bg_value_max_bytes);
                        let bg_val = v_str(&make_bg_payload(bg_idx, bg_gen, params.seed, bg_size));
                        bg_gen += 1;
                        if let Some((lat, bytes)) = commit_property_write(
                            &db,
                            bg_obj,
                            bg_prop,
                            &bg_val,
                            &mut builder,
                            &conflicts,
                            &timeouts,
                        )? {
                            commits.fetch_add(1, Ordering::Relaxed);
                            logical_written.fetch_add(bytes, Ordering::Relaxed);
                            latencies.push(lat);
                        }
                    }
                }
                Ok(latencies)
            }));
        }
        return handles;
    }

    // Rate-limited mode: one paced hot-value writer (MB/min) + `concurrency` paced background
    // writers (commits/sec total).
    if let Some(hot_interval) = params.hot_rewrite_interval() {
        let db = db.clone();
        let targets = targets.clone();
        let stop = stop.clone();
        let commits = commits.clone();
        let conflicts = conflicts.clone();
        let timeouts = timeouts.clone();
        let logical_written = logical_written.clone();
        let slot_gens = slot_gens.clone();
        let params = params.clone();

        handles.push(thread::spawn(move || -> Result<Vec<Duration>> {
            let mut builder = Builder::new();
            let mut latencies = Vec::new();
            let mut next_slot = 0usize;
            let mut next_tick = Instant::now();

            while !should_stop_workload(&stop, deadline, target_bytes, &logical_written) {
                sleep_until_or_stop(next_tick, &stop, deadline);
                if should_stop_workload(&stop, deadline, target_bytes, &logical_written) {
                    break;
                }
                let slot = next_slot % targets.hot_props.len();
                next_slot = next_slot.wrapping_add(1);
                let generation = slot_gens[slot].fetch_add(1, Ordering::Relaxed);
                let payload =
                    make_hot_payload(slot, generation, params.seed, params.hot_value_bytes);
                let val = v_str(&payload);
                if let Some((lat, bytes)) = commit_property_write(
                    &db,
                    targets.carrier_obj,
                    targets.hot_props[slot],
                    &val,
                    &mut builder,
                    &conflicts,
                    &timeouts,
                )? {
                    commits.fetch_add(1, Ordering::Relaxed);
                    logical_written.fetch_add(bytes, Ordering::Relaxed);
                    latencies.push(lat);
                }
                next_tick = (next_tick + hot_interval).max(Instant::now());
            }
            Ok(latencies)
        }));
    }

    if let Some(bg_interval) = params.bg_commit_interval_per_worker() {
        for worker_id in 0..params.concurrency {
            let db = db.clone();
            let targets = targets.clone();
            let stop = stop.clone();
            let commits = commits.clone();
            let conflicts = conflicts.clone();
            let timeouts = timeouts.clone();
            let logical_written = logical_written.clone();
            let seed = params.seed;
            let bg_value_max_bytes = params.bg_value_max_bytes;

            handles.push(thread::spawn(move || -> Result<Vec<Duration>> {
                let mut rng =
                    SmallRng::seed_from_u64(seed ^ seed_salt ^ ((worker_id as u64 + 31) * 0x517c));
                let mut builder = Builder::new();
                let mut latencies = Vec::new();
                let mut bg_gen = seed_salt.wrapping_add(1);
                // Stagger start slightly across workers to smooth commit arrival.
                let stagger = bg_interval.mul_f64(worker_id as f64 / 4.0);
                let mut next_tick = Instant::now() + stagger.min(Duration::from_millis(200));

                while !should_stop_workload(&stop, deadline, target_bytes, &logical_written) {
                    sleep_until_or_stop(next_tick, &stop, deadline);
                    if should_stop_workload(&stop, deadline, target_bytes, &logical_written) {
                        break;
                    }
                    let bg_idx = rng.random_range(0..targets.bg_props.len());
                    let (bg_obj, bg_prop) = targets.bg_props[bg_idx];
                    let bg_size = pick_bg_size(bg_idx, bg_value_max_bytes);
                    let bg_val = v_str(&make_bg_payload(bg_idx, bg_gen, seed, bg_size));
                    bg_gen += 1;
                    if let Some((lat, bytes)) = commit_property_write(
                        &db,
                        bg_obj,
                        bg_prop,
                        &bg_val,
                        &mut builder,
                        &conflicts,
                        &timeouts,
                    )? {
                        commits.fetch_add(1, Ordering::Relaxed);
                        logical_written.fetch_add(bytes, Ordering::Relaxed);
                        latencies.push(lat);
                    }
                    next_tick = (next_tick + bg_interval).max(Instant::now());
                }
                Ok(latencies)
            }));
        }
    }

    handles
}

fn pick_bg_size(bg_idx: usize, max_bytes: Option<usize>) -> usize {
    if let Some(cap) = max_bytes {
        let cap = cap.max(64);
        match bg_idx % 3 {
            0 => (cap / 4).max(64),
            1 => (cap / 2).max(64),
            _ => cap,
        }
    } else {
        match bg_idx % 3 {
            0 => 256,
            1 => 2048,
            _ => 16 * 1024,
        }
    }
}

/// Scenario 4: Repeated single-element list appends across `targets.list_props`.
/// Exercises suffix-only WAL records vs LSM/redb append chains and rollups.
pub fn run_list_append(
    db: TxDB,
    db_path: &Path,
    db_config: &DatabaseConfig,
    targets: &WorkloadTargets,
    params: &ScenarioParams,
) -> Result<(TxDB, ScenarioReport, Vec<SampleRow>)> {
    let _ = wait_for_storage_rest(
        &db,
        db_path,
        Duration::from_millis(params.settle_timeout_ms),
    )?;

    let counters = db_counters();
    let bw_bp_start = counters
        .counters
        .get(WorldStateCountOp::BatchWriterBackpressure);
    let bw_block_start = estimated_total_nanos(
        &counters.timers_rare,
        WorldStateTimerOp::BatchWriterBackpressureBlock,
    );
    let maint_start = db.storage_maintenance_stats().unwrap_or_default();
    let rss_baseline = sample_proc_mem().vm_rss_bytes;
    let disk_start = dir_size_bytes(db_path);
    let io_start = sample_proc_io();

    let stop = Arc::new(AtomicBool::new(false));
    let commits = Arc::new(AtomicU64::new(0));
    let conflicts = Arc::new(AtomicU64::new(0));
    let timeouts = Arc::new(AtomicU64::new(0));
    let logical_written = Arc::new(AtomicU64::new(0));

    let sampler = SamplerHandle::start(
        db.clone(),
        db_path,
        params.profile.clone(),
        "list-append".to_string(),
        commits.clone(),
        logical_written.clone(),
        io_start.write_bytes,
        io_start.wchar_bytes,
        Duration::from_millis(params.sample_interval_ms),
    );

    let started = Instant::now();
    let deadline = params
        .duration_secs
        .map(|s| started + Duration::from_secs(s));
    let interval = params.bg_commit_interval_per_worker();
    let mut handles = Vec::with_capacity(params.concurrency);
    for worker_id in 0..params.concurrency {
        let db = db.clone();
        let targets = targets.clone();
        let stop = stop.clone();
        let commits = commits.clone();
        let conflicts = conflicts.clone();
        let timeouts = timeouts.clone();
        let logical_written = logical_written.clone();
        let seed = params.seed;
        handles.push(thread::spawn(move || -> Result<Vec<Duration>> {
            let mut rng = SmallRng::seed_from_u64(seed ^ ((worker_id as u64 + 7) * 0x9e37));
            let mut builder = Builder::new();
            let mut latencies = Vec::new();
            let mut seq = 0u64;
            let mut next_tick = Instant::now();

            while !should_stop_workload(&stop, deadline, None, &logical_written) {
                if let Some(iv) = interval {
                    sleep_until_or_stop(next_tick, &stop, deadline);
                    if should_stop_workload(&stop, deadline, None, &logical_written) {
                        break;
                    }
                    next_tick = (next_tick + iv).max(Instant::now());
                }
                let list_idx = rng.random_range(0..targets.list_props.len());
                let prop = targets.list_props[list_idx];
                let item = v_str(&format!(
                    "item-w{worker_id}-s{seq:08}-{}",
                    make_bg_payload(list_idx, seq, seed, 48)
                ));
                seq += 1;

                let op_started = Instant::now();
                for _attempt in 0..64 {
                    let mut tx = db.new_world_state()?;
                    let cur = tx.retrieve_property(&wizard(), &targets.carrier_obj, prop)?;
                    let next = cur
                        .push(&item)
                        .map_err(|e| eyre::eyre!("list push failed: {e}"))?;
                    tx.update_property(&wizard(), &targets.carrier_obj, prop, &next)?;
                    match tx.commit() {
                        Ok(CommitResult::Success { .. }) => {
                            let bytes = encoded_var_size(&mut builder, &item)?;
                            commits.fetch_add(1, Ordering::Relaxed);
                            logical_written.fetch_add(bytes, Ordering::Relaxed);
                            latencies.push(op_started.elapsed());
                            break;
                        }
                        Ok(CommitResult::ConflictRetry { .. }) => {
                            conflicts.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        Err(err) if is_timeout_error(&err) => {
                            timeouts.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            Ok(latencies)
        }));
    }

    let mut all_latencies = Vec::new();
    for h in handles {
        all_latencies.extend(h.join().map_err(|_| eyre::eyre!("worker panicked"))??);
    }

    let elapsed = started.elapsed();
    let settle_elapsed = wait_for_storage_rest(
        &db,
        db_path,
        Duration::from_millis(params.settle_timeout_ms),
    )?;
    let sampler_state = sampler.finish();
    let mem_rest = sample_proc_mem();
    let io_end = sample_proc_io();
    let maint_rest = db.storage_maintenance_stats().unwrap_or_default();
    let disk_rest = dir_size_bytes(db_path);
    let live = measure_live_payload(&db)?;

    let bw_bp = counters
        .counters
        .get(WorldStateCountOp::BatchWriterBackpressure)
        .saturating_sub(bw_bp_start)
        .max(0) as u64;
    let bw_block_ns = estimated_total_nanos(
        &counters.timers_rare,
        WorldStateTimerOp::BatchWriterBackpressureBlock,
    )
    .saturating_sub(bw_block_start);

    let (reopened, reopen_elapsed, verified) = reopen_and_verify(db, db_path, db_config, targets)?;

    let report = build_report(
        params,
        "list-append",
        elapsed,
        settle_elapsed,
        reopen_elapsed,
        commits.load(Ordering::Relaxed),
        conflicts.load(Ordering::Relaxed),
        timeouts.load(Ordering::Relaxed),
        all_latencies,
        logical_written.load(Ordering::Relaxed),
        live.live_encoded_bytes,
        io_end.write_bytes.saturating_sub(io_start.write_bytes),
        io_end.wchar_bytes.saturating_sub(io_start.wchar_bytes),
        io_end
            .cancelled_write_bytes
            .saturating_sub(io_start.cancelled_write_bytes),
        disk_start,
        sampler_state.disk_bytes_peak.max(disk_rest),
        disk_rest,
        maint_rest.disk_bytes,
        rss_baseline,
        sampler_state.rss_peak_bytes.max(mem_rest.vm_rss_bytes),
        mem_rest.vm_rss_bytes,
        sampler_state.vm_hwm_bytes.max(mem_rest.vm_hwm_bytes),
        sampler_state
            .pending_commits_peak
            .max(maint_rest.pending_commits),
        sampler_state
            .pending_bytes_peak
            .max(maint_rest.pending_bytes),
        maint_rest.pending_commits,
        maint_rest.pending_bytes,
        sampler_state
            .write_buffer_peak_bytes
            .max(maint_rest.write_buffer_bytes),
        maint_rest.write_buffer_bytes,
        sampler_state
            .journal_count_peak
            .max(maint_rest.journal_count),
        maint_rest.journal_count,
        maint_rest
            .compactions_completed
            .saturating_sub(maint_start.compactions_completed),
        bw_bp,
        bw_block_ns as f64 / 1_000_000.0,
        maint_rest
            .wal_apply_cycles
            .saturating_sub(maint_start.wal_apply_cycles),
        maint_rest.wal_max_apply_duration.as_secs_f64() * 1000.0,
        maint_rest
            .wal_total_apply_keys
            .saturating_sub(maint_start.wal_total_apply_keys),
        maint_rest
            .wal_total_apply_bytes
            .saturating_sub(maint_start.wal_total_apply_bytes),
        0,
        Vec::new(),
        None,
        None,
        None,
        verified,
    );

    Ok((reopened, report, sampler_state.samples))
}

/// Scenario 0: Cold startup / open + full snapshot export timing + baseline memory & disk.
pub fn run_startup(
    db: TxDB,
    db_path: &Path,
    db_config: &DatabaseConfig,
    targets: &WorkloadTargets,
    params: &ScenarioParams,
    initial_open_duration: Duration,
) -> Result<(TxDB, ScenarioReport, Vec<SampleRow>)> {
    let settle_elapsed = wait_for_storage_rest(
        &db,
        db_path,
        Duration::from_millis(params.settle_timeout_ms),
    )?;

    let rss_baseline = sample_proc_mem().vm_rss_bytes;
    let io_before = sample_proc_io();
    let disk_start = dir_size_bytes(db_path);

    let export_started = Instant::now();
    let live = measure_live_payload(&db)?;
    let export_elapsed = export_started.elapsed();

    let mem_rest = sample_proc_mem();
    let maint = db.storage_maintenance_stats().unwrap_or_default();
    let disk_rest = dir_size_bytes(db_path);
    let io_after = sample_proc_io();

    let (reopened, reopen_elapsed, verified) = reopen_and_verify(db, db_path, db_config, targets)?;

    let space_amp_rest = if live.live_encoded_bytes > 0 {
        disk_rest as f64 / live.live_encoded_bytes as f64
    } else {
        0.0
    };

    let report = ScenarioReport {
        profile: params.profile.clone(),
        scenario: "startup".to_string(),
        rate_mode: params.rate_mode_label(),
        fjall_propval_memtable_mb: params.fjall_propval_memtable_mb,
        duration_s: (initial_open_duration + export_elapsed).as_secs_f64(),
        settle_ms: settle_elapsed.as_secs_f64() * 1000.0,
        startup_open_ms: Some(initial_open_duration.as_secs_f64() * 1000.0),
        startup_export_ms: Some(export_elapsed.as_secs_f64() * 1000.0),
        reopen_ms: reopen_elapsed.as_secs_f64() * 1000.0,
        commits: 0,
        conflicts: 0,
        commit_timeouts: 0,
        commits_per_sec: 0.0,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        max_ms: 0.0,
        logical_written_bytes: 0,
        live_encoded_bytes: live.live_encoded_bytes,
        io_write_bytes: io_after.write_bytes.saturating_sub(io_before.write_bytes),
        io_wchar_bytes: io_after.wchar_bytes.saturating_sub(io_before.wchar_bytes),
        io_cancelled_write_bytes: io_after
            .cancelled_write_bytes
            .saturating_sub(io_before.cancelled_write_bytes),
        write_amp_disk: 0.0,
        write_amp_wchar: 0.0,
        disk_bytes_start: disk_start,
        disk_bytes_peak: disk_rest.max(maint.disk_bytes),
        disk_bytes_rest: disk_rest,
        store_disk_bytes_rest: maint.disk_bytes,
        space_amp_peak: space_amp_rest,
        space_amp_rest,
        rss_baseline_bytes: rss_baseline,
        rss_peak_bytes: mem_rest.vm_rss_bytes.max(rss_baseline),
        rss_rest_bytes: mem_rest.vm_rss_bytes,
        vm_hwm_bytes: mem_rest.vm_hwm_bytes,
        pending_commits_peak: maint.pending_commits,
        pending_bytes_peak: maint.pending_bytes,
        pending_commits_rest: maint.pending_commits,
        pending_bytes_rest: maint.pending_bytes,
        write_buffer_peak_bytes: maint.write_buffer_bytes,
        write_buffer_rest_bytes: maint.write_buffer_bytes,
        journal_count_peak: maint.journal_count,
        journal_count_rest: maint.journal_count,
        compactions_completed: maint.compactions_completed,
        bw_backpressure: 0,
        bw_block_ms: 0.0,
        wal_apply_cycles: maint.wal_apply_cycles,
        wal_max_apply_ms: maint.wal_max_apply_duration.as_secs_f64() * 1000.0,
        wal_total_apply_keys: maint.wal_total_apply_keys,
        wal_total_apply_bytes: maint.wal_total_apply_bytes,
        snapshots_taken: 1,
        snapshot_p95_ms: export_elapsed.as_secs_f64() * 1000.0,
        snapshot_max_ms: export_elapsed.as_secs_f64() * 1000.0,
        compact_duration_ms: None,
        compact_reclaimed_bytes: None,
        compact_active_snapshot_error_clean: None,
        verified_reopen: verified,
    };

    Ok((reopened, report, Vec::new()))
}

/// Scenario 1 (#522, #523): Sustained overwrites of hot multi-MB values + background writes
/// measuring steady-state write amp, space amp, peak & rest RSS, backlog, and page reuse.
pub fn run_overwrite_bloat(
    db: TxDB,
    db_path: &Path,
    db_config: &DatabaseConfig,
    targets: &WorkloadTargets,
    params: &ScenarioParams,
) -> Result<(TxDB, ScenarioReport, Vec<SampleRow>)> {
    let _ = wait_for_storage_rest(
        &db,
        db_path,
        Duration::from_millis(params.settle_timeout_ms),
    )?;

    let counters = db_counters();
    let bw_bp_start = counters
        .counters
        .get(WorldStateCountOp::BatchWriterBackpressure);
    let bw_block_start = estimated_total_nanos(
        &counters.timers_rare,
        WorldStateTimerOp::BatchWriterBackpressureBlock,
    );
    let maint_start = db.storage_maintenance_stats().unwrap_or_default();
    let rss_baseline = sample_proc_mem().vm_rss_bytes;
    let io_start = sample_proc_io();
    let disk_start = dir_size_bytes(db_path);

    let stop = Arc::new(AtomicBool::new(false));
    let commits = Arc::new(AtomicU64::new(0));
    let conflicts = Arc::new(AtomicU64::new(0));
    let timeouts = Arc::new(AtomicU64::new(0));
    let logical_written = Arc::new(AtomicU64::new(0));
    let slot_gens: Arc<Vec<AtomicU64>> = Arc::new(
        (0..targets.hot_props.len())
            .map(|_| AtomicU64::new(1))
            .collect(),
    );

    let sampler = SamplerHandle::start(
        db.clone(),
        db_path,
        params.profile.clone(),
        "overwrite-bloat".to_string(),
        commits.clone(),
        logical_written.clone(),
        io_start.write_bytes,
        io_start.wchar_bytes,
        Duration::from_millis(params.sample_interval_ms),
    );

    let started = Instant::now();
    let deadline = params
        .duration_secs
        .map(|s| started + Duration::from_secs(s));
    let handles = spawn_workload_writers(
        &db,
        targets,
        params,
        stop,
        deadline,
        params.total_write_bytes,
        commits.clone(),
        conflicts.clone(),
        timeouts.clone(),
        logical_written.clone(),
        slot_gens,
        0x1111,
    );

    let mut all_latencies = Vec::new();
    for h in handles {
        let worker_lats = h.join().map_err(|_| eyre::eyre!("worker panicked"))??;
        all_latencies.extend(worker_lats);
    }

    let elapsed = started.elapsed();
    let settle_elapsed = wait_for_storage_rest(
        &db,
        db_path,
        Duration::from_millis(params.settle_timeout_ms),
    )?;

    let sampler_state = sampler.finish();
    let mem_rest = sample_proc_mem();
    let io_end = sample_proc_io();
    let maint_rest = db.storage_maintenance_stats().unwrap_or_default();
    let disk_rest = dir_size_bytes(db_path);
    let live = measure_live_payload(&db)?;

    let bw_bp = counters
        .counters
        .get(WorldStateCountOp::BatchWriterBackpressure)
        .saturating_sub(bw_bp_start)
        .max(0) as u64;
    let bw_block_ns = estimated_total_nanos(
        &counters.timers_rare,
        WorldStateTimerOp::BatchWriterBackpressureBlock,
    )
    .saturating_sub(bw_block_start);

    let (reopened, reopen_elapsed, verified) = reopen_and_verify(db, db_path, db_config, targets)?;

    let report = build_report(
        params,
        "overwrite-bloat",
        elapsed,
        settle_elapsed,
        reopen_elapsed,
        commits.load(Ordering::Relaxed),
        conflicts.load(Ordering::Relaxed),
        timeouts.load(Ordering::Relaxed),
        all_latencies,
        logical_written.load(Ordering::Relaxed),
        live.live_encoded_bytes,
        io_end.write_bytes.saturating_sub(io_start.write_bytes),
        io_end.wchar_bytes.saturating_sub(io_start.wchar_bytes),
        io_end
            .cancelled_write_bytes
            .saturating_sub(io_start.cancelled_write_bytes),
        disk_start,
        sampler_state.disk_bytes_peak.max(disk_rest),
        disk_rest,
        maint_rest.disk_bytes,
        rss_baseline,
        sampler_state.rss_peak_bytes.max(mem_rest.vm_rss_bytes),
        mem_rest.vm_rss_bytes,
        sampler_state.vm_hwm_bytes.max(mem_rest.vm_hwm_bytes),
        sampler_state
            .pending_commits_peak
            .max(maint_rest.pending_commits),
        sampler_state
            .pending_bytes_peak
            .max(maint_rest.pending_bytes),
        maint_rest.pending_commits,
        maint_rest.pending_bytes,
        sampler_state
            .write_buffer_peak_bytes
            .max(maint_rest.write_buffer_bytes),
        maint_rest.write_buffer_bytes,
        sampler_state
            .journal_count_peak
            .max(maint_rest.journal_count),
        maint_rest.journal_count,
        maint_rest
            .compactions_completed
            .saturating_sub(maint_start.compactions_completed),
        bw_bp,
        bw_block_ns as f64 / 1_000_000.0,
        maint_rest
            .wal_apply_cycles
            .saturating_sub(maint_start.wal_apply_cycles),
        maint_rest.wal_max_apply_duration.as_secs_f64() * 1000.0,
        maint_rest
            .wal_total_apply_keys
            .saturating_sub(maint_start.wal_total_apply_keys),
        maint_rest
            .wal_total_apply_bytes
            .saturating_sub(maint_start.wal_total_apply_bytes),
        0,
        Vec::new(),
        None,
        None,
        None,
        verified,
    );

    Ok((reopened, report, sampler_state.samples))
}

/// Scenario 2 (#672): Periodic held snapshots (full export scan + hold window) while
/// concurrent writers rewrite multi-MB hot properties.
pub fn run_snapshot_pinning(
    db: TxDB,
    db_path: &Path,
    db_config: &DatabaseConfig,
    targets: &WorkloadTargets,
    params: &ScenarioParams,
) -> Result<(TxDB, ScenarioReport, Vec<SampleRow>)> {
    let _ = wait_for_storage_rest(
        &db,
        db_path,
        Duration::from_millis(params.settle_timeout_ms),
    )?;

    let counters = db_counters();
    let bw_bp_start = counters
        .counters
        .get(WorldStateCountOp::BatchWriterBackpressure);
    let bw_block_start = estimated_total_nanos(
        &counters.timers_rare,
        WorldStateTimerOp::BatchWriterBackpressureBlock,
    );
    let maint_start = db.storage_maintenance_stats().unwrap_or_default();
    let rss_baseline = sample_proc_mem().vm_rss_bytes;
    let io_start = sample_proc_io();
    let disk_start = dir_size_bytes(db_path);

    let stop_writers = Arc::new(AtomicBool::new(false));
    let commits = Arc::new(AtomicU64::new(0));
    let conflicts = Arc::new(AtomicU64::new(0));
    let timeouts = Arc::new(AtomicU64::new(0));
    let logical_written = Arc::new(AtomicU64::new(0));
    let slot_gens: Arc<Vec<AtomicU64>> = Arc::new(
        (0..targets.hot_props.len())
            .map(|_| AtomicU64::new(100_000))
            .collect(),
    );

    let sampler = SamplerHandle::start(
        db.clone(),
        db_path,
        params.profile.clone(),
        "snapshot-pinning".to_string(),
        commits.clone(),
        logical_written.clone(),
        io_start.write_bytes,
        io_start.wchar_bytes,
        Duration::from_millis(params.sample_interval_ms),
    );

    let started = Instant::now();
    let handles = spawn_workload_writers(
        &db,
        targets,
        params,
        stop_writers.clone(),
        None,
        None,
        commits.clone(),
        conflicts.clone(),
        timeouts.clone(),
        logical_written.clone(),
        slot_gens,
        0x2222,
    );

    let mut snapshot_latencies = Vec::with_capacity(params.snapshot_cycles);
    let hold_target = Duration::from_millis(params.snapshot_hold_ms);

    for _cycle in 0..params.snapshot_cycles {
        let snap_started = Instant::now();
        let snapshot = db.create_snapshot()?;
        let snap_create_lat = snap_started.elapsed();
        snapshot_latencies.push(snap_create_lat);

        let hold_started = Instant::now();
        let mut export = snapshot.begin_export(&[])?;
        let mut seen_hot = 0usize;
        while let Some(obj) = export.next_object()? {
            if obj.oid == targets.carrier_obj {
                for prop in &obj.properties {
                    if let Some(ref val) = prop.value
                        && let Some(s) = val.as_string()
                        && s.starts_with("HOT|")
                    {
                        let Some((slot, _gen)) = parse_hot_payload_header(s) else {
                            bail!("corrupt hot property header inside snapshot on {}", obj.oid);
                        };
                        if slot >= targets.hot_props.len() {
                            bail!("unexpected hot slot {slot} in snapshot");
                        }
                        seen_hot += 1;
                    }
                }
            }
        }
        drop(export);

        if seen_hot != targets.hot_props.len() {
            bail!(
                "snapshot observed {seen_hot} hot properties, expected {}",
                targets.hot_props.len()
            );
        }

        if let Some(remaining) = hold_target.checked_sub(hold_started.elapsed()) {
            thread::sleep(remaining);
        }
        drop(snapshot);
        thread::sleep(Duration::from_millis(250));
    }

    stop_writers.store(true, Ordering::Relaxed);
    let mut all_latencies = Vec::new();
    for h in handles {
        let worker_lats = h.join().map_err(|_| eyre::eyre!("worker panicked"))??;
        all_latencies.extend(worker_lats);
    }

    let elapsed = started.elapsed();
    let settle_elapsed = wait_for_storage_rest(
        &db,
        db_path,
        Duration::from_millis(params.settle_timeout_ms),
    )?;

    let sampler_state = sampler.finish();
    let mem_rest = sample_proc_mem();
    let io_end = sample_proc_io();
    let maint_rest = db.storage_maintenance_stats().unwrap_or_default();
    let disk_rest = dir_size_bytes(db_path);
    let live = measure_live_payload(&db)?;

    let bw_bp = counters
        .counters
        .get(WorldStateCountOp::BatchWriterBackpressure)
        .saturating_sub(bw_bp_start)
        .max(0) as u64;
    let bw_block_ns = estimated_total_nanos(
        &counters.timers_rare,
        WorldStateTimerOp::BatchWriterBackpressureBlock,
    )
    .saturating_sub(bw_block_start);

    let (reopened, reopen_elapsed, verified) = reopen_and_verify(db, db_path, db_config, targets)?;

    let report = build_report(
        params,
        "snapshot-pinning",
        elapsed,
        settle_elapsed,
        reopen_elapsed,
        commits.load(Ordering::Relaxed),
        conflicts.load(Ordering::Relaxed),
        timeouts.load(Ordering::Relaxed),
        all_latencies,
        logical_written.load(Ordering::Relaxed),
        live.live_encoded_bytes,
        io_end.write_bytes.saturating_sub(io_start.write_bytes),
        io_end.wchar_bytes.saturating_sub(io_start.wchar_bytes),
        io_end
            .cancelled_write_bytes
            .saturating_sub(io_start.cancelled_write_bytes),
        disk_start,
        sampler_state.disk_bytes_peak.max(disk_rest),
        disk_rest,
        maint_rest.disk_bytes,
        rss_baseline,
        sampler_state.rss_peak_bytes.max(mem_rest.vm_rss_bytes),
        mem_rest.vm_rss_bytes,
        sampler_state.vm_hwm_bytes.max(mem_rest.vm_hwm_bytes),
        sampler_state
            .pending_commits_peak
            .max(maint_rest.pending_commits),
        sampler_state
            .pending_bytes_peak
            .max(maint_rest.pending_bytes),
        maint_rest.pending_commits,
        maint_rest.pending_bytes,
        sampler_state
            .write_buffer_peak_bytes
            .max(maint_rest.write_buffer_bytes),
        maint_rest.write_buffer_bytes,
        sampler_state
            .journal_count_peak
            .max(maint_rest.journal_count),
        maint_rest.journal_count,
        maint_rest
            .compactions_completed
            .saturating_sub(maint_start.compactions_completed),
        bw_bp,
        bw_block_ns as f64 / 1_000_000.0,
        maint_rest
            .wal_apply_cycles
            .saturating_sub(maint_start.wal_apply_cycles),
        maint_rest.wal_max_apply_duration.as_secs_f64() * 1000.0,
        maint_rest
            .wal_total_apply_keys
            .saturating_sub(maint_start.wal_total_apply_keys),
        maint_rest
            .wal_total_apply_bytes
            .saturating_sub(maint_start.wal_total_apply_bytes),
        snapshot_latencies.len() as u64,
        snapshot_latencies,
        None,
        None,
        None,
        verified,
    );

    Ok((reopened, report, sampler_state.samples))
}

/// Scenario 3 (#522, #523): Build reclaimable dead data via multi-MB overwrites and shrink,
/// verify active-snapshot compaction errors remain non-fatal, then run compaction under live load.
pub fn run_compaction_under_load(
    db: TxDB,
    db_path: &Path,
    db_config: &DatabaseConfig,
    targets: &WorkloadTargets,
    params: &ScenarioParams,
) -> Result<(TxDB, ScenarioReport, Vec<SampleRow>)> {
    let _ = wait_for_storage_rest(
        &db,
        db_path,
        Duration::from_millis(params.settle_timeout_ms),
    )?;

    let counters = db_counters();
    let bw_bp_start = counters
        .counters
        .get(WorldStateCountOp::BatchWriterBackpressure);
    let bw_block_start = estimated_total_nanos(
        &counters.timers_rare,
        WorldStateTimerOp::BatchWriterBackpressureBlock,
    );
    let maint_start = db.storage_maintenance_stats().unwrap_or_default();
    let rss_baseline = sample_proc_mem().vm_rss_bytes;
    let io_start = sample_proc_io();
    let disk_start = dir_size_bytes(db_path);

    let commits = Arc::new(AtomicU64::new(0));
    let conflicts = Arc::new(AtomicU64::new(0));
    let timeouts = Arc::new(AtomicU64::new(0));
    let logical_written = Arc::new(AtomicU64::new(0));

    let sampler = SamplerHandle::start(
        db.clone(),
        db_path,
        params.profile.clone(),
        "compaction-under-load".to_string(),
        commits.clone(),
        logical_written.clone(),
        io_start.write_bytes,
        io_start.wchar_bytes,
        Duration::from_millis(params.sample_interval_ms),
    );

    let started = Instant::now();
    let mut builder = Builder::new();

    // Phase A: Accumulate reclaimable dead data while holding a temporary snapshot so even
    // backends with eager page reuse retain high-water-mark space to reclaim.
    let bloat_snapshot = db.create_snapshot()?;
    let mut generation = 500_000u64;
    while logical_written.load(Ordering::Relaxed) < params.compact_bloat_bytes {
        let slot = (generation as usize) % targets.hot_props.len();
        let payload = make_hot_payload(slot, generation, params.seed, params.hot_value_bytes);
        let val = v_str(&payload);
        if let Some((_lat, bytes)) = commit_property_write(
            &db,
            targets.carrier_obj,
            targets.hot_props[slot],
            &val,
            &mut builder,
            &conflicts,
            &timeouts,
        )? {
            commits.fetch_add(1, Ordering::Relaxed);
            logical_written.fetch_add(bytes, Ordering::Relaxed);
        }
        generation += 1;
    }

    // Shrink hot values to tiny strings so most of the file is now reclaimable.
    for (slot, &pname) in targets.hot_props.iter().enumerate() {
        let val = v_str(&format!(
            "HOT|slot={slot}|gen={generation}|seed={}|shrunk",
            params.seed
        ));
        if let Some((_lat, bytes)) = commit_property_write(
            &db,
            targets.carrier_obj,
            pname,
            &val,
            &mut builder,
            &conflicts,
            &timeouts,
        )? {
            commits.fetch_add(1, Ordering::Relaxed);
            logical_written.fetch_add(bytes, Ordering::Relaxed);
        }
        generation += 1;
    }
    db.wait_for_persistence()?;

    // Phase B: Verify compaction while a snapshot is held does not kill the batch writer.
    let blocked = db.compact_relations(&[DatabaseRelation::ObjectPropvalues])?;
    drop(bloat_snapshot);
    let probe_val = v_str(&make_bg_payload(0, generation, params.seed, 256));
    let (bg0_obj, bg0_prop) = targets.bg_props[0];
    let probe_ok = commit_property_write(
        &db,
        bg0_obj,
        bg0_prop,
        &probe_val,
        &mut builder,
        &conflicts,
        &timeouts,
    )?
    .is_some();
    let active_snapshot_clean = probe_ok && !blocked.is_empty();

    // Phase C: Start live concurrent background writers (paced or unthrottled), then run
    // compaction concurrently and measure writer latencies & queue timeouts during compaction.
    let stop_writers = Arc::new(AtomicBool::new(false));
    let bg_interval = params.bg_commit_interval_per_worker();
    let mut handles = Vec::with_capacity(params.concurrency);
    for worker_id in 0..params.concurrency {
        let db = db.clone();
        let targets = targets.clone();
        let stop_writers = stop_writers.clone();
        let commits = commits.clone();
        let conflicts = conflicts.clone();
        let timeouts = timeouts.clone();
        let logical_written = logical_written.clone();
        let seed = params.seed;

        handles.push(thread::spawn(move || -> Result<Vec<Duration>> {
            let mut rng = SmallRng::seed_from_u64(seed ^ ((worker_id as u64 + 99) * 0xbf58));
            let mut builder = Builder::new();
            let mut latencies = Vec::new();
            let mut local_gen = 900_000u64;
            let mut next_tick = Instant::now();

            while !stop_writers.load(Ordering::Relaxed) {
                if let Some(interval) = bg_interval {
                    sleep_until_or_stop(next_tick, &stop_writers, None);
                    if stop_writers.load(Ordering::Relaxed) {
                        break;
                    }
                    next_tick = (next_tick + interval).max(Instant::now());
                }
                let bg_idx = rng.random_range(0..targets.bg_props.len());
                let (bg_obj, bg_prop) = targets.bg_props[bg_idx];
                let bg_val = v_str(&make_bg_payload(bg_idx, local_gen, seed, 4096));
                local_gen += 1;
                if let Some((lat, bytes)) = commit_property_write(
                    &db,
                    bg_obj,
                    bg_prop,
                    &bg_val,
                    &mut builder,
                    &conflicts,
                    &timeouts,
                )? {
                    commits.fetch_add(1, Ordering::Relaxed);
                    logical_written.fetch_add(bytes, Ordering::Relaxed);
                    latencies.push(lat);
                }
            }
            Ok(latencies)
        }));
    }

    thread::sleep(Duration::from_millis(200));

    let compact_started = Instant::now();
    let compact_results = db.compact_relations(&[DatabaseRelation::ObjectPropvalues])?;
    let compact_elapsed = compact_started.elapsed();
    let reclaimed_bytes: u64 = compact_results.iter().map(|r| r.bytes_reclaimed()).sum();

    thread::sleep(Duration::from_millis(200));
    stop_writers.store(true, Ordering::Relaxed);

    let mut all_latencies = Vec::new();
    for h in handles {
        let worker_lats = h.join().map_err(|_| eyre::eyre!("worker panicked"))??;
        all_latencies.extend(worker_lats);
    }

    let elapsed = started.elapsed();
    let settle_elapsed = wait_for_storage_rest(
        &db,
        db_path,
        Duration::from_millis(params.settle_timeout_ms),
    )?;

    let sampler_state = sampler.finish();
    let mem_rest = sample_proc_mem();
    let io_end = sample_proc_io();
    let maint_rest = db.storage_maintenance_stats().unwrap_or_default();
    let disk_rest = dir_size_bytes(db_path);
    let live = measure_live_payload(&db)?;

    let bw_bp = counters
        .counters
        .get(WorldStateCountOp::BatchWriterBackpressure)
        .saturating_sub(bw_bp_start)
        .max(0) as u64;
    let bw_block_ns = estimated_total_nanos(
        &counters.timers_rare,
        WorldStateTimerOp::BatchWriterBackpressureBlock,
    )
    .saturating_sub(bw_block_start);

    let (reopened, reopen_elapsed, verified) = reopen_and_verify(db, db_path, db_config, targets)?;

    let report = build_report(
        params,
        "compaction-under-load",
        elapsed,
        settle_elapsed,
        reopen_elapsed,
        commits.load(Ordering::Relaxed),
        conflicts.load(Ordering::Relaxed),
        timeouts.load(Ordering::Relaxed),
        all_latencies,
        logical_written.load(Ordering::Relaxed),
        live.live_encoded_bytes,
        io_end.write_bytes.saturating_sub(io_start.write_bytes),
        io_end.wchar_bytes.saturating_sub(io_start.wchar_bytes),
        io_end
            .cancelled_write_bytes
            .saturating_sub(io_start.cancelled_write_bytes),
        disk_start,
        sampler_state.disk_bytes_peak.max(disk_rest),
        disk_rest,
        maint_rest.disk_bytes,
        rss_baseline,
        sampler_state.rss_peak_bytes.max(mem_rest.vm_rss_bytes),
        mem_rest.vm_rss_bytes,
        sampler_state.vm_hwm_bytes.max(mem_rest.vm_hwm_bytes),
        sampler_state
            .pending_commits_peak
            .max(maint_rest.pending_commits),
        sampler_state
            .pending_bytes_peak
            .max(maint_rest.pending_bytes),
        maint_rest.pending_commits,
        maint_rest.pending_bytes,
        sampler_state
            .write_buffer_peak_bytes
            .max(maint_rest.write_buffer_bytes),
        maint_rest.write_buffer_bytes,
        sampler_state
            .journal_count_peak
            .max(maint_rest.journal_count),
        maint_rest.journal_count,
        maint_rest
            .compactions_completed
            .saturating_sub(maint_start.compactions_completed),
        bw_bp,
        bw_block_ns as f64 / 1_000_000.0,
        maint_rest
            .wal_apply_cycles
            .saturating_sub(maint_start.wal_apply_cycles),
        maint_rest.wal_max_apply_duration.as_secs_f64() * 1000.0,
        maint_rest
            .wal_total_apply_keys
            .saturating_sub(maint_start.wal_total_apply_keys),
        maint_rest
            .wal_total_apply_bytes
            .saturating_sub(maint_start.wal_total_apply_bytes),
        1,
        Vec::new(),
        Some(compact_elapsed.as_secs_f64() * 1000.0),
        Some(reclaimed_bytes),
        Some(active_snapshot_clean),
        verified,
    );

    Ok((reopened, report, sampler_state.samples))
}

#[allow(clippy::too_many_arguments)]
fn build_report(
    params: &ScenarioParams,
    scenario: &str,
    elapsed: Duration,
    settle_elapsed: Duration,
    reopen_elapsed: Duration,
    commits: u64,
    conflicts: u64,
    commit_timeouts: u64,
    latencies: Vec<Duration>,
    logical_written_bytes: u64,
    live_encoded_bytes: u64,
    io_write_bytes: u64,
    io_wchar_bytes: u64,
    io_cancelled_write_bytes: u64,
    disk_bytes_start: u64,
    disk_bytes_peak: u64,
    disk_bytes_rest: u64,
    store_disk_bytes_rest: u64,
    rss_baseline_bytes: u64,
    rss_peak_bytes: u64,
    rss_rest_bytes: u64,
    vm_hwm_bytes: u64,
    pending_commits_peak: usize,
    pending_bytes_peak: u64,
    pending_commits_rest: usize,
    pending_bytes_rest: u64,
    write_buffer_peak_bytes: u64,
    write_buffer_rest_bytes: u64,
    journal_count_peak: usize,
    journal_count_rest: usize,
    compactions_completed: usize,
    bw_backpressure: u64,
    bw_block_ms: f64,
    wal_apply_cycles: u64,
    wal_max_apply_ms: f64,
    wal_total_apply_keys: u64,
    wal_total_apply_bytes: u64,
    snapshots_taken: u64,
    snapshot_latencies: Vec<Duration>,
    compact_duration_ms: Option<f64>,
    compact_reclaimed_bytes: Option<u64>,
    compact_active_snapshot_error_clean: Option<bool>,
    verified_reopen: bool,
) -> ScenarioReport {
    let (p50, p95, p99, max) = calculate_percentiles(latencies);
    let (_sp50, sp95, _sp99, smax) = calculate_percentiles(snapshot_latencies);
    let duration_s = elapsed.as_secs_f64().max(1e-9);
    let write_amp_disk = if logical_written_bytes > 0 {
        io_write_bytes as f64 / logical_written_bytes as f64
    } else {
        0.0
    };
    let write_amp_wchar = if logical_written_bytes > 0 {
        io_wchar_bytes as f64 / logical_written_bytes as f64
    } else {
        0.0
    };
    let space_amp_peak = if live_encoded_bytes > 0 {
        disk_bytes_peak as f64 / live_encoded_bytes as f64
    } else {
        0.0
    };
    let space_amp_rest = if live_encoded_bytes > 0 {
        disk_bytes_rest as f64 / live_encoded_bytes as f64
    } else {
        0.0
    };

    ScenarioReport {
        profile: params.profile.clone(),
        scenario: scenario.to_string(),
        rate_mode: params.rate_mode_label(),
        fjall_propval_memtable_mb: params.fjall_propval_memtable_mb,
        duration_s,
        settle_ms: settle_elapsed.as_secs_f64() * 1000.0,
        startup_open_ms: None,
        startup_export_ms: None,
        reopen_ms: reopen_elapsed.as_secs_f64() * 1000.0,
        commits,
        conflicts,
        commit_timeouts,
        commits_per_sec: commits as f64 / duration_s,
        p50_ms: p50.as_secs_f64() * 1000.0,
        p95_ms: p95.as_secs_f64() * 1000.0,
        p99_ms: p99.as_secs_f64() * 1000.0,
        max_ms: max.as_secs_f64() * 1000.0,
        logical_written_bytes,
        live_encoded_bytes,
        io_write_bytes,
        io_wchar_bytes,
        io_cancelled_write_bytes,
        write_amp_disk,
        write_amp_wchar,
        disk_bytes_start,
        disk_bytes_peak,
        disk_bytes_rest,
        store_disk_bytes_rest,
        space_amp_peak,
        space_amp_rest,
        rss_baseline_bytes,
        rss_peak_bytes,
        rss_rest_bytes,
        vm_hwm_bytes,
        pending_commits_peak,
        pending_bytes_peak,
        pending_commits_rest,
        pending_bytes_rest,
        write_buffer_peak_bytes,
        write_buffer_rest_bytes,
        journal_count_peak,
        journal_count_rest,
        compactions_completed,
        bw_backpressure,
        bw_block_ms,
        wal_apply_cycles,
        wal_max_apply_ms,
        wal_total_apply_keys,
        wal_total_apply_bytes,
        snapshots_taken,
        snapshot_p95_ms: sp95.as_secs_f64() * 1000.0,
        snapshot_max_ms: smax.as_secs_f64() * 1000.0,
        compact_duration_ms,
        compact_reclaimed_bytes,
        compact_active_snapshot_error_clean,
        verified_reopen,
    }
}

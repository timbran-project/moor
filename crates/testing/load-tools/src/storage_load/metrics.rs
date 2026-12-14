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
    fs::{self, File},
    io,
    path::Path,
};

use eyre::Result;
use moor_db::{Database, TxDB};
use moor_schema::convert::encode_db_var;
use moor_var::Var;
use planus::Builder;
use serde::{Deserialize, Serialize};

/// Process resident and high-water-mark memory sampled from `/proc/self/status`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ProcMem {
    pub vm_rss_bytes: u64,
    pub vm_hwm_bytes: u64,
}

/// Process I/O byte counters sampled from `/proc/self/io`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ProcIo {
    /// Bytes passed to write syscalls (`wchar`).
    pub wchar_bytes: u64,
    /// Bytes sent to the storage layer (`write_bytes`).
    pub write_bytes: u64,
    /// Bytes of dirty page-cache writes cancelled by truncation/deletion before writeback.
    pub cancelled_write_bytes: u64,
}

/// Read `VmRSS` and `VmHWM` from `/proc/self/status` on Linux.
pub fn sample_proc_mem() -> ProcMem {
    let Ok(contents) = fs::read_to_string("/proc/self/status") else {
        return ProcMem::default();
    };
    let mut mem = ProcMem::default();
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            mem.vm_rss_bytes = parse_kb_field(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            mem.vm_hwm_bytes = parse_kb_field(rest);
        }
    }
    mem
}

fn parse_kb_field(rest: &str) -> u64 {
    rest.split_whitespace()
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|kb| kb.saturating_mul(1024))
        .unwrap_or(0)
}

/// Read `wchar`, `write_bytes`, and `cancelled_write_bytes` from `/proc/self/io` on Linux.
pub fn sample_proc_io() -> ProcIo {
    let Ok(contents) = fs::read_to_string("/proc/self/io") else {
        return ProcIo::default();
    };
    let mut io_stats = ProcIo::default();
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("wchar:") {
            io_stats.wchar_bytes = rest.trim().parse::<u64>().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("write_bytes:") {
            io_stats.write_bytes = rest.trim().parse::<u64>().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("cancelled_write_bytes:") {
            io_stats.cancelled_write_bytes = rest.trim().parse::<u64>().unwrap_or(0);
        }
    }
    io_stats
}

/// Recursively compute total bytes of regular files in `dir`.
///
/// Ignores transient `NotFound` entries when a storage engine rotates or deletes
/// files concurrently.
pub fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => {
                total = total.saturating_add(dir_size_bytes(&path));
            }
            Ok(meta) if meta.is_file() => {
                total = total.saturating_add(meta.len());
            }
            _ => {}
        }
    }
    total
}

/// Flush dirty page-cache data for all files and subdirectories under `dir` so
/// `/proc/self/io`'s `write_bytes` reflects completed writeback before sampling.
pub fn sync_dir_tree(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if meta.is_dir() {
            sync_dir_tree(&path)?;
        } else if meta.is_file() {
            match File::open(&path) {
                Ok(file) => {
                    let _ = file.sync_all();
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    if let Ok(dir_handle) = File::open(dir) {
        let _ = dir_handle.sync_all();
    }
    Ok(())
}

/// Compute the database FlatBuffer-encoded size in bytes of a `Var`.
pub fn encoded_var_size(builder: &mut Builder, var: &Var) -> Result<u64> {
    builder.clear();
    let bytes = encode_db_var(builder, var)?;
    Ok(bytes.len() as u64)
}

/// Live logical payload summary computed by streaming a full snapshot export.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct LivePayloadStats {
    pub object_count: usize,
    pub property_value_count: usize,
    pub live_encoded_bytes: u64,
}

/// Measure live logical payload bytes as the sum of DB-encoded sizes of all
/// currently stored property values across the world snapshot.
pub fn measure_live_payload(db: &TxDB) -> Result<LivePayloadStats> {
    let snapshot = db.create_snapshot()?;
    let mut export = snapshot.begin_export(&[])?;
    let mut builder = Builder::new();
    let mut stats = LivePayloadStats::default();
    while let Some(obj) = export.next_object()? {
        stats.object_count += 1;
        for prop in &obj.properties {
            if let Some(ref val) = prop.value {
                stats.property_value_count += 1;
                stats.live_encoded_bytes = stats
                    .live_encoded_bytes
                    .saturating_add(encoded_var_size(&mut builder, val)?);
            }
        }
    }
    Ok(stats)
}

/// Periodic time-series sample written to `--timeseries-csv`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SampleRow {
    pub profile: String,
    pub scenario: String,
    pub elapsed_s: f64,
    pub commits: u64,
    pub logical_written_mb: f64,
    pub vm_rss_mb: f64,
    pub vm_hwm_mb: f64,
    pub pending_commits: usize,
    pub pending_mb: f64,
    pub dir_disk_mb: f64,
    pub store_disk_mb: f64,
    pub write_buf_mb: f64,
    pub journals: usize,
    pub journal_mb: f64,
    pub flushes: usize,
    pub compactions: usize,
    pub io_write_mb: f64,
    pub io_wchar_mb: f64,
    pub wal_apply_cycles: u64,
    pub wal_last_apply_ms: f64,
    pub wal_max_apply_ms: f64,
    pub wal_last_apply_keys: u64,
    pub wal_last_apply_mb: f64,
    pub wal_unapplied_mb: f64,
    pub bw_backpressure: u64,
    pub commit_timeouts: u64,
}

/// Structured end-of-scenario summary (also passed across `--compare` child processes).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioReport {
    pub profile: String,
    pub scenario: String,
    pub rate_mode: String,
    pub fjall_propval_memtable_mb: u64,
    pub duration_s: f64,
    pub settle_ms: f64,
    pub startup_open_ms: Option<f64>,
    pub startup_export_ms: Option<f64>,
    pub reopen_ms: f64,
    pub commits: u64,
    pub conflicts: u64,
    pub commit_timeouts: u64,
    pub commits_per_sec: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub logical_written_bytes: u64,
    pub live_encoded_bytes: u64,
    pub io_write_bytes: u64,
    pub io_wchar_bytes: u64,
    pub io_cancelled_write_bytes: u64,
    pub write_amp_disk: f64,
    pub write_amp_wchar: f64,
    pub disk_bytes_start: u64,
    pub disk_bytes_peak: u64,
    pub disk_bytes_rest: u64,
    pub store_disk_bytes_rest: u64,
    pub space_amp_peak: f64,
    pub space_amp_rest: f64,
    pub rss_baseline_bytes: u64,
    pub rss_peak_bytes: u64,
    pub rss_rest_bytes: u64,
    pub vm_hwm_bytes: u64,
    pub pending_commits_peak: usize,
    pub pending_bytes_peak: u64,
    pub pending_commits_rest: usize,
    pub pending_bytes_rest: u64,
    pub write_buffer_peak_bytes: u64,
    pub write_buffer_rest_bytes: u64,
    pub journal_count_peak: usize,
    pub journal_count_rest: usize,
    pub compactions_completed: usize,
    pub bw_backpressure: u64,
    pub bw_block_ms: f64,
    pub wal_apply_cycles: u64,
    pub wal_max_apply_ms: f64,
    pub wal_total_apply_keys: u64,
    pub wal_total_apply_bytes: u64,
    pub snapshots_taken: u64,
    pub snapshot_p95_ms: f64,
    pub snapshot_max_ms: f64,
    pub compact_duration_ms: Option<f64>,
    pub compact_reclaimed_bytes: Option<u64>,
    pub compact_active_snapshot_error_clean: Option<bool>,
    pub verified_reopen: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunBundle {
    pub reports: Vec<ScenarioReport>,
    pub samples: Vec<SampleRow>,
}

pub fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

pub fn format_mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes_to_mib(bytes))
}

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

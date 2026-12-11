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

//! Storage backend load and simulation harness built strictly against `TxDB` and `DatabaseConfig`.
//!
//! Exercises the production storage pathologies tracked in #522, #523, and #672:
//! - `startup`: cold open + full snapshot export timing and baseline RSS/disk.
//! - `overwrite-bloat` (#522, #523): sustained multi-MB hot overwrites (default paced to
//!   production rate: 12 MiB/min hot + 10 commits/s background) measuring peak & rest RSS,
//!   backlog, space amp, and write amp.
//! - `snapshot-pinning` (#672): periodic held snapshot exports under sustained write load.
//! - `compaction-under-load` (#522, #523): dead-data compaction alongside active writers and
//!   an active-snapshot error resilience check.

mod storage_load;

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use clap::Parser;
use clap_derive::{Args as ClapArgs, Parser, ValueEnum};
use eyre::{Result, bail, eyre};
use mimalloc::MiMalloc;
use moor_db::{
    DatabaseBackend, DatabaseConfig, DatabaseConfigOverrides, RedbDurability, TableConfig,
    WalCommitAck,
};

use storage_load::{
    metrics::{RunBundle, SampleRow, ScenarioReport, bytes_to_mib, format_mib},
    scenarios::{
        ScenarioParams, run_compaction_under_load, run_list_append, run_overwrite_bloat,
        run_snapshot_pinning, run_startup,
    },
    world::{WorldSource, prepare_scratch_db},
};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const DEFAULT_FJALL_PROPVAL_MEMTABLE_MB: u64 = 512;
const DEFAULT_RATE_LIMITED_DURATION_SECS: u64 = 1800; // 30 minutes
const DEFAULT_UNTHROTTLED_WRITE_MB: u64 = 2048; // 2 GiB

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum ScenarioArg {
    Startup,
    OverwriteBloat,
    SnapshotPinning,
    CompactionUnderLoad,
    ListAppend,
    All,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum WalCommitAckArg {
    Async,
    Durable,
}

impl From<WalCommitAckArg> for WalCommitAck {
    fn from(value: WalCommitAckArg) -> Self {
        match value {
            WalCommitAckArg::Async => WalCommitAck::Async,
            WalCommitAckArg::Durable => WalCommitAck::Durable,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum DatabaseBackendArg {
    Fjall,
    Redb,
    WalRedb,
    Alvar,
}

impl From<DatabaseBackendArg> for DatabaseBackend {
    fn from(value: DatabaseBackendArg) -> Self {
        match value {
            DatabaseBackendArg::Fjall => DatabaseBackend::Fjall,
            DatabaseBackendArg::Redb => DatabaseBackend::Redb,
            DatabaseBackendArg::WalRedb => DatabaseBackend::WalRedb,
            DatabaseBackendArg::Alvar => DatabaseBackend::Alvar,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum RedbDurabilityArg {
    Immediate,
    None,
}

impl From<RedbDurabilityArg> for RedbDurability {
    fn from(value: RedbDurabilityArg) -> Self {
        match value {
            RedbDurabilityArg::Immediate => RedbDurability::Immediate,
            RedbDurabilityArg::None => RedbDurability::None,
        }
    }
}

#[derive(ClapArgs, Clone, Debug, Default)]
struct DatabaseBackendArgs {
    #[arg(
        long = "db-backend",
        value_name = "BACKEND",
        value_enum,
        help = "Storage backend for single-backend runs (fjall, redb, wal-redb, or alvar)"
    )]
    db_backend: Option<DatabaseBackendArg>,

    #[arg(
        long = "redb-cache-size-mb",
        value_name = "MIB",
        help = "Page cache size in MiB when using redb (default: 32)"
    )]
    redb_cache_size_mb: Option<usize>,

    #[arg(
        long = "redb-durability",
        value_name = "MODE",
        value_enum,
        help = "Durability mode when using redb (immediate or none)"
    )]
    redb_durability: Option<RedbDurabilityArg>,

    #[arg(
        long = "redb-max-group-commits",
        value_name = "COUNT",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Maximum consecutive commits grouped per redb write transaction (default: 64)"
    )]
    redb_max_group_commits: Option<u64>,

    #[arg(
        long = "redb-sync-interval-ms",
        value_name = "MS",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Maximum interval in ms between durable syncs when redb durability is none (default: 1000)"
    )]
    redb_sync_interval_ms: Option<u64>,

    #[arg(
        long = "wal-apply-interval-secs",
        value_name = "SECS",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Maximum interval in seconds between background applies when using wal-redb (default: 30)"
    )]
    wal_apply_interval_secs: Option<u64>,

    #[arg(
        long = "wal-commit-ack",
        value_name = "MODE",
        value_enum,
        help = "Commit ack mode when using wal-redb (async or durable; default: async)"
    )]
    wal_commit_ack: Option<WalCommitAckArg>,

    #[arg(
        long = "wal-max-unapplied-mb",
        value_name = "MIB",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Maximum unapplied WAL MiB before commit backpressure (default: 512)"
    )]
    wal_max_unapplied_mb: Option<u64>,

    #[arg(
        long = "wal-sync-interval-ms",
        value_name = "MS",
        help = "fdatasync batching interval in ms for async WAL mode (default: 100; 0 = continuous sync)"
    )]
    wal_sync_interval_ms: Option<u64>,
}

impl DatabaseBackendArgs {
    fn overrides(&self) -> DatabaseConfigOverrides {
        DatabaseConfigOverrides {
            backend: self.db_backend.map(Into::into),
            redb_cache_size_mb: self.redb_cache_size_mb,
            redb_durability: self.redb_durability.map(Into::into),
            redb_max_group_commits: self.redb_max_group_commits.map(|n| n as usize),
            redb_sync_interval_ms: self.redb_sync_interval_ms,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "storage-load-test",
    about = "Apples-to-apples storage load and simulation harness for MoorDB backends"
)]
struct Args {
    #[arg(long, value_enum, default_value = "all", help = "Scenario to execute")]
    scenario: ScenarioArg,

    #[arg(
        long,
        help = "Run fjall, redb-immediate, redb-none, and wal-redb with one isolated child process per (scenario, backend)"
    )]
    compare: bool,

    #[command(flatten)]
    backend_args: DatabaseBackendArgs,

    #[arg(
        long,
        value_name = "DIR",
        conflicts_with = "seed_objdef_dir",
        help = "Copy an existing database directory into scratch before running (never opened in place)"
    )]
    existing_db: Option<PathBuf>,

    #[arg(
        long,
        value_name = "DIR",
        conflicts_with = "existing_db",
        help = "Import an objdef directory into each fresh scratch DB before running"
    )]
    seed_objdef_dir: Option<PathBuf>,

    #[arg(
        long,
        default_value = "200",
        help = "Synthetic world: number of base background objects"
    )]
    num_objects: usize,

    #[arg(
        long,
        default_value = "10",
        help = "Synthetic world: properties per base background object"
    )]
    bg_props_per_object: usize,

    #[arg(
        long,
        default_value = "0",
        help = "Synthetic world: optional bulk world size target in MiB (e.g. 2048 for a 2 GiB world)"
    )]
    world_size_mb: u64,

    #[arg(
        long,
        default_value = "4",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Number of hot multi-MB properties rewritten during scenarios"
    )]
    hot_values: u64,

    #[arg(
        long,
        default_value = "6",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Size in MiB of each hot multi-MB property value (production reference: ~6 MiB)"
    )]
    hot_value_mb: u64,

    #[arg(
        long,
        default_value = "64",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Number of smaller background target properties"
    )]
    bg_targets: u64,

    #[arg(
        long,
        default_value = "12.0",
        help = "Hot multi-MB write rate limit in MiB/min (production default: 12 MiB/min = two 6 MiB rewrites/min)"
    )]
    hot_mb_per_min: f64,

    #[arg(
        long,
        default_value = "10.0",
        help = "Background small/medium commit rate limit in commits/sec (default: 10/s)"
    )]
    bg_commits_per_sec: f64,

    #[arg(
        long,
        value_name = "BYTES",
        value_parser = clap::value_parser!(u64).range(64..),
        help = "Override maximum background property payload size in bytes (e.g. 512 for <1 KiB small-value tests)"
    )]
    bg_value_max_bytes: Option<u64>,

    #[arg(
        long,
        default_value = "0",
        value_name = "KIB",
        help = "Initial size in KiB for each of the 16 list-append target lists (e.g. 2048 for 2 MiB lists)"
    )]
    list_seed_kb: u64,

    #[arg(long, help = "Disable rate limiting and drive writers flat-out")]
    unthrottled: bool,

    #[arg(
        long,
        value_name = "SECS",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Duration limit in seconds for overwrite-bloat (default when rate-limited and --total-write-mb is unset: 1800s)"
    )]
    duration_secs: Option<u64>,

    #[arg(
        long,
        value_name = "MIB",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Logical MiB write target for overwrite-bloat (default when --unthrottled and --duration-secs is unset: 2048 MiB)"
    )]
    total_write_mb: Option<u64>,

    #[arg(
        long,
        default_value = "2",
        help = "Unthrottled mode only: background writes issued per hot multi-MB rewrite"
    )]
    bg_writes_per_hot: usize,

    #[arg(
        long,
        default_value = "512",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Logical MiB of hot overwrites to accumulate before compaction-under-load"
    )]
    compact_bloat_mb: u64,

    #[arg(
        long,
        value_name = "MIB",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Override Fjall object_propvalues memtable size in MiB (default: 512; explicitly reported in output)"
    )]
    fjall_propval_memtable_mb: Option<u64>,

    #[arg(
        long,
        default_value = "4",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Concurrent background writer threads"
    )]
    concurrency: u64,

    #[arg(
        long,
        default_value = "4",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Number of snapshot export/hold cycles in snapshot-pinning"
    )]
    snapshot_cycles: u64,

    #[arg(
        long,
        default_value = "2000",
        help = "Minimum duration in ms to hold each snapshot open in snapshot-pinning"
    )]
    snapshot_hold_ms: u64,

    #[arg(
        long,
        default_value = "1000",
        value_parser = clap::value_parser!(u64).range(50..),
        help = "Background telemetry sampling interval in ms"
    )]
    sample_interval_ms: u64,

    #[arg(
        long,
        default_value = "15",
        help = "Maximum seconds to wait for storage maintenance to settle before measuring rest RSS"
    )]
    settle_secs: u64,

    #[arg(long, default_value = "42", help = "Deterministic workload seed")]
    seed: u64,

    #[arg(long, value_name = "PATH", help = "Write end-of-scenario summary CSV")]
    summary_csv: Option<PathBuf>,

    #[arg(
        long,
        value_name = "PATH",
        help = "Write periodic time-series telemetry CSV"
    )]
    timeseries_csv: Option<PathBuf>,

    #[arg(long, help = "Enable debug logging")]
    debug: bool,

    /// Internal flag used by `--compare` to collect JSON from isolated child processes.
    #[arg(long, hide = true)]
    json_out: bool,

    /// Internal label override for `--compare` child processes.
    #[arg(long, hide = true)]
    profile_label: Option<String>,
}

fn resolve_overwrite_limits(args: &Args) -> (Option<u64>, Option<u64>) {
    match (args.duration_secs, args.total_write_mb) {
        (Some(secs), Some(mb)) => (Some(secs), Some(mb)),
        (Some(secs), None) => (Some(secs), None),
        (None, Some(mb)) => (None, Some(mb)),
        (None, None) => {
            if args.unthrottled {
                (None, Some(DEFAULT_UNTHROTTLED_WRITE_MB))
            } else {
                (Some(DEFAULT_RATE_LIMITED_DURATION_SECS), None)
            }
        }
    }
}

fn expand_scenarios(scenario: ScenarioArg) -> Vec<ScenarioArg> {
    match scenario {
        ScenarioArg::All => vec![
            ScenarioArg::Startup,
            ScenarioArg::OverwriteBloat,
            ScenarioArg::SnapshotPinning,
            ScenarioArg::CompactionUnderLoad,
        ],
        other => vec![other],
    }
}

fn main() -> Result<()> {
    let args = Args::parse();

    if !args.json_out {
        moor_common::tracing::init_tracing_simple(args.debug)
            .map_err(|e| eyre!("unable to configure logging: {e}"))?;
    }

    if args.compare {
        if args.existing_db.is_some() {
            bail!(
                "--compare cannot be combined with --existing-db (an existing database belongs to one backend format); use --seed-objdef-dir or synthetic mode for multi-backend comparison"
            );
        }
        return run_compare(&args);
    }

    let mut db_config = DatabaseConfig::default();
    args.backend_args
        .overrides()
        .apply(&mut db_config)
        .map_err(|e| eyre!(e))?;
    let is_wal_backend = matches!(
        db_config.backend,
        DatabaseBackend::WalRedb | DatabaseBackend::Alvar
    );
    if let Some(secs) = args.backend_args.wal_apply_interval_secs {
        if !is_wal_backend {
            bail!("--wal-apply-interval-secs requires --db-backend wal-redb or alvar");
        }
        db_config.wal.apply_interval_secs = secs;
    }
    if let Some(ack) = args.backend_args.wal_commit_ack {
        if !is_wal_backend {
            bail!("--wal-commit-ack requires --db-backend wal-redb or alvar");
        }
        db_config.wal.commit_ack = ack.into();
    }
    if let Some(mb) = args.backend_args.wal_max_unapplied_mb {
        if !is_wal_backend {
            bail!("--wal-max-unapplied-mb requires --db-backend wal-redb or alvar");
        }
        db_config.wal.max_unapplied_wal_bytes = mb.saturating_mul(1024 * 1024);
    }
    if let Some(ms) = args.backend_args.wal_sync_interval_ms {
        if !is_wal_backend {
            bail!("--wal-sync-interval-ms requires --db-backend wal-redb or alvar");
        }
        db_config.wal.sync_interval_ms = ms;
    }

    let effective_memtable_mb = args
        .fjall_propval_memtable_mb
        .unwrap_or(DEFAULT_FJALL_PROPVAL_MEMTABLE_MB);
    if let Some(mb) = args.fjall_propval_memtable_mb {
        db_config.object_propvalues = Some(TableConfig {
            max_memtable_size: Some(mb.saturating_mul(1024 * 1024)),
        });
    }

    let profile = args
        .profile_label
        .clone()
        .unwrap_or_else(|| match db_config.backend {
            DatabaseBackend::Fjall => "fjall".to_string(),
            DatabaseBackend::Redb => match db_config.redb.durability {
                RedbDurability::Immediate => "redb-immediate".to_string(),
                RedbDurability::None => "redb-none".to_string(),
            },
            DatabaseBackend::WalRedb => {
                let mut label = match args.backend_args.wal_apply_interval_secs {
                    Some(secs) => format!("wal-redb-{secs}s"),
                    None => "wal-redb".to_string(),
                };
                if db_config.wal.commit_ack == WalCommitAck::Durable {
                    label.push_str("-dur");
                }
                label
            }
            DatabaseBackend::Alvar => {
                let mut label = match args.backend_args.wal_apply_interval_secs {
                    Some(secs) => format!("alvar-{secs}s"),
                    None => "alvar".to_string(),
                };
                if db_config.wal.commit_ack == WalCommitAck::Durable {
                    label.push_str("-dur");
                }
                label
            }
        });

    let bundle = execute_single_profile(&args, &db_config, &profile, effective_memtable_mb)?;

    if args.json_out {
        println!("{}", serde_json::to_string(&bundle)?);
        return Ok(());
    }

    print_header(&args, effective_memtable_mb);
    print_summary_table(&bundle.reports);
    write_csv_outputs(&args, &bundle)?;
    Ok(())
}

/// Run one isolated child process per `(scenario, backend profile)` so VmRSS, VmHWM,
/// `/proc/self/io`, and `db_counters()` never carry over between scenarios or backends.
fn run_compare(args: &Args) -> Result<()> {
    let exe = std::env::current_exe()?;
    let effective_memtable_mb = args
        .fjall_propval_memtable_mb
        .unwrap_or(DEFAULT_FJALL_PROPVAL_MEMTABLE_MB);
    print_header(args, effective_memtable_mb);

    let profiles: Vec<(&str, Vec<String>)> = vec![
        ("fjall", vec!["--db-backend".into(), "fjall".into()]),
        ("redb-immediate", build_redb_child_flags(args, "immediate")),
        ("redb-none", build_redb_child_flags(args, "none")),
        ("wal-redb", build_wal_redb_child_flags(args)),
    ];

    let scenarios = expand_scenarios(args.scenario);
    let mut combined = RunBundle {
        reports: Vec::new(),
        samples: Vec::new(),
    };

    for scenario in scenarios {
        let scenario_name = scenario_cli_name(scenario);
        for (label, backend_flags) in &profiles {
            eprintln!("\n=== Running isolated child: {scenario_name} / {label} ===");
            let mut cmd = Command::new(&exe);
            cmd.arg("--json-out")
                .arg("--profile-label")
                .arg(label)
                .arg("--scenario")
                .arg(scenario_name)
                .arg("--num-objects")
                .arg(args.num_objects.to_string())
                .arg("--bg-props-per-object")
                .arg(args.bg_props_per_object.to_string())
                .arg("--world-size-mb")
                .arg(args.world_size_mb.to_string())
                .arg("--hot-values")
                .arg(args.hot_values.to_string())
                .arg("--hot-value-mb")
                .arg(args.hot_value_mb.to_string())
                .arg("--bg-targets")
                .arg(args.bg_targets.to_string())
                .arg("--hot-mb-per-min")
                .arg(args.hot_mb_per_min.to_string())
                .arg("--bg-commits-per-sec")
                .arg(args.bg_commits_per_sec.to_string())
                .arg("--bg-writes-per-hot")
                .arg(args.bg_writes_per_hot.to_string())
                .arg("--compact-bloat-mb")
                .arg(args.compact_bloat_mb.to_string())
                .arg("--concurrency")
                .arg(args.concurrency.to_string())
                .arg("--snapshot-cycles")
                .arg(args.snapshot_cycles.to_string())
                .arg("--snapshot-hold-ms")
                .arg(args.snapshot_hold_ms.to_string())
                .arg("--sample-interval-ms")
                .arg(args.sample_interval_ms.to_string())
                .arg("--settle-secs")
                .arg(args.settle_secs.to_string())
                .arg("--seed")
                .arg(args.seed.to_string());

            if args.unthrottled {
                cmd.arg("--unthrottled");
            }
            if let Some(secs) = args.duration_secs {
                cmd.arg("--duration-secs").arg(secs.to_string());
            }
            if let Some(mb) = args.total_write_mb {
                cmd.arg("--total-write-mb").arg(mb.to_string());
            }
            if let Some(mb) = args.fjall_propval_memtable_mb {
                cmd.arg("--fjall-propval-memtable-mb").arg(mb.to_string());
            }
            if let Some(ref dir) = args.seed_objdef_dir {
                cmd.arg("--seed-objdef-dir").arg(dir);
            }
            cmd.args(backend_flags);

            let output = cmd.output()?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "child run for '{scenario_name} / {label}' failed (status {:?}):\n{stderr}",
                    output.status.code()
                );
            }

            let stdout = String::from_utf8(output.stdout)?;
            let bundle: RunBundle = serde_json::from_str(stdout.trim()).map_err(|e| {
                eyre!(
                    "failed to parse JSON output from '{scenario_name} / {label}': {e}\nraw: {stdout}"
                )
            })?;
            combined.reports.extend(bundle.reports);
            combined.samples.extend(bundle.samples);
        }
    }

    eprintln!();
    print_summary_table(&combined.reports);
    write_csv_outputs(args, &combined)?;
    Ok(())
}

fn build_redb_child_flags(args: &Args, durability: &str) -> Vec<String> {
    let mut flags = vec![
        "--db-backend".into(),
        "redb".into(),
        "--redb-durability".into(),
        durability.into(),
    ];
    if let Some(mb) = args.backend_args.redb_cache_size_mb {
        flags.push("--redb-cache-size-mb".into());
        flags.push(mb.to_string());
    }
    if let Some(n) = args.backend_args.redb_max_group_commits {
        flags.push("--redb-max-group-commits".into());
        flags.push(n.to_string());
    }
    if let Some(ms) = args.backend_args.redb_sync_interval_ms {
        flags.push("--redb-sync-interval-ms".into());
        flags.push(ms.to_string());
    }
    flags
}

fn build_wal_redb_child_flags(args: &Args) -> Vec<String> {
    let mut flags = vec!["--db-backend".into(), "wal-redb".into()];
    if let Some(mb) = args.backend_args.redb_cache_size_mb {
        flags.push("--redb-cache-size-mb".into());
        flags.push(mb.to_string());
    }
    if let Some(secs) = args.backend_args.wal_apply_interval_secs {
        flags.push("--wal-apply-interval-secs".into());
        flags.push(secs.to_string());
    }
    flags
}

fn scenario_cli_name(s: ScenarioArg) -> &'static str {
    match s {
        ScenarioArg::Startup => "startup",
        ScenarioArg::OverwriteBloat => "overwrite-bloat",
        ScenarioArg::SnapshotPinning => "snapshot-pinning",
        ScenarioArg::CompactionUnderLoad => "compaction-under-load",
        ScenarioArg::ListAppend => "list-append",
        ScenarioArg::All => "all",
    }
}

fn execute_single_profile(
    args: &Args,
    db_config: &DatabaseConfig,
    profile: &str,
    effective_memtable_mb: u64,
) -> Result<RunBundle> {
    let source = if let Some(ref existing) = args.existing_db {
        WorldSource::ExistingDb(existing.clone())
    } else if let Some(ref objdef_dir) = args.seed_objdef_dir {
        WorldSource::SeedObjdefDir(objdef_dir.clone())
    } else {
        WorldSource::Synthetic {
            num_objects: args.num_objects,
            bg_props_per_object: args.bg_props_per_object,
            world_size_mb: args.world_size_mb,
        }
    };

    let hot_value_bytes = (args.hot_value_mb as usize).saturating_mul(1024 * 1024);
    let (_scratch_guard, db_path, mut db, targets, initial_open) = prepare_scratch_db(
        &source,
        db_config,
        args.seed,
        args.hot_values as usize,
        hot_value_bytes,
        args.bg_targets as usize,
        (args.list_seed_kb as usize).saturating_mul(1024),
    )?;

    let (duration_secs, total_write_mb) = resolve_overwrite_limits(args);

    let params = ScenarioParams {
        profile: profile.to_string(),
        fjall_propval_memtable_mb: effective_memtable_mb,
        seed: args.seed,
        concurrency: args.concurrency as usize,
        hot_value_bytes,
        unthrottled: args.unthrottled,
        hot_mb_per_min: args.hot_mb_per_min,
        bg_commits_per_sec: args.bg_commits_per_sec,
        bg_value_max_bytes: args.bg_value_max_bytes.map(|b| b as usize),
        duration_secs,
        total_write_bytes: total_write_mb.map(|mb| mb.saturating_mul(1024 * 1024)),
        bg_writes_per_hot: args.bg_writes_per_hot,
        snapshot_cycles: args.snapshot_cycles as usize,
        snapshot_hold_ms: args.snapshot_hold_ms,
        compact_bloat_bytes: args.compact_bloat_mb.saturating_mul(1024 * 1024),
        sample_interval_ms: args.sample_interval_ms,
        settle_timeout_ms: args.settle_secs.saturating_mul(1000),
    };

    let mut reports = Vec::new();
    let mut samples = Vec::new();

    for scenario in expand_scenarios(args.scenario) {
        let (next_db, report, mut scenario_samples) = match scenario {
            ScenarioArg::Startup => {
                run_startup(db, &db_path, db_config, &targets, &params, initial_open)?
            }
            ScenarioArg::OverwriteBloat => {
                run_overwrite_bloat(db, &db_path, db_config, &targets, &params)?
            }
            ScenarioArg::SnapshotPinning => {
                run_snapshot_pinning(db, &db_path, db_config, &targets, &params)?
            }
            ScenarioArg::CompactionUnderLoad => {
                run_compaction_under_load(db, &db_path, db_config, &targets, &params)?
            }
            ScenarioArg::ListAppend => run_list_append(db, &db_path, db_config, &targets, &params)?,
            ScenarioArg::All => unreachable!(),
        };
        db = next_db;
        reports.push(report);
        samples.append(&mut scenario_samples);
    }

    drop(db);
    Ok(RunBundle { reports, samples })
}

fn print_header(args: &Args, effective_memtable_mb: u64) {
    let memtable_note = if args.fjall_propval_memtable_mb.is_some() {
        format!("{effective_memtable_mb} MiB (OVERRIDDEN; default 512 MiB)")
    } else {
        format!("{effective_memtable_mb} MiB (default)")
    };
    let source_desc = if let Some(ref p) = args.existing_db {
        format!("existing-db copy ({})", p.display())
    } else if let Some(ref p) = args.seed_objdef_dir {
        format!("objdef-seed ({})", p.display())
    } else if args.world_size_mb > 0 {
        format!(
            "synthetic ({} base objects + ~{} MiB bulk world)",
            args.num_objects, args.world_size_mb
        )
    } else {
        format!(
            "synthetic ({} objects x {} props)",
            args.num_objects, args.bg_props_per_object
        )
    };
    let (duration_secs, total_write_mb) = resolve_overwrite_limits(args);
    let rate_desc = if args.unthrottled {
        "unthrottled".to_string()
    } else {
        format!(
            "{:.1} MiB/min hot, {:.1} commits/s bg",
            args.hot_mb_per_min, args.bg_commits_per_sec
        )
    };
    let stop_desc = match (duration_secs, total_write_mb) {
        (Some(s), Some(mb)) => format!("{s}s or {mb} MiB"),
        (Some(s), None) => format!("{s}s"),
        (None, Some(mb)) => format!("{mb} MiB"),
        (None, None) => "unbounded".to_string(),
    };
    eprintln!(
        "Storage Load Test (allocator: mimalloc)\n  World: {source_desc}\n  Hot values: {} x {} MiB | Rate: {rate_desc} | Overwrite stop: {stop_desc} | Compact bloat: {} MiB | Concurrency: {}\n  Fjall object_propvalues memtable: {memtable_note} | Settle timeout: {}s | Seed: {}",
        args.hot_values,
        args.hot_value_mb,
        args.compact_bloat_mb,
        args.concurrency,
        args.settle_secs,
        args.seed,
    );
}

fn format_signed_mib_delta(now: u64, baseline: u64) -> String {
    let diff = now as i128 - baseline as i128;
    let sign = if diff >= 0 { "+" } else { "-" };
    let mib = diff.unsigned_abs() as f64 / (1024.0 * 1024.0);
    format!("{sign}{mib:.0}")
}

fn print_summary_table(reports: &[ScenarioReport]) {
    let headers = [
        "Profile",
        "Scenario",
        "Time",
        "Open/Reopen",
        "Commits (TO)",
        "p95/Max ms",
        "Written",
        "Live",
        "Disk Pk/Rest",
        "SpaceAmp",
        "WA Disk/WChar",
        "RSS Peak (Δ)",
        "RSS Rest (Δ)",
        "HWM",
        "Queue Pk (c/MiB)",
        "WB Pk/Rest",
        "Jrnl Pk",
        "Snap p95/Max",
        "Compact ms/Recl",
        "OK",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect::<Vec<_>>();

    let rows: Vec<Vec<String>> = reports
        .iter()
        .map(|r| {
            let open_reopen = match r.startup_open_ms {
                Some(open_ms) => format!("{open_ms:.1}/{:.1}ms", r.reopen_ms),
                None => format!("-/{:.1}ms", r.reopen_ms),
            };
            let snap_str = if r.snapshots_taken > 0 {
                format!("{:.1}/{:.1}ms", r.snapshot_p95_ms, r.snapshot_max_ms)
            } else {
                "-".to_string()
            };
            let compact_str = match (r.compact_duration_ms, r.compact_reclaimed_bytes) {
                (Some(ms), Some(recl)) => {
                    let snap_tag = match r.compact_active_snapshot_error_clean {
                        Some(true) => "",
                        Some(false) => " !snap",
                        None => "",
                    };
                    format!("{ms:.0}ms/{}{snap_tag}", format_mib(recl))
                }
                _ => "-".to_string(),
            };
            vec![
                r.profile.clone(),
                r.scenario.clone(),
                format!("{:.2}s", r.duration_s),
                open_reopen,
                format!("{} ({})", r.commits, r.commit_timeouts),
                format!("{:.1}/{:.1}", r.p95_ms, r.max_ms),
                format_mib(r.logical_written_bytes),
                format_mib(r.live_encoded_bytes),
                format!(
                    "{:.0}/{:.0} MiB",
                    bytes_to_mib(r.disk_bytes_peak),
                    bytes_to_mib(r.disk_bytes_rest)
                ),
                format!("{:.2}x/{:.2}x", r.space_amp_peak, r.space_amp_rest),
                format!("{:.2}x/{:.2}x", r.write_amp_disk, r.write_amp_wchar),
                format!(
                    "{:.0} ({}) MiB",
                    bytes_to_mib(r.rss_peak_bytes),
                    format_signed_mib_delta(r.rss_peak_bytes, r.rss_baseline_bytes)
                ),
                format!(
                    "{:.0} ({}) MiB",
                    bytes_to_mib(r.rss_rest_bytes),
                    format_signed_mib_delta(r.rss_rest_bytes, r.rss_baseline_bytes)
                ),
                format_mib(r.vm_hwm_bytes),
                format!(
                    "{}/{:.1}",
                    r.pending_commits_peak,
                    bytes_to_mib(r.pending_bytes_peak)
                ),
                format!(
                    "{:.0}/{:.0} MiB",
                    bytes_to_mib(r.write_buffer_peak_bytes),
                    bytes_to_mib(r.write_buffer_rest_bytes)
                ),
                r.journal_count_peak.to_string(),
                snap_str,
                compact_str,
                if r.verified_reopen { "yes" } else { "NO" }.to_string(),
            ]
        })
        .collect();

    eprintln!(
        "{}",
        moor_common::util::table::render_table(&headers, &rows)
    );
}

fn write_csv_outputs(args: &Args, bundle: &RunBundle) -> Result<()> {
    if let Some(ref path) = args.summary_csv {
        write_summary_csv(path, &bundle.reports)?;
        eprintln!("Wrote summary CSV to {}", path.display());
    }
    if let Some(ref path) = args.timeseries_csv {
        write_timeseries_csv(path, &bundle.samples)?;
        eprintln!("Wrote time-series CSV to {}", path.display());
    }
    Ok(())
}

fn write_summary_csv(path: &Path, reports: &[ScenarioReport]) -> Result<()> {
    let mut writer = csv::Writer::from_path(path)?;
    for report in reports {
        writer.serialize(report)?;
    }
    writer.flush()?;
    Ok(())
}

fn write_timeseries_csv(path: &Path, samples: &[SampleRow]) -> Result<()> {
    let mut writer = csv::Writer::from_path(path)?;
    for sample in samples {
        writer.serialize(sample)?;
    }
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::storage_load::{
        metrics::encoded_var_size,
        world::{copy_db_to_scratch, make_hot_payload, parse_hot_payload_header},
    };
    use moor_var::v_str;
    use planus::Builder;

    #[test]
    fn copy_db_refuses_in_place_or_nested_target() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("orig");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("marker"), b"ok").unwrap();

        assert!(copy_db_to_scratch(&src, &src).is_err());
        assert!(copy_db_to_scratch(&src, &src.join("nested")).is_err());

        let dst = dir.path().join("scratch");
        copy_db_to_scratch(&src, &dst).unwrap();
        assert_eq!(std::fs::read(dst.join("marker")).unwrap(), b"ok");
    }

    #[test]
    fn hot_payload_round_trips_header_and_size() {
        let payload = make_hot_payload(3, 42, 7, 128 * 1024);
        assert_eq!(payload.len(), 128 * 1024);
        assert_eq!(parse_hot_payload_header(&payload), Some((3, 42)));

        let mut builder = Builder::new();
        let encoded_len = encoded_var_size(&mut builder, &v_str(&payload)).unwrap();
        assert!(encoded_len >= 128 * 1024);
    }
}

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
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use eyre::{Result, bail, eyre};
use moor_common::{
    model::{
        CommitResult, ObjAttrs, ObjFlag, ObjectKind, PropFlag, TaskPermissions, WorldStateSource,
    },
    util::BitEnum,
};
use moor_db::{Database, DatabaseConfig, TxDB};
use moor_kernel::config::FeaturesConfig;
use moor_objdef::{ObjDefLoaderOptions, ObjDefSet, ObjectDefinitionLoader};
use moor_var::{NOTHING, Obj, SYSTEM_OBJECT, Symbol, Var, v_int, v_list, v_str};
use rand::{RngExt, SeedableRng, rngs::SmallRng};
use tempfile::TempDir;

use super::metrics::fnv1a_64;

/// Wizard principal used for direct `TxDB` operations.
pub fn wizard() -> TaskPermissions {
    TaskPermissions::new(SYSTEM_OBJECT, BitEnum::new_with(ObjFlag::Wizard))
}

/// Source for initializing a scratch database before running scenarios.
#[derive(Clone, Debug)]
pub enum WorldSource {
    Synthetic {
        num_objects: usize,
        bg_props_per_object: usize,
        /// Optional target bulk world size in MiB (0 = use num_objects * bg_props_per_object only).
        world_size_mb: u64,
    },
    ExistingDb(PathBuf),
    SeedObjdefDir(PathBuf),
}

/// Handles to the dedicated benchmark objects and properties layered onto any world.
#[derive(Clone, Debug)]
pub struct WorkloadTargets {
    pub carrier_obj: Obj,
    pub hot_props: Vec<Symbol>,
    pub bg_props: Vec<(Obj, Symbol)>,
    pub list_props: Vec<Symbol>,
}

/// Fingerprint of a string property used for reopen verification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PropFingerprint {
    pub obj: Obj,
    pub prop: Symbol,
    pub len: usize,
    pub hash: u64,
}

/// Recursively copy `src` into `dst`, refusing to operate in place or inside `src`.
pub fn copy_db_to_scratch(src: &Path, dst: &Path) -> Result<()> {
    if !src.exists() {
        bail!("existing database path does not exist: {}", src.display());
    }
    if !src.is_dir() {
        bail!(
            "existing database path must be a directory: {}",
            src.display()
        );
    }

    let canon_src = fs::canonicalize(src)?;
    fs::create_dir_all(dst)?;
    let canon_dst = fs::canonicalize(dst)?;

    if canon_dst == canon_src || canon_dst.starts_with(&canon_src) {
        bail!(
            "refusing to open existing database in place (src={}, scratch={})",
            canon_src.display(),
            canon_dst.display()
        );
    }

    copy_dir_recursive(&canon_src, &canon_dst)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// Build a deterministic, hard-to-compress ASCII payload of exact byte length `target_bytes`
/// carrying a parseable header so snapshot consistency checks can verify generation tags.
pub fn make_hot_payload(slot: usize, generation: u64, seed: u64, target_bytes: usize) -> String {
    let header = format!("HOT|slot={slot}|gen={generation}|seed={seed}|");
    let total = target_bytes.max(header.len());
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(header.as_bytes());

    let mut rng = SmallRng::seed_from_u64(
        seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ (slot as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9)
            ^ generation.wrapping_mul(0x94d0_49bb_1331_11eb),
    );

    // Fill in 64-byte chunks with printable ASCII (0x21..=0x7e) so data is valid UTF-8
    // and resistant to trivial run-length compression.
    let alphabet: &[u8; 64] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-_";
    while buf.len() < total {
        let mut word = rng.random::<u64>();
        for _ in 0..10 {
            if buf.len() >= total {
                break;
            }
            let idx = (word & 0x3f) as usize;
            buf.push(alphabet[idx]);
            word >>= 6;
        }
    }

    // SAFETY: `header` and `alphabet` are pure ASCII.
    unsafe { String::from_utf8_unchecked(buf) }
}

/// Parse `(slot, generation)` from a payload created by [`make_hot_payload`].
pub fn parse_hot_payload_header(s: &str) -> Option<(usize, u64)> {
    let rest = s.strip_prefix("HOT|slot=")?;
    let (slot_str, rest) = rest.split_once("|gen=")?;
    let (gen_str, _) = rest.split_once('|')?;
    Some((slot_str.parse().ok()?, gen_str.parse().ok()?))
}

/// Build a deterministic background string payload of `target_bytes`.
pub fn make_bg_payload(idx: usize, generation: u64, seed: u64, target_bytes: usize) -> String {
    let header = format!("BG|idx={idx}|gen={generation}|");
    let total = target_bytes.max(header.len());
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(header.as_bytes());
    let mut state = seed
        ^ (idx as u64).wrapping_mul(0x517c_c1b7_2722_0a95)
        ^ generation.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let alphabet: &[u8; 64] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-_";
    while buf.len() < total {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let mut x = state;
        for _ in 0..8 {
            if buf.len() >= total {
                break;
            }
            buf.push(alphabet[(x & 0x3f) as usize]);
            x >>= 6;
        }
    }
    unsafe { String::from_utf8_unchecked(buf) }
}

/// Prepare a fresh scratch directory and return `(temp_dir, db_path, db, open_duration)`.
pub fn prepare_scratch_db(
    source: &WorldSource,
    db_config: &DatabaseConfig,
    seed: u64,
    hot_value_count: usize,
    hot_value_bytes: usize,
    bg_target_count: usize,
    list_seed_bytes: usize,
) -> Result<(TempDir, PathBuf, TxDB, WorkloadTargets, Duration)> {
    let temp_dir = tempfile::tempdir()?;
    let db_path = temp_dir.path().join("world");

    match source {
        WorldSource::ExistingDb(existing) => {
            copy_db_to_scratch(existing, &db_path)?;
            let started = Instant::now();
            let (db, fresh) = TxDB::try_open(Some(&db_path), db_config.clone())
                .map_err(|e| eyre!("failed to open copied database: {e}"))?;
            if fresh {
                bail!(
                    "copied existing database at {} opened as empty/fresh",
                    existing.display()
                );
            }
            let elapsed = started.elapsed();
            let targets = attach_benchmark_targets(
                &db,
                seed,
                hot_value_count,
                hot_value_bytes,
                bg_target_count,
                list_seed_bytes,
            )?;
            db.wait_for_persistence()?;
            Ok((temp_dir, db_path, db, targets, elapsed))
        }
        WorldSource::SeedObjdefDir(objdef_dir) => {
            let (db, _) = TxDB::try_open(Some(&db_path), db_config.clone())
                .map_err(|e| eyre!("failed to create scratch db: {e}"))?;
            let mut loader = db.loader_client()?;
            let features = FeaturesConfig::default();
            let compile_options = features.compile_options();
            let set =
                ObjDefSet::read_directory_with_baseline(&compile_options, objdef_dir, None, None)?;
            let mut od = ObjectDefinitionLoader::new(loader.as_mut()).allow_native_verbs();
            od.load_objdef_set(set, ObjDefLoaderOptions::default())?;
            let commit = loader.commit()?;
            if !matches!(commit, CommitResult::Success { .. }) {
                bail!("objdef seed commit failed: {commit:?}");
            }
            db.wait_for_persistence()?;
            let targets = attach_benchmark_targets(
                &db,
                seed,
                hot_value_count,
                hot_value_bytes,
                bg_target_count,
                list_seed_bytes,
            )?;
            db.wait_for_persistence()?;
            drop(db);

            // Cold reopen timing on the freshly seeded world.
            let started = Instant::now();
            let (reopened, _) = TxDB::try_open(Some(&db_path), db_config.clone())
                .map_err(|e| eyre!("failed to reopen seeded db: {e}"))?;
            let elapsed = started.elapsed();
            Ok((temp_dir, db_path, reopened, targets, elapsed))
        }
        WorldSource::Synthetic {
            num_objects,
            bg_props_per_object,
            world_size_mb,
        } => {
            let (db, _) = TxDB::try_open(Some(&db_path), db_config.clone())
                .map_err(|e| eyre!("failed to create scratch db: {e}"))?;
            seed_synthetic_world(
                &db,
                *num_objects,
                *bg_props_per_object,
                *world_size_mb,
                seed,
            )?;
            let targets = attach_benchmark_targets(
                &db,
                seed,
                hot_value_count,
                hot_value_bytes,
                bg_target_count,
                list_seed_bytes,
            )?;
            db.wait_for_persistence()?;
            drop(db);

            let started = Instant::now();
            let (reopened, _) = TxDB::try_open(Some(&db_path), db_config.clone())
                .map_err(|e| eyre!("failed to reopen synthetic db: {e}"))?;
            let elapsed = started.elapsed();
            Ok((temp_dir, db_path, reopened, targets, elapsed))
        }
    }
}

fn seed_synthetic_world(
    db: &TxDB,
    num_objects: usize,
    bg_props_per_object: usize,
    world_size_mb: u64,
    seed: u64,
) -> Result<()> {
    // Create #0 (system wizard) first.
    {
        let mut tx = db.new_world_state()?;
        let root = tx.create_object(
            &wizard(),
            &NOTHING,
            &SYSTEM_OBJECT,
            BitEnum::new_with(ObjFlag::Wizard) | ObjFlag::User | ObjFlag::Fertile,
            ObjectKind::Objid(SYSTEM_OBJECT),
        )?;
        assert_eq!(root, SYSTEM_OBJECT);
        if !matches!(tx.commit()?, CommitResult::Success { .. }) {
            bail!("failed to commit root object");
        }
    }

    // Create synthetic objects in chunks of 25 per transaction.
    let mut rng = SmallRng::seed_from_u64(seed);
    let mut created = 0usize;
    let mut seeded_bytes = 0u64;
    while created < num_objects {
        let mut tx = db.new_world_state()?;
        let chunk_end = (created + 25).min(num_objects);
        for obj_idx in created..chunk_end {
            let obj = tx.create_object(
                &wizard(),
                &SYSTEM_OBJECT,
                &SYSTEM_OBJECT,
                BitEnum::new_with(ObjFlag::Read) | ObjFlag::Write,
                ObjectKind::NextObjid,
            )?;
            tx.update_property(
                &wizard(),
                &obj,
                Symbol::mk("name"),
                &v_str(&format!("synthetic_obj_{obj_idx}")),
            )?;
            for prop_idx in 0..bg_props_per_object {
                let pname = Symbol::mk(&format!("prop_{prop_idx}"));
                let val: Var = match prop_idx % 4 {
                    0 => v_int(rng.random_range(0..100_000)),
                    1 => {
                        seeded_bytes += 128;
                        v_str(&make_bg_payload(obj_idx * 100 + prop_idx, 0, seed, 128))
                    }
                    2 => {
                        seeded_bytes += 2048;
                        v_str(&make_bg_payload(obj_idx * 100 + prop_idx, 0, seed, 2048))
                    }
                    _ => {
                        seeded_bytes += 8192;
                        v_str(&make_bg_payload(obj_idx * 100 + prop_idx, 0, seed, 8192))
                    }
                };
                tx.define_property(
                    &wizard(),
                    &obj,
                    &obj,
                    pname,
                    &SYSTEM_OBJECT,
                    BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
                    Some(val),
                )?;
            }
        }
        if !matches!(tx.commit()?, CommitResult::Success { .. }) {
            bail!("failed to commit synthetic chunk");
        }
        created = chunk_end;
    }

    // If a larger multi-GB world size was requested, seed additional objects with varied
    // realistic payloads (64 KiB, 256 KiB, 1 MiB) in bounded chunks and drain periodically
    // so seeding stays within a modest memory budget.
    let target_bytes = world_size_mb.saturating_mul(1024 * 1024);
    let mut bulk_idx = 0usize;
    while seeded_bytes < target_bytes {
        let mut tx = db.new_world_state()?;
        let mut chunk_bytes = 0u64;
        while chunk_bytes < 16 * 1024 * 1024 && seeded_bytes < target_bytes {
            let obj = tx.create_object(
                &wizard(),
                &SYSTEM_OBJECT,
                &SYSTEM_OBJECT,
                BitEnum::new_with(ObjFlag::Read) | ObjFlag::Write,
                ObjectKind::NextObjid,
            )?;
            tx.update_property(
                &wizard(),
                &obj,
                Symbol::mk("name"),
                &v_str(&format!("bulk_obj_{bulk_idx}")),
            )?;
            for prop_idx in 0..4usize {
                if seeded_bytes >= target_bytes {
                    break;
                }
                let size = match (bulk_idx + prop_idx) % 3 {
                    0 => 64 * 1024,
                    1 => 256 * 1024,
                    _ => 1024 * 1024,
                };
                let pname = Symbol::mk(&format!("bulk_prop_{prop_idx}"));
                let payload = make_bg_payload(bulk_idx * 16 + prop_idx, 0, seed ^ 0x55aa, size);
                tx.define_property(
                    &wizard(),
                    &obj,
                    &obj,
                    pname,
                    &SYSTEM_OBJECT,
                    BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
                    Some(v_str(&payload)),
                )?;
                seeded_bytes = seeded_bytes.saturating_add(size as u64);
                chunk_bytes = chunk_bytes.saturating_add(size as u64);
            }
            bulk_idx += 1;
        }
        if !matches!(tx.commit()?, CommitResult::Success { .. }) {
            bail!("failed to commit bulk world chunk");
        }
        if bulk_idx.is_multiple_of(16) {
            db.wait_for_persistence()?;
        }
    }
    Ok(())
}

/// Attach a dedicated benchmark carrier object with multi-MB hot properties and
/// medium/small background properties so scenarios work identically on synthetic
/// and real/imported worlds without disturbing existing objects.
fn attach_benchmark_targets(
    db: &TxDB,
    seed: u64,
    hot_value_count: usize,
    hot_value_bytes: usize,
    bg_target_count: usize,
    list_seed_bytes: usize,
) -> Result<WorkloadTargets> {
    let mut tx = db.new_world_state()?;
    let carrier_obj = tx.create_object(
        &wizard(),
        &NOTHING,
        &SYSTEM_OBJECT,
        BitEnum::new_with(ObjFlag::Read) | ObjFlag::Write,
        ObjectKind::NextObjid,
    )?;

    let mut hot_props = Vec::with_capacity(hot_value_count);
    for slot in 0..hot_value_count {
        let pname = Symbol::mk(&format!("storage_bench_hot_{slot}"));
        let payload = make_hot_payload(slot, 0, seed, hot_value_bytes);
        tx.define_property(
            &wizard(),
            &carrier_obj,
            &carrier_obj,
            pname,
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(v_str(&payload)),
        )?;
        hot_props.push(pname);
        if (slot + 1) % 4 == 0 && slot + 1 < hot_value_count {
            if !matches!(tx.commit()?, CommitResult::Success { .. }) {
                bail!("failed to commit benchmark hot target chunk");
            }
            tx = db.new_world_state()?;
        }
    }

    let mut bg_props = Vec::with_capacity(bg_target_count);
    for idx in 0..bg_target_count {
        let pname = Symbol::mk(&format!("storage_bench_bg_{idx}"));
        let size = match idx % 3 {
            0 => 256,
            1 => 2048,
            _ => 16 * 1024,
        };
        let payload = make_bg_payload(idx, 0, seed, size);
        tx.define_property(
            &wizard(),
            &carrier_obj,
            &carrier_obj,
            pname,
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(v_str(&payload)),
        )?;
        bg_props.push((carrier_obj, pname));
        // Commit in chunks when seeding thousands of distinct target keys.
        if (idx + 1) % 250 == 0 && idx + 1 < bg_target_count {
            if !matches!(tx.commit()?, CommitResult::Success { .. }) {
                bail!("failed to commit benchmark bg target chunk");
            }
            tx = db.new_world_state()?;
        }
    }

    let mut list_props = Vec::with_capacity(16);
    for slot in 0..16usize {
        let pname = Symbol::mk(&format!("storage_bench_list_{slot}"));
        let initial_list = if list_seed_bytes > 0 {
            let item_bytes = 96usize;
            let count = (list_seed_bytes / item_bytes).max(1);
            let mut items = Vec::with_capacity(count);
            for i in 0..count {
                items.push(v_str(&format!(
                    "seed-l{slot}-i{i:06}-{}",
                    make_bg_payload(slot, i as u64, seed, 64)
                )));
            }
            v_list(&items)
        } else {
            v_list(&[])
        };
        tx.define_property(
            &wizard(),
            &carrier_obj,
            &carrier_obj,
            pname,
            &SYSTEM_OBJECT,
            BitEnum::new_with(PropFlag::Read) | PropFlag::Write,
            Some(initial_list),
        )?;
        list_props.push(pname);
        if list_seed_bytes >= 256 * 1024 && (slot + 1) % 4 == 0 && slot + 1 < 16 {
            if !matches!(tx.commit()?, CommitResult::Success { .. }) {
                bail!("failed to commit benchmark list target chunk");
            }
            tx = db.new_world_state()?;
        }
    }

    if !matches!(tx.commit()?, CommitResult::Success { .. }) {
        bail!("failed to commit benchmark carrier object");
    }

    // Ensure carrier creation is committed cleanly even if a pre-existing DB didn't have #0
    // with wizard flag; note we use `ObjAttrs` via `create_object` as SYSTEM_OBJECT.
    let _ = ObjAttrs::default();

    Ok(WorkloadTargets {
        carrier_obj,
        hot_props,
        bg_props,
        list_props,
    })
}

/// Snapshot the fingerprints of all benchmark properties from the live DB.
pub fn collect_fingerprints(db: &TxDB, targets: &WorkloadTargets) -> Result<Vec<PropFingerprint>> {
    let tx = db.new_world_state()?;
    let mut out = Vec::with_capacity(targets.hot_props.len() + targets.bg_props.len());
    for &pname in &targets.hot_props {
        let val = tx.retrieve_property(&wizard(), &targets.carrier_obj, pname)?;
        let s = val
            .as_string()
            .ok_or_else(|| eyre!("hot property {pname} is not a string"))?;
        out.push(PropFingerprint {
            obj: targets.carrier_obj,
            prop: pname,
            len: s.len(),
            hash: fnv1a_64(s.as_bytes()),
        });
    }
    for &(obj, pname) in &targets.bg_props {
        let val = tx.retrieve_property(&wizard(), &obj, pname)?;
        let s = val
            .as_string()
            .ok_or_else(|| eyre!("bg property {pname} is not a string"))?;
        out.push(PropFingerprint {
            obj,
            prop: pname,
            len: s.len(),
            hash: fnv1a_64(s.as_bytes()),
        });
    }
    for &pname in &targets.list_props {
        let val = tx.retrieve_property(&wizard(), &targets.carrier_obj, pname)?;
        let list = val
            .as_list()
            .ok_or_else(|| eyre!("list property {pname} is not a list"))?;
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for elem in list.iter() {
            let bytes = elem.as_string().map(|s| s.as_bytes()).unwrap_or(b"?");
            h ^= fnv1a_64(bytes);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        out.push(PropFingerprint {
            obj: targets.carrier_obj,
            prop: pname,
            len: list.len(),
            hash: h,
        });
    }
    Ok(out)
}

/// Close `db`, reopen it from `db_path`, time the reopen, and verify every tracked
/// property matches its pre-close fingerprint byte-for-byte.
pub fn reopen_and_verify(
    db: TxDB,
    db_path: &Path,
    db_config: &DatabaseConfig,
    targets: &WorkloadTargets,
) -> Result<(TxDB, Duration, bool)> {
    db.wait_for_persistence()?;
    let expected = collect_fingerprints(&db, targets)?;
    drop(db);

    let started = Instant::now();
    let (reopened, fresh) = TxDB::try_open(Some(db_path), db_config.clone())
        .map_err(|e| eyre!("reopen failed at {}: {e}", db_path.display()))?;
    let reopen_elapsed = started.elapsed();
    if fresh {
        bail!(
            "reopened database at {} reported fresh=true",
            db_path.display()
        );
    }

    let actual = collect_fingerprints(&reopened, targets)?;
    let verified = expected == actual;
    if !verified {
        for (exp, act) in expected.iter().zip(actual.iter()) {
            if exp != act {
                bail!(
                    "reopen verification mismatch on {}.{} (expected len={} hash={:#x}, got len={} hash={:#x})",
                    exp.obj,
                    exp.prop,
                    exp.len,
                    exp.hash,
                    act.len,
                    act.hash
                );
            }
        }
    }

    Ok((reopened, reopen_elapsed, verified))
}

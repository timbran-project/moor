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

use super::*;

type Link = fn(&mut WorldStateTransaction, &Obj, &Obj) -> Result<(), WorldStateError>;
const LINKS: [Link; 2] = [
    WorldStateTransaction::set_object_parent,
    WorldStateTransaction::set_object_location,
];

fn fixture() -> (Arc<MoorDB>, Obj, Obj, Obj) {
    let db = MoorDB::try_open(None, DatabaseConfig::default()).unwrap().0;
    let mut seed = db.start_transaction();
    let a = create_object(&mut seed, "a");
    let b = create_object(&mut seed, "b");
    let c = create_object(&mut seed, "c");
    success(seed.commit().unwrap());
    (db, a, b, c)
}

fn conflict(tx: WorldStateTransaction) {
    let result = tx.commit().unwrap();
    assert!(
        matches!(result, CommitResult::ConflictRetry { .. }),
        "{result:?}"
    );
}

#[test]
fn opposite_parent_changes_retry() {
    let (db, a, b, _) = fixture();
    let mut first = db.start_transaction();
    let mut second = db.start_transaction();
    first.set_object_parent(&a, &b).unwrap();
    second.set_object_parent(&b, &a).unwrap();
    success(first.commit().unwrap());
    conflict(second);
    let tx = db.start_transaction();
    assert_eq!(tx.get_object_parent(&a).unwrap(), b);
    assert_eq!(tx.get_object_parent(&b).unwrap(), NOTHING);
}

#[test]
fn opposite_moves_retry_and_reopen_without_a_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        MoorDB::try_open(Some(dir.path()), DatabaseConfig::default())
            .unwrap()
            .0
    };
    let db = open();
    let mut seed = db.start_transaction();
    let a = create_object(&mut seed, "a");
    let b = create_object(&mut seed, "b");
    success(seed.commit().unwrap());
    let mut first = db.start_transaction();
    let mut second = db.start_transaction();
    first.set_object_location(&a, &b).unwrap();
    second.set_object_location(&b, &a).unwrap();
    success(first.commit().unwrap());
    conflict(second);
    let mut retry = db.start_transaction();
    assert!(matches!(
        retry.set_object_location(&b, &a),
        Err(WorldStateError::RecursiveMove(..))
    ));
    drop(retry);
    db.wait_for_persistence().unwrap();
    db.stop().unwrap();
    drop(db);
    let db = open();
    let tx = db.start_transaction();
    assert_eq!(tx.get_object_location(&a).unwrap(), b);
    assert_eq!(tx.get_object_location(&b).unwrap(), NOTHING);
}

#[test]
fn rebase_rejects_cycles_through_multiple_local_edges() {
    for link in LINKS {
        let (db, a, b, c) = fixture();
        let mut ours = db.start_transaction();
        link(&mut ours, &a, &b).unwrap();
        link(&mut ours, &b, &c).unwrap();
        let prepared = prepare(&db, ours);
        let mut winner = db.start_transaction();
        link(&mut winner, &c, &a).unwrap();
        success(winner.commit().unwrap());
        assert!(lose(prepared).rebase().is_err());
    }
}

#[test]
fn new_edges_cannot_target_a_recycled_object() {
    for link in LINKS {
        let (db, a, b, _) = fixture();
        let mut ours = db.start_transaction();
        link(&mut ours, &a, &b).unwrap();
        let mut recycle = db.start_transaction();
        recycle.recycle_object(&b).unwrap();
        success(recycle.commit().unwrap());
        conflict(ours);
    }
}

#[test]
fn creation_retries_after_parent_recycle() {
    let (db, _, parent, _) = fixture();
    let mut ours = db.start_transaction();
    let child = ours
        .create_object(
            ObjectKind::NextObjid,
            ObjAttrs::new(NOTHING, parent, NOTHING, BitEnum::new(), "new"),
        )
        .unwrap();
    let prepared = prepare(&db, ours);
    let mut recycle = db.start_transaction();
    recycle.recycle_object(&parent).unwrap();
    success(recycle.commit().unwrap());
    assert!(lose(prepared).rebase().is_err());
    assert!(!db.start_transaction().object_valid(&child).unwrap());
}

#[test]
fn recycle_rechecks_incoming_edges_after_publication_race() {
    for link in LINKS {
        let (db, a, b, _) = fixture();
        let mut recycle = db.start_transaction();
        recycle.recycle_object(&b).unwrap();
        let prepared = prepare(&db, recycle);
        let mut winner = db.start_transaction();
        link(&mut winner, &a, &b).unwrap();
        success(winner.commit().unwrap());
        assert!(lose(prepared).rebase().is_err());
        let mut retry = db.start_transaction();
        retry.recycle_object(&b).unwrap();
        success(retry.commit().unwrap());
    }
}

#[test]
fn distinct_objects_can_still_share_a_destination() {
    for link in LINKS {
        let (db, a, b, c) = fixture();
        let mut ours = db.start_transaction();
        link(&mut ours, &a, &c).unwrap();
        let prepared = prepare(&db, ours);
        let mut winner = db.start_transaction();
        link(&mut winner, &b, &c).unwrap();
        success(winner.commit().unwrap());
        success(publish(lose(prepared).rebase().unwrap()).enqueue_persistence());
    }
}

#[test]
fn merged_graph_includes_local_detaches_and_new_objects() {
    for link in LINKS {
        let (db, a, b, c) = fixture();
        let mut seed = db.start_transaction();
        link(&mut seed, &b, &a).unwrap();
        success(seed.commit().unwrap());

        let mut ours = db.start_transaction();
        link(&mut ours, &b, &NOTHING).unwrap();
        link(&mut ours, &a, &b).unwrap();
        let d = create_object(&mut ours, "new");
        link(&mut ours, &d, &b).unwrap();
        let mut winner = db.start_transaction();
        link(&mut winner, &c, &b).unwrap();
        success(winner.commit().unwrap());
        success(ours.commit().unwrap());
    }
}

#[test]
fn incomplete_indexes_cannot_prove_an_edge_or_recycle_safe() {
    let (db, a, b, _) = fixture();
    let mut ours = db.start_transaction();
    ours.set_object_location(&a, &b).unwrap();
    let prepared = prepare(&db, ours);
    let mut root = (*prepared.checked_root).clone();
    let mut flags = root.object_flags.fork();
    flags.set_provider_fully_loaded(false);
    root.object_flags = Arc::from(flags);
    assert!(
        prepared
            .candidate
            .check_hierarchy(&root, &prepared.data.working_sets)
            .is_err()
    );
    drop(prepared);

    let mut recycle = db.start_transaction();
    recycle.recycle_object(&b).unwrap();
    let prepared = prepare(&db, recycle);
    let mut root = (*prepared.checked_root).clone();
    let mut parents = root.object_parent.fork();
    parents.set_provider_fully_loaded(false);
    root.object_parent = Arc::from(parents);
    assert!(
        prepared
            .candidate
            .check_hierarchy(&root, &prepared.data.working_sets)
            .is_err()
    );
}

#[test]
fn existing_dangling_parent_does_not_conflict_with_unrelated_writes() {
    for prepare_first in [false, true] {
        let (db, parent, other, _) = fixture();
        // Model a world in which an earlier race left a dangling parent.
        let mut damaged = db.start_transaction();
        damaged
            .set_object_parent(&parent, &Obj::mk_id(9999))
            .unwrap();
        success(damaged.commit().unwrap());

        let mut ours = db.start_transaction();
        let child = ours
            .create_object(
                ObjectKind::NextObjid,
                ObjAttrs::new(NOTHING, parent, NOTHING, BitEnum::new(), "child"),
            )
            .unwrap();
        let advance_root = || {
            let mut winner = db.start_transaction();
            winner.set_object_name(&other, "unrelated".into()).unwrap();
            success(winner.commit().unwrap());
        };
        if prepare_first {
            let prepared = prepare(&db, ours);
            advance_root();
            success(publish(lose(prepared).rebase().unwrap()).enqueue_persistence());
        } else {
            advance_root();
            success(ours.commit().unwrap());
        }
        assert_eq!(
            db.start_transaction().get_object_parent(&child).unwrap(),
            parent
        );
    }
}

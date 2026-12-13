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

//! Repair of location rows that refer to objects that do not exist.
//!
//! Before `move()` checked its arguments, a caller with wizard permissions could move an object
//! that did not exist, or move an object into one that did not exist. Both wrote an
//! `object_location` row, and the first also wrote an `object_last_move` row. Contents are derived
//! from `object_location`, so such a row made `#-1` or a recycled object number appear in a room's
//! contents. This pass removes those rows when an existing database is opened.

use super::{database_error, upsert};
use crate::engine::moor_db::{MoorDB, WorldStateTransaction};
use moor_common::model::{CommitResult, WorldStateError};
use moor_var::{NOTHING, Obj};
use std::{collections::HashSet, sync::Arc};
use tracing::{debug, warn};

/// What a repair pass changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LocationRepair {
    /// Objects that do not exist but had a location, with the location they were removed from.
    pub(crate) removed: Vec<(Obj, Obj)>,
    /// Objects whose location did not exist, with that location. They are now in `#-1`.
    pub(crate) relocated: Vec<(Obj, Obj)>,
    /// Number of last-move records removed because their object does not exist.
    pub(crate) last_moves_removed: usize,
}

impl LocationRepair {
    fn is_empty(&self) -> bool {
        self.removed.is_empty() && self.relocated.is_empty() && self.last_moves_removed == 0
    }
}

impl WorldStateTransaction {
    /// Remove location and last-move rows for objects that do not exist, and move objects whose
    /// location does not exist to `#-1`, as recycling that location would have done.
    pub(crate) fn repair_object_locations(&mut self) -> Result<LocationRepair, WorldStateError> {
        let objects: HashSet<Obj> = self
            .object_flags
            .scan(&|_, _| true)
            .map_err(|e| database_error(&e, format!("Error scanning objects: {e:?}")))?
            .into_iter()
            .map(|(obj, _)| obj)
            .collect();

        let suspect = self
            .object_location
            .scan(&|what, location| {
                !objects.contains(what) || (!location.is_nothing() && !objects.contains(location))
            })
            .map_err(|e| database_error(&e, format!("Error scanning object locations: {e:?}")))?;
        let stale_last_moves = self
            .object_last_move
            .scan(&|what, _| !objects.contains(what))
            .map_err(|e| database_error(&e, format!("Error scanning last moves: {e:?}")))?;

        let mut repair = LocationRepair::default();
        for (what, location) in suspect {
            if !objects.contains(&what) {
                self.object_location.delete(&what).map_err(|e| {
                    database_error(&e, format!("Error deleting object location: {e:?}"))
                })?;
                repair.removed.push((what, location));
                continue;
            }
            upsert(&mut self.object_location, what, NOTHING)
                .map_err(|e| database_error(&e, format!("Error setting object location: {e:?}")))?;
            repair.relocated.push((what, location));
        }
        for (what, _) in stale_last_moves {
            self.object_last_move
                .delete(&what)
                .map_err(|e| database_error(&e, format!("Error deleting last move: {e:?}")))?;
            repair.last_moves_removed += 1;
        }
        Ok(repair)
    }
}

/// Run the repair against a database that has just been opened, and log what it changed.
///
/// A failure is logged and leaves the database as it was; it does not stop the open.
pub(crate) fn repair_on_open(db: &Arc<MoorDB>) {
    let mut tx = db.start_transaction();
    let repair = match tx.repair_object_locations() {
        Ok(repair) => repair,
        Err(e) => {
            warn!("Could not check object locations: {e}");
            return;
        }
    };
    if repair.is_empty() {
        return;
    }
    match tx.commit() {
        Ok(CommitResult::Success { .. }) => {}
        Ok(CommitResult::ConflictRetry { .. }) => {
            warn!("Could not repair object locations: the repair conflicted with another commit");
            return;
        }
        Err(e) => {
            warn!("Could not repair object locations: {e}");
            return;
        }
    }

    for (what, location) in &repair.removed {
        debug!("Removed {what}, which does not exist, from the contents of {location}");
    }
    for (what, location) in &repair.relocated {
        debug!("Moved {what} to #-1; its location {location} does not exist");
    }
    warn!(
        "Repaired object locations: removed {} entries for objects that do not exist, moved {} \
         objects out of locations that do not exist, removed {} stale last-move records",
        repair.removed.len(),
        repair.relocated.len(),
        repair.last_moves_removed
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DatabaseConfig;
    use moor_common::model::{ObjAttrs, ObjectKind, ValSet};

    fn commit(tx: WorldStateTransaction) {
        assert!(matches!(tx.commit().unwrap(), CommitResult::Success { .. }));
    }

    #[test]
    fn reopening_removes_locations_of_objects_that_do_not_exist() {
        let tempdir = tempfile::tempdir().unwrap();
        let path = tempdir.path();
        let missing = Obj::mk_id(999);

        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        let mut tx = db.start_transaction();
        let room = tx
            .create_object(ObjectKind::NextObjid, ObjAttrs::default())
            .unwrap();
        let thing = tx
            .create_object(ObjectKind::NextObjid, ObjAttrs::default())
            .unwrap();
        let stranded = tx
            .create_object(ObjectKind::NextObjid, ObjAttrs::default())
            .unwrap();
        tx.set_object_location(&thing, &room).unwrap();
        tx.set_last_move(&thing, NOTHING).unwrap();
        // The rows an unchecked move() used to leave behind.
        tx.set_object_location(&NOTHING, &room).unwrap();
        tx.set_last_move(&NOTHING, NOTHING).unwrap();
        tx.set_object_location(&missing, &room).unwrap();
        tx.set_object_location(&stranded, &missing).unwrap();
        commit(tx);
        db.stop().unwrap();
        drop(db);

        let db = MoorDB::try_open(Some(path), DatabaseConfig::default())
            .unwrap()
            .0;
        let mut tx = db.start_transaction();
        let contents: Vec<Obj> = tx.get_object_contents(&room).unwrap().iter().collect();
        assert_eq!(contents, vec![thing]);
        assert_eq!(tx.get_object_location(&thing).unwrap(), room);
        assert_eq!(tx.get_object_location(&stranded).unwrap(), NOTHING);
        assert!(tx.get_object_contents(&missing).unwrap().is_empty());
        // Nothing is left for a second pass, and the valid object's last move is kept.
        assert_eq!(
            tx.repair_object_locations().unwrap(),
            LocationRepair::default()
        );
        assert!(tx.object_last_move.get(&thing).unwrap().is_some());
        assert!(tx.object_last_move.get(&NOTHING).unwrap().is_none());
    }
}

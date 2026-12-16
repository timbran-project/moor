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

//! Validate the merged object graph when another writer has published since
//! the transaction began. Disjoint writes can still close a cycle, or leave
//! an incoming edge that a concurrent recycle never saw.

use super::super::{DatabaseRelation, RelationWorkingSets, WorldStateSnapshot};
use crate::tx::{OpType, make_conflict_info};
use ahash::AHashMap;
use moor_common::model::{ConflictInfo, ConflictType};
use moor_var::{Obj, Symbol};
use std::collections::hash_map::Entry;

fn conflict(relation: DatabaseRelation, object: &Obj) -> ConflictInfo {
    make_conflict_info(
        Symbol::mk(relation.as_str()),
        object,
        ConflictType::ConcurrentWrite,
    )
}

impl WorldStateSnapshot {
    pub(super) fn check_hierarchy(
        &self,
        root: &Self,
        writes: &RelationWorkingSets,
    ) -> Result<(), ConflictInfo> {
        if writes.object_parent.is_empty()
            && writes.object_location.is_empty()
            && writes.object_flags.is_empty()
        {
            return Ok(());
        }

        for (relation, changes, previous, links) in [
            (
                DatabaseRelation::ObjectParent,
                &writes.object_parent,
                &root.object_parent,
                &self.object_parent,
            ),
            (
                DatabaseRelation::ObjectLocation,
                &writes.object_location,
                &root.object_location,
                &self.object_location,
            ),
        ] {
            // Use the input root's loading state. Applying the transaction can
            // itself mark the candidate index fully loaded.
            let mut visited = AHashMap::new();
            for (source, op) in changes.tuples_ref() {
                if matches!(op.operation, OpType::Delete) {
                    continue;
                }
                if !previous.is_provider_fully_loaded()
                    || !root.object_flags.is_provider_fully_loaded()
                {
                    return Err(conflict(relation, source));
                }

                let mut object = *source;
                while !object.is_nothing() {
                    // One outgoing edge per object. Revisiting this walk is a
                    // cycle. Joining an earlier, completed walk is safe.
                    match visited.entry(object) {
                        Entry::Occupied(entry) if entry.get() == source => {
                            return Err(conflict(relation, source));
                        }
                        Entry::Occupied(_) => break,
                        Entry::Vacant(entry) => {
                            entry.insert(*source);
                        }
                    }
                    if self.object_flags.index_lookup(&object).is_none() {
                        // A dangling ancestor already absent at transaction start
                        // cannot be fixed by retrying after an unrelated commit.
                        // Keep walking any surviving edges to detect cycles.
                        let base = writes.object_flags.base_index();
                        if !base.is_provider_fully_loaded()
                            || base.index_lookup(&object).is_some()
                            || writes.object_flags.tuples_ref().contains_key(&object)
                        {
                            return Err(conflict(DatabaseRelation::ObjectFlags, &object));
                        }
                    }
                    let Some(edge) = links.index_lookup(&object) else {
                        break;
                    };
                    object = edge.value;
                }
            }

            // The candidate's reverse index already excludes children and
            // contents this transaction moved away, deleted or renumbered.
            for (object, op) in writes.object_flags.tuples_ref() {
                if matches!(op.operation, OpType::Delete)
                    && (!previous.is_provider_fully_loaded()
                        || !links.has_secondary_index()
                        || !links.get_by_codomain(object).is_empty())
                {
                    return Err(conflict(relation, object));
                }
            }
        }
        Ok(())
    }
}

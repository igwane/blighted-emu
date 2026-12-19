// SPDX-License-Identifier: AGPL-3.0-or-later
//! The weapon trees and ability keys of a start: the tree picks of the progression point state
//! (3681, its spent points list) and the mapped abilities of the ability state (185).
//!
//! No GM line sets a tree, so the bot gives our character retail's trees with the client's own
//! point calls, in passes: each pass compares retail's start with what our server last sent,
//! and sends the calls that close the gap ([`tree_calls`]). A tree with a pick that retail does
//! not have is reset first (186); then the missing picks go in (1112, one 2857 after them);
//! then the ability keys (2701). Our server refuses a pick whose required pick is not in yet,
//! and the next pass sends it again, so the bot needs no tree data of its own.

use std::collections::{BTreeMap, BTreeSet};

use nw_messages::FacetHeader;
use nw_messages::GAME_EVENTS_CHILD;
use nw_messages::abilities::{AbilityState, PersistentAbilities};
use nw_messages::facet::component::STATS_CHILD;
use nw_messages::points_client::{ABILITY_TARGET, PROGRESSION_POINT_TARGET, PointsClientMsg};
use nw_messages::progression_points::{PointEntry, ProgressionPointState};
use nw_rep_client::rewrite::TargetForm;

use crate::setup::Kept;

/// The flag of every retail 186 (`nw_messages::points_client`, the sword table's respec).
const RESPEC_FLAG: u8 = 0;
/// An ability slot that holds no ability (2701 with it empties the slot).
const NO_ABILITY: u32 = 0;
/// The component of the 1112: the progression points, on the game events child.
const POINTS_FORM: TargetForm = TargetForm::Child {
    child: GAME_EVENTS_CHILD,
    component: PROGRESSION_POINT_TARGET,
};
/// The component of the 2857, 2701 and 186: the abilities, on the stats child.
const ABILITY_FORM: TargetForm = TargetForm::Child {
    child: STATS_CHILD,
    component: ABILITY_TARGET,
};

/// The trees of one side as its server sent them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeState {
    /// The spent points list (3681 child 3).
    points: Kept<PointEntry>,
    /// The last persistent ability state (185 child 0).
    abilities: Option<PersistentAbilities>,
    /// The lists came, in whole or in part, from another ledger of the character
    /// ([`TreeState::fill_from`]).
    borrowed: bool,
}

impl TreeState {
    /// Adds a progression point state.
    pub(crate) fn add_points(&mut self, state: &ProgressionPointState) {
        self.points.apply(state.point_entries.as_ref());
    }

    /// Adds an ability state: a sent child 0 replaces the last.
    pub(crate) fn add_abilities(&mut self, state: &AbilityState) {
        if let Some(persistent) = &state.persistent {
            self.abilities = Some(persistent.clone());
        }
    }

    /// This side with the lists of `other`, a start of the same character that has them whole,
    /// where this ledger did not send its own: a ledger that starts after the login sends only
    /// the changed points. The points this ledger changed stay on top of the other's list
    /// (Inferred: the server keeps a character's list order from session to session).
    pub(crate) fn fill_from(&mut self, other: &Self) {
        if !self.points.whole && other.points.whole {
            let mut points = other.points.clone();
            for (index, entry) in self.points.sent() {
                points.known.insert(index, entry);
                points.len = points.len.max(index.saturating_add(1));
            }
            self.points = points;
            self.borrowed = true;
        }
        if self.abilities.is_none() && other.abilities.is_some() {
            self.abilities.clone_from(&other.abilities);
            self.borrowed = true;
        }
    }

    /// What the start's trees cannot match, if anything.
    pub(crate) fn cannot(&self) -> Option<String> {
        if !self.points.whole || self.abilities.is_none() {
            return Some(
                "weapon trees: no whole spent points list (3681) and ability state (185) before \
                 the start; our character keeps the trees it has"
                    .to_owned(),
            );
        }
        self.borrowed.then(|| {
            "weapon trees: the spent points or the ability keys come from another ledger of the \
             character, with this ledger's changes on top (Inferred)"
                .to_owned()
        })
    }

    /// The level of each point of the weapon pools (the ability tables), by point.
    fn weapon_levels(&self, pools: &[u32]) -> BTreeMap<u32, (u32, u16)> {
        self.points
            .sent()
            .map(|(_, entry)| entry)
            .filter(|entry| entry.level > 0 && pools.contains(&entry.pool))
            .map(|entry| (entry.point, (entry.pool, entry.level)))
            .collect()
    }
}

/// One point call of the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeCall {
    /// 186: reset the tree at position `table` of our ability state.
    Respec {
        /// The table's position.
        table: u16,
    },
    /// 1112: `points` more points into `point` of `pool`.
    Assign {
        /// The weapon pool.
        pool: u32,
        /// The point.
        point: u32,
        /// The points to add.
        points: u32,
    },
    /// 2857: apply the assigned points.
    Apply,
    /// 2701: put `ability` into slot `slot` of the table at position `table`.
    Map {
        /// The table's position.
        table: u16,
        /// The slot.
        slot: u32,
        /// The ability; [`NO_ABILITY`] empties the slot.
        ability: u32,
    },
}

impl TreeCall {
    /// The call as `entity` sends it.
    pub fn message(self, entity: u64) -> PointsClientMsg {
        let header = |form: TargetForm| FacetHeader {
            target: form.target_of(entity),
            entity,
        };
        match self {
            Self::Respec { table } => PointsClientMsg::MasteryTreeRespec {
                header: header(ABILITY_FORM),
                table,
                flag: RESPEC_FLAG,
            },
            Self::Assign {
                pool,
                point,
                points,
            } => PointsClientMsg::AssignPoolPoints {
                header: header(POINTS_FORM),
                pool,
                point,
                points,
            },
            Self::Apply => PointsClientMsg::ApplyAbilityPoints {
                header: header(ABILITY_FORM),
            },
            Self::Map {
                table,
                slot,
                ability,
            } => PointsClientMsg::ChangeMappedAbility {
                header: header(ABILITY_FORM),
                table,
                slot,
                ability,
            },
        }
    }
}

/// Why no call can close the gap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeGap {
    /// Retail's start has no whole trees ([`TreeState::cannot`]).
    RetailUnknown,
    /// Our server sent no whole trees.
    OursUnknown,
    /// Our ability state has no table of this id, so no position names it.
    NoTable(u32),
}

/// The calls of the next pass that bring `ours` to `retail`; none when they match. The resets
/// come alone (their effect shows in the next pass), then the missing picks with one apply,
/// then the ability keys.
///
/// # Errors
///
/// Returns [`TreeGap`] when a side's trees are not known or a table has no position.
pub fn tree_calls(retail: &TreeState, ours: &TreeState) -> Result<Vec<TreeCall>, TreeGap> {
    let retail_abilities = retail
        .abilities
        .as_ref()
        .filter(|_| retail.points.whole)
        .ok_or(TreeGap::RetailUnknown)?;
    let our_abilities = ours
        .abilities
        .as_ref()
        .filter(|_| ours.points.whole)
        .ok_or(TreeGap::OursUnknown)?;
    let position = |table: u32| {
        our_abilities
            .tables
            .iter()
            .position(|ours| ours.table == table)
            .and_then(|at| u16::try_from(at).ok())
            .ok_or(TreeGap::NoTable(table))
    };
    let pools: Vec<u32> = retail_abilities
        .tables
        .iter()
        .map(|table| table.table)
        .collect();
    let retail_levels = retail.weapon_levels(&pools);
    let our_levels = ours.weapon_levels(&pools);
    let level_in = |levels: &BTreeMap<u32, (u32, u16)>, point: u32| {
        levels.get(&point).map_or(0, |(_, level)| *level)
    };
    let reset: BTreeSet<u32> = our_levels
        .iter()
        .filter(|(point, (_, level))| *level > level_in(&retail_levels, **point))
        .map(|(_, (pool, _))| *pool)
        .collect();
    if !reset.is_empty() {
        return reset
            .into_iter()
            .map(|pool| {
                Ok(TreeCall::Respec {
                    table: position(pool)?,
                })
            })
            .collect();
    }
    let mut calls: Vec<TreeCall> = retail_levels
        .iter()
        .filter_map(|(point, (pool, level))| {
            let have = level_in(&our_levels, *point);
            (have < *level).then(|| TreeCall::Assign {
                pool: *pool,
                point: *point,
                points: u32::from(level - have),
            })
        })
        .collect();
    if !calls.is_empty() {
        calls.push(TreeCall::Apply);
        return Ok(calls);
    }
    for table in &retail_abilities.tables {
        let our_slots = our_abilities
            .tables
            .iter()
            .find(|ours| ours.table == table.table)
            .map(|ours| ours.slots.as_slice())
            .unwrap_or_default();
        for (slot, mapped) in (0..).zip(&table.slots) {
            let ours = our_slots
                .get(usize::try_from(slot).unwrap_or(usize::MAX))
                .map_or(NO_ABILITY, |ours| ours.ability);
            if ours != mapped.ability {
                calls.push(TreeCall::Map {
                    table: position(table.table)?,
                    slot,
                    ability: mapped.ability,
                });
            }
        }
    }
    Ok(calls)
}

#[cfg(test)]
mod tests {
    use nw_messages::abilities::{ABILITY_KEYS, MappedSlot, MappedTable};
    use nw_messages::{FullList, ListChange, ReplicatedList};

    use super::*;

    const VERSION: u64 = 1;
    const SWORD: u32 = 11;
    const HAMMER: u32 = 22;
    const SLASH: u32 = 101;
    const SLASH_UPGRADE: u32 = 102;
    const SMASH: u32 = 201;
    const WRECK: u32 = 202;
    const OUR_ENTITY: u64 = 0x0123_4567_89ab_cdef;

    fn entry(pool: u32, point: u32, level: u16) -> PointEntry {
        PointEntry { pool, point, level }
    }

    fn table(table: u32, abilities: &[u32]) -> MappedTable {
        MappedTable {
            table,
            slots: abilities
                .iter()
                .zip(ABILITY_KEYS)
                .map(|(ability, key)| MappedSlot {
                    ability: *ability,
                    key,
                })
                .collect(),
        }
    }

    fn side(entries: &[PointEntry], tables: Vec<MappedTable>) -> TreeState {
        let mut tree = TreeState::default();
        tree.add_points(&ProgressionPointState {
            point_entries: Some(ReplicatedList::Full(FullList {
                version: Some(VERSION),
                elements: entries.to_vec(),
            })),
            ..ProgressionPointState::default()
        });
        tree.add_abilities(&AbilityState {
            persistent: Some(PersistentAbilities {
                tables,
                pool_versions: Vec::new(),
            }),
        });
        tree
    }

    #[test]
    fn a_missing_pick_is_assigned_and_applied_then_its_key_is_mapped() {
        let retail = side(
            &[entry(HAMMER, SMASH, 1), entry(HAMMER, WRECK, 1)],
            vec![table(SWORD, &[NO_ABILITY]), table(HAMMER, &[SMASH, WRECK])],
        );
        let picks_missing = side(
            &[entry(HAMMER, SMASH, 1)],
            vec![table(SWORD, &[NO_ABILITY]), table(HAMMER, &[SMASH])],
        );
        assert_eq!(
            tree_calls(&retail, &picks_missing),
            Ok(vec![
                TreeCall::Assign {
                    pool: HAMMER,
                    point: WRECK,
                    points: 1
                },
                TreeCall::Apply,
            ])
        );
        let keys_missing = side(
            &[entry(HAMMER, SMASH, 1), entry(HAMMER, WRECK, 1)],
            vec![table(SWORD, &[NO_ABILITY]), table(HAMMER, &[SMASH])],
        );
        assert_eq!(
            tree_calls(&retail, &keys_missing),
            Ok(vec![TreeCall::Map {
                table: 1,
                slot: 1,
                ability: WRECK
            }])
        );
        assert_eq!(tree_calls(&retail, &retail), Ok(Vec::new()));
    }

    #[test]
    fn a_tree_with_a_pick_retail_lacks_is_reset_alone_first() {
        let retail = side(
            &[entry(SWORD, SLASH, 1)],
            vec![table(SWORD, &[SLASH]), table(HAMMER, &[NO_ABILITY])],
        );
        let ours = side(
            &[
                entry(SWORD, SLASH, 1),
                entry(SWORD, SLASH_UPGRADE, 1),
                entry(HAMMER, SMASH, 0),
            ],
            vec![table(SWORD, &[SLASH]), table(HAMMER, &[NO_ABILITY])],
        );
        assert_eq!(
            tree_calls(&retail, &ours),
            Ok(vec![TreeCall::Respec { table: 0 }])
        );
    }

    #[test]
    fn a_start_with_no_whole_trees_sends_nothing() {
        let mut retail = TreeState::default();
        retail.add_points(&ProgressionPointState {
            point_entries: Some(ReplicatedList::Changes(vec![ListChange {
                index: 3,
                version: VERSION,
                value: entry(HAMMER, WRECK, 1),
            }])),
            ..ProgressionPointState::default()
        });
        let ours = side(&[], vec![table(HAMMER, &[NO_ABILITY])]);
        assert_eq!(tree_calls(&retail, &ours), Err(TreeGap::RetailUnknown));
        assert!(retail.cannot().is_some());
    }

    #[test]
    fn the_changes_of_a_late_ledger_go_on_top_of_the_login_list() {
        let login = side(
            &[entry(HAMMER, SMASH, 1), entry(SWORD, SLASH, 1)],
            vec![table(SWORD, &[SLASH]), table(HAMMER, &[SMASH])],
        );
        let mut late = TreeState::default();
        late.add_points(&ProgressionPointState {
            point_entries: Some(ReplicatedList::Changes(vec![ListChange {
                index: 2,
                version: VERSION,
                value: entry(HAMMER, WRECK, 1),
            }])),
            ..ProgressionPointState::default()
        });
        late.fill_from(&login);
        let levels = late.weapon_levels(&[SWORD, HAMMER]);
        assert_eq!(
            levels.keys().copied().collect::<Vec<_>>(),
            [SLASH, SMASH, WRECK]
        );
        assert!(late.cannot().is_some_and(|line| line.contains("Inferred")));
    }

    #[test]
    fn each_call_goes_to_its_component_of_our_entity() {
        let header = |message: PointsClientMsg| match message {
            PointsClientMsg::AssignPoolPoints { header, .. }
            | PointsClientMsg::ApplyAbilityPoints { header }
            | PointsClientMsg::ChangeMappedAbility { header, .. }
            | PointsClientMsg::MasteryTreeRespec { header, .. } => header,
            other => panic!("not a tree call: {other:?}"),
        };
        let assign = header(
            TreeCall::Assign {
                pool: HAMMER,
                point: WRECK,
                points: 1,
            }
            .message(OUR_ENTITY),
        );
        assert_eq!(
            assign.target,
            (OUR_ENTITY ^ GAME_EVENTS_CHILD).wrapping_add(PROGRESSION_POINT_TARGET)
        );
        for call in [
            TreeCall::Apply,
            TreeCall::Respec { table: 0 },
            TreeCall::Map {
                table: 0,
                slot: 0,
                ability: WRECK,
            },
        ] {
            let header = header(call.message(OUR_ENTITY));
            assert_eq!(header.entity, OUR_ENTITY);
            assert_eq!(
                header.target,
                (OUR_ENTITY ^ STATS_CHILD).wrapping_add(ABILITY_TARGET)
            );
        }
    }
}

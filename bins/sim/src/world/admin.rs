// SPDX-License-Identifier: AGPL-3.0-or-later
//! GM commands that the admin tool sends to this sim (admin studio spec sections 8.1, 8.2).
//! `Kick` needs the server loop (it saves and closes the connection): see
//! [`SimWorld::connection_of`].

use crate::mob_ai::SpawnAi;
use std::sync::Arc;

use crate::mobs::ring;
use bevy_ecs::component::Component;
use nw_bus::{AdminAction, AdminCommand, AdminReply, ConnectionRef, ITEM_INDEX_PREFIX, Point};
use nw_content::starter::KitItem;
use nw_formats::objectstream::lowercase_crc32;
use nw_world::records::VitalsSpawn;

use super::attack::Vitals;
use super::gear::{ANY_BAG_SLOT, EquipRefusal, Gear, ItemReason, unix_ns};
use super::{Placement, Player, QuestRefusal, SimWorld};

/// How far above a GM teleport's asked point a floor may be and still be the one it lands on
/// (our choice: a point from the data sits at most a few tenths of a metre off its floor, and
/// no floor is stacked within 1 m above another).
const TELEPORT_FLOOR_ABOVE_M: f32 = 1.0;
/// How far under a GM teleport's asked point a floor may be and still be the one it lands on
/// at once (our choice: the lift a game master gives a point from the data; a floor farther
/// down is a drop). A body dropped from above its floor comes down only with its player's next
/// inputs, and a client sends them all the time. Live 2026-11-25 19:43Z: a bot that stood
/// still after its teleport hung 1.1 m over the vault floor of `1624_0303_accursedalchemy`,
/// above the 1 m high quest volume `TriggerVol_16_SearchVault`, and the step never ended.
const TELEPORT_FLOOR_BELOW_M: f32 = 2.0;

/// The answer for an instance exit of a player on an open world sim.
pub const NOT_IN_INSTANCE: &str = "the player is not in an instance";
/// The answer for an instance exit of a player whose way back is unknown (no stay record).
pub const NO_WAY_BACK: &str = "the player has no place to go back to";

/// The answer for a player whose character has no bag (no starter kit row for it).
pub const NO_BAG: &str = "the player has no bag (its character has no starter kit)";

/// A player that takes no damage (GM god mode).
#[derive(Component, Debug, Clone, Copy)]
pub(super) struct GodMode;

impl SimWorld {
    /// Carries out `command` at `now_ms`. A target this sim does not own gives
    /// [`AdminReply::NotMine`]. The kicks are the server's and the maintenance is the
    /// director's: here they are refused.
    pub fn admin(&mut self, command: &AdminCommand, now_ms: u64) -> AdminReply {
        self.admin_action(&command.action, now_ms)
    }

    /// Carries out `action` at `now_ms`, as [`SimWorld::admin`].
    pub(super) fn admin_action(&mut self, action: &AdminAction, now_ms: u64) -> AdminReply {
        match action {
            AdminAction::TeleportPlayer { entity, to } => {
                self.teleport_player(*entity, *to, now_ms)
            }
            AdminAction::Heal { entity } => self.admin_heal(*entity),
            AdminAction::Kill { entity } => self.kill_player(*entity, now_ms),
            AdminAction::ExitInstance { entity } => self.admin_exit_instance(*entity),
            AdminAction::GodMode { entity, on } => self.god_mode(*entity, *on),
            AdminAction::GiveItem {
                entity,
                item,
                quantity,
            } => self.give_item(*entity, item, *quantity),
            AdminAction::TakeItem { entity, item } => self.admin_take_item(*entity, item),
            AdminAction::GearUp { entity } => self.gear_up(*entity),
            AdminAction::WearItem {
                entity,
                item,
                slot,
                gear_score,
            } => self.wear_item(*entity, item, *slot, *gear_score),
            AdminAction::TakeOff { entity, slot } => self.take_off(*entity, *slot),
            AdminAction::StartQuest { entity, objective } => {
                match self.start_quest(*entity, objective, now_ms) {
                    Ok(()) => AdminReply::Done,
                    Err(QuestRefusal::NoPlayer) => AdminReply::NotMine,
                    Err(refusal) => AdminReply::Failed {
                        reason: refusal.to_string(),
                    },
                }
            }
            AdminAction::ResetQuest { entity, objective } => {
                match self.reset_quest(*entity, objective) {
                    Ok(()) => AdminReply::Done,
                    Err(QuestRefusal::NoPlayer) => AdminReply::NotMine,
                    Err(refusal) => AdminReply::Failed {
                        reason: refusal.to_string(),
                    },
                }
            }
            AdminAction::SpawnMobs {
                vitals,
                level,
                at,
                count,
            } => self.spawn_gm_mobs(vitals, *level, *at, *count),
            AdminAction::DespawnMobs { entities } => self.despawn_gm_mobs(entities),
            AdminAction::StartEvent { event, at } => match self.start_event(event, *at, now_ms) {
                Ok(()) => AdminReply::Done,
                Err(reason) => AdminReply::Failed { reason },
            },
            AdminAction::StopEvent { event } => {
                if self.stop_event(event) {
                    AdminReply::Done
                } else {
                    AdminReply::NotMine
                }
            }
            AdminAction::ListEvents => AdminReply::Events {
                running: self.running_events(),
            },
            AdminAction::GiveExperience { entity, amount } => {
                self.give_experience(*entity, *amount)
            }
            AdminAction::SetLevel { entity, level } => self.set_level(*entity, *level),
            AdminAction::GiveMasteryExperience {
                entity,
                mastery,
                amount,
            } => self.give_mastery_experience(*entity, mastery, *amount),
            AdminAction::SetMasteryRank {
                entity,
                mastery,
                rank,
            } => self.set_mastery_rank(*entity, mastery.as_deref(), *rank),
            AdminAction::SetCoins { entity, coins } => self.set_coins(*entity, *coins),
            AdminAction::SetAzoth { entity, azoth } => self.set_azoth(*entity, *azoth),
            AdminAction::GiveMarks { entity, amount } => self.give_marks(*entity, *amount),
            AdminAction::WarnCharacter { character, text } => self.warn_character(*character, text),
            AdminAction::SetHolds { account, holds } => self.set_holds(*account, *holds),
            AdminAction::TakeGoods {
                character,
                coins,
                items,
            } => self.take_goods(*character, *coins, items),
            AdminAction::Kick { .. } | AdminAction::KickAccount { .. } => AdminReply::Failed {
                reason: "a kick is the server loop's".to_owned(),
            },
            AdminAction::StartMaintenance { .. } | AdminAction::CancelMaintenance => {
                AdminReply::Failed {
                    reason: "a maintenance is the director's".to_owned(),
                }
            }
        }
    }

    /// The entity numbers of the players of account `account` on this sim.
    pub fn numbers_of_account(&mut self, account: uuid::Uuid) -> Vec<u64> {
        self.world
            .query::<&Player>()
            .iter(&self.world)
            .filter(|player| player.account == account)
            .map(|player| player.number)
            .collect()
    }

    /// The entity number and the character of every player on this sim.
    pub fn numbers_and_characters(&mut self) -> Vec<(u64, uuid::Uuid)> {
        self.world
            .query::<&Player>()
            .iter(&self.world)
            .map(|player| (player.number, player.character))
            .collect()
    }

    /// The entity number of the player of character `character`, when it is here.
    pub fn number_of_character(&mut self, character: uuid::Uuid) -> Option<u64> {
        self.world
            .query::<&Player>()
            .iter(&self.world)
            .find(|player| player.character == character)
            .map(|player| player.number)
    }

    /// The connection of the player with entity number `entity`, when it is here.
    pub fn connection_of(&mut self, entity: u64) -> Option<ConnectionRef> {
        let target = self.player_by_number(entity)?;
        self.world
            .get::<Player>(target)
            .map(|player| player.connection.clone())
    }

    /// True when the player with entity number `entity` takes no damage.
    pub(super) fn is_god(&self, entity: bevy_ecs::entity::Entity) -> bool {
        self.world.get::<GodMode>(entity).is_some()
    }

    /// Moves the player with entity number `entity` to `to`. The next own state of the player
    /// carries the teleport to its client.
    pub(super) fn teleport_player(&mut self, entity: u64, to: Point, now_ms: u64) -> AdminReply {
        let bounds = self.settings.bounds;
        let inside = (bounds.min_x..=bounds.max_x).contains(&to.x)
            && (bounds.min_y..=bounds.max_y).contains(&to.y)
            && to.z.is_finite();
        if !inside {
            return AdminReply::Failed {
                reason: format!("({}, {}) is off the level", to.x, to.y),
            };
        }
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let drop_start = nw_sim_core::Position {
            x: to.x,
            y: to.y,
            z: self.teleport_drop_start(to),
        };
        // The body lands on the nearest dry floor with room for it; a place with none in
        // reach keeps the drop.
        let position =
            nw_sim_core::landing_place(&*self.ground, drop_start, self.settings.ocean_level_m)
                .unwrap_or(drop_start);
        self.place_player(target, position, None, Placement::Drop, now_ms);
        AdminReply::Done
    }

    /// The height a GM teleport to `to` drops from: the floor at most
    /// [`TELEPORT_FLOOR_ABOVE_M`] above the asked point when one is there, else the floor at
    /// most [`TELEPORT_FLOOR_BELOW_M`] under it, else, when the asked point is under the
    /// terrain, the place an arriving player stands there (`onto_ground`: the floor from the
    /// terrain, or the swim height), else the asked height. A point taken from the data can sit
    /// just under its floor (live 2026-11-23: Horus's spawn point in
    /// `nw_dungeon_brimstonesands_00` is 0.3 m under the arena floor), and a drop from there fell
    /// through to the floor 61 m below. A landmark point can sit deep under the terrain (live
    /// 2026-12-08: the Prydwen settlement landmark of the admin place list is at z 104.16, the
    /// terrain there at 111.41): its client stood under the map, and each refused move put it
    /// back there.
    fn teleport_drop_start(&self, to: Point) -> f32 {
        self.ground
            .floor_at(to.x, to.y, to.z + TELEPORT_FLOOR_ABOVE_M)
            .filter(|floor| *floor > to.z && *floor <= to.z + TELEPORT_FLOOR_ABOVE_M)
            .or_else(|| {
                self.ground
                    .floor_at(to.x, to.y, to.z)
                    .filter(|floor| *floor <= to.z && to.z - *floor <= TELEPORT_FLOOR_BELOW_M)
            })
            .or_else(|| {
                let asked = nw_sim_core::Position::from(to);
                self.ground
                    .height_at(to.x, to.y)
                    .filter(|terrain| *terrain > to.z)
                    .map(|_| {
                        self.settings
                            .limits
                            .onto_ground(&*self.ground, asked, self.settings.ocean_level_m)
                            .z
                    })
            })
            .unwrap_or(to.z)
    }

    /// Changes the vitals of the player `entity`; the next own state sends the health.
    fn with_vitals(&mut self, entity: u64, change: impl FnOnce(&mut Vitals)) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        match self.world.get_mut::<Vitals>(target) {
            Some(mut vitals) => {
                change(&mut vitals);
                AdminReply::Done
            }
            None => AdminReply::Failed {
                reason: "the player has no vitals".to_owned(),
            },
        }
    }

    /// Refills the health of the player `entity`. A dead or downed player comes back as at a
    /// revive ([`Vitals::rise`]): its death's door ends (so the door's end no longer kills it) and
    /// its mobs forget it; the next own state sends its alive vitals.
    fn admin_heal(&mut self, entity: u64) -> AdminReply {
        let mut fallen = false;
        let reply = self.with_vitals(entity, |vitals| {
            fallen = vitals.fallen();
            vitals.health.refill();
            vitals.rise();
        });
        if fallen {
            self.mobs.forget(entity);
        }
        reply
    }

    /// Sends the player back from this instance sim to where it entered from
    /// ([`SimWorld::exit_instance`]); done also when its way out has already started.
    fn admin_exit_instance(&mut self, entity: u64) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        if !self.instance_sim {
            return AdminReply::Failed {
                reason: NOT_IN_INSTANCE.to_owned(),
            };
        }
        self.exit_instance(target);
        if self
            .world
            .get::<Player>(target)
            .is_some_and(|player| player.arena.moving_on())
        {
            AdminReply::Done
        } else {
            AdminReply::Failed {
                reason: NO_WAY_BACK.to_owned(),
            }
        }
    }

    /// Takes all of the player's health as a hit of itself, so its client sees the death. A kill
    /// is the GM's will over god mode: it ends god mode (the log line says so), which stays off.
    fn kill_player(&mut self, entity: u64, now_ms: u64) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let Some(health) = self
            .world
            .get::<Vitals>(target)
            .map(|vitals| vitals.health.current())
        else {
            return AdminReply::Failed {
                reason: "the player has no vitals".to_owned(),
            };
        };
        if self.is_god(target) {
            self.world.entity_mut(target).remove::<GodMode>();
            tracing::info!(player = entity, "GM kill: god mode is off");
        }
        match self.apply_hit(entity, entity, health, 0, now_ms) {
            Some(_) => AdminReply::Done,
            None => AdminReply::Failed {
                reason: "the player is dead or moving between sims".to_owned(),
            },
        }
    }

    fn god_mode(&mut self, entity: u64, on: bool) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let mut player = self.world.entity_mut(target);
        if on {
            player.insert(GodMode);
        } else {
            player.remove::<GodMode>();
        }
        AdminReply::Done
    }

    fn give_item(&mut self, entity: u64, item_id: &str, quantity: u32) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let has_bag = self
            .world
            .get::<Player>(target)
            .is_some_and(|player| player.gear.is_some());
        if !has_bag {
            return AdminReply::Failed {
                reason: NO_BAG.to_owned(),
            };
        }
        let Some(item) = self.content.kits.item(item_id).cloned() else {
            return AdminReply::Failed {
                reason: format!("no item {item_id}"),
            };
        };
        let given = self
            .world
            .get_mut::<Player>(target)
            .is_some_and(|mut player| {
                player
                    .gear
                    .as_mut()
                    .is_some_and(|gear| gear.add(&item, quantity, ItemReason::GmGive))
            });
        if given {
            AdminReply::Done
        } else {
            AdminReply::Failed {
                reason: "the bag is full".to_owned(),
            }
        }
    }

    /// Wears the bag's gear in its empty worn slots ([`super::gear::Gear::wear_bag_gear`]: a new
    /// character's class head and weapons), then the best item of each worn item's kind at its
    /// highest gear score ([`nw_content::item_rolls::ItemRolls::best_of_kind`]): a test bot at
    /// the top of the game, so its gear never limits a kill. Of a kind that has a weapon with a
    /// light attack, only such a weapon goes; a kind with none (tools, shields) takes its best
    /// item. So a character that wears a weapon with no attack gets one that attacks.
    ///
    /// Bug, game VM 2026-11-28: a destroyer got `2hGreatAxeT5Damned` and
    /// `2hGreatHammerT5Damned`, the highest gear scores of the great axe and war hammer kinds.
    /// Both are mob weapons with the stance `2H_Melee,Axe,Tool`, which has no attack: the
    /// character landed no hit.
    fn gear_up(&mut self, entity: u64) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let content = Arc::clone(&self.content);
        let data = Arc::clone(&self.combat.data);
        let attacks = |item_id: &str| {
            data.weapon_of_item(item_id)
                .and_then(|weapon| data.stance(weapon.stance))
                .is_some_and(|stance| {
                    stance
                        .attack(nw_content::player_attacks::AttackKind::Light)
                        .is_some()
                })
        };
        let Some(mut player) = self.world.get_mut::<Player>(target) else {
            return AdminReply::NotMine;
        };
        let Some(gear) = player.gear.as_mut() else {
            return AdminReply::Failed {
                reason: NO_BAG.to_owned(),
            };
        };
        gear.wear_bag_gear(
            |item_id| content.is_item_disabled(item_id),
            |item_id| {
                content
                    .item_rolls
                    .item(item_id)
                    .map(|row| row.classes.clone())
                    .unwrap_or_default()
            },
        );
        for (slot_id, worn) in gear.worn_items() {
            let rolls = &content.item_rolls;
            let Some(best) = rolls
                .best_of_kind(&worn, |row| attacks(&row.item_id))
                .or_else(|| rolls.best_of_kind(&worn, |_| true))
                .filter(|best| !best.item_id.eq_ignore_ascii_case(&worn))
            else {
                continue;
            };
            let Some(mut item) = content.kits.item(&best.item_id).cloned() else {
                continue;
            };
            item.gear_score = content.item_rolls.clamp_gear_score(&best.item_id, u32::MAX);
            if let Err(refusal) = gear.wear_new(&item, slot_id) {
                return AdminReply::Failed {
                    reason: format!("{} not worn: {refusal:?}", best.item_id),
                };
            }
        }
        AdminReply::Done
    }

    /// The kit item that a GM line names: by its item id, or by its client item index after
    /// [`ITEM_INDEX_PREFIX`] (`#1234`).
    fn named_item(&self, item: &str) -> Option<&KitItem> {
        match item.strip_prefix(ITEM_INDEX_PREFIX) {
            Some(index) => index
                .parse()
                .ok()
                .and_then(|index| self.content.kits.item_at(index)),
            None => self.content.kits.item(item),
        }
    }

    fn wear_item(&mut self, entity: u64, item: &str, slot_id: u32, gear_score: u32) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let content = Arc::clone(&self.content);
        let Some(mut worn) = self.named_item(item).cloned() else {
            return AdminReply::Failed {
                reason: format!("no item {item}"),
            };
        };
        worn.gear_score = content
            .item_rolls
            .clamp_gear_score(&worn.item_id, gear_score);
        let Some(mut player) = self.world.get_mut::<Player>(target) else {
            return AdminReply::NotMine;
        };
        let Some(gear) = player.gear.as_mut() else {
            return AdminReply::Failed {
                reason: NO_BAG.to_owned(),
            };
        };
        match gear.wear_new(&worn, slot_id) {
            Ok(()) => AdminReply::Done,
            Err(refusal) => AdminReply::Failed {
                reason: format!("{} not worn in slot {slot_id}: {refusal:?}", worn.item_id),
            },
        }
    }

    fn take_off(&mut self, entity: u64, slot_id: u32) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let Some(mut player) = self.world.get_mut::<Player>(target) else {
            return AdminReply::NotMine;
        };
        let Some(gear) = player.gear.as_mut() else {
            return AdminReply::Failed {
                reason: NO_BAG.to_owned(),
            };
        };
        match gear.unequip(slot_id, ANY_BAG_SLOT) {
            Ok(_) | Err(EquipRefusal::NotWorn) => AdminReply::Done,
            Err(refusal) => AdminReply::Failed {
                reason: format!("slot {slot_id} not taken off: {refusal:?}"),
            },
        }
    }

    /// `!take <item id>` removes every stack of the item, worn or in the bag. `!take #<item index>`
    /// removes only the first bag stack of the item: a worn one and the other stacks stay.
    fn admin_take_item(&mut self, entity: u64, item_id: &str) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let time_ns = unix_ns(self.server_ms);
        let one_bag_stack = item_id.starts_with(ITEM_INDEX_PREFIX);
        let named = if one_bag_stack {
            self.named_item(item_id).map(|item| item.item_id.clone())
        } else {
            Some(item_id.to_owned())
        };
        let Some(named) = named else {
            return AdminReply::Failed {
                reason: format!("no item {item_id}"),
            };
        };
        let taken = self
            .world
            .get_mut::<Player>(target)
            .is_some_and(|mut player| {
                player.gear.as_mut().is_some_and(|gear| {
                    if one_bag_stack {
                        take_first_bag_stack(gear, &named)
                    } else {
                        gear.remove(&named, time_ns, ItemReason::GmGive)
                    }
                })
            });
        if taken {
            AdminReply::Done
        } else {
            AdminReply::Failed {
                reason: format!("the player has no {item_id}"),
            }
        }
    }

    /// Spawns `count` GM mobs of `vitals` on a ring around `at`. The admin sends this to the
    /// sim that owns the cell of `at`.
    fn spawn_gm_mobs(&mut self, vitals: &str, level: u32, at: Point, count: u32) -> AdminReply {
        match self.spawn_gm(vitals, level, at, count, None) {
            Ok(entities) => AdminReply::Spawned { entities },
            Err(reason) => AdminReply::Failed { reason },
        }
    }

    /// Spawns `count` GM mobs of `vitals` at `level` on a ring around `at` (GM commands, scripts
    /// and events), with the design overrides `ai`; their entity numbers, or why none spawned. The level must have a row of the
    /// mob level table (`VitalsLevelData`); the count is 1 to `[admin] max_gm_spawn`.
    pub(super) fn spawn_gm(
        &mut self,
        vitals: &str,
        level: u32,
        at: Point,
        count: u32,
        ai: Option<&SpawnAi>,
    ) -> Result<Vec<u64>, String> {
        self.spawn_gm_of_category(vitals, None, level, at, count, ai)
    }

    /// [`Self::spawn_gm`] with the vitals category `category` of the mob's spawner slice
    /// (`m_vitalsCategoryTableRowId`), which a kill task counts as the mob's spawn category:
    /// the C10A_Q3 tyrant slice `worldevent_ai_10a_q3_spectraltyrant` spawns vitals row
    /// `CK_Spectral_Lost_Fire` of category `CK_Spectral_Lost_Fire_Q3_WaveEvent`, the enemy of
    /// the task `C10A_Q3_KillTyrant`.
    pub(super) fn spawn_gm_of_category(
        &mut self,
        vitals: &str,
        category: Option<&str>,
        level: u32,
        at: Point,
        count: u32,
        ai: Option<&SpawnAi>,
    ) -> Result<Vec<u64>, String> {
        if self.combat.data.level(level).is_none() {
            let levels = self.combat.data.levels().map(|(level, _)| level);
            let (lowest, highest) = levels.fold((u32::MAX, 0), |(low, high), level| {
                (low.min(level), high.max(level))
            });
            return Err(format!(
                "level {level} has no row in the mob level data (levels {lowest} to {highest})"
            ));
        }
        let max_count = self.settings.max_gm_spawn;
        if count == 0 || count > max_count {
            return Err(format!("count {count} is not 1 to {max_count}"));
        }
        let mut entities = Vec::new();
        for (x, y) in ring(at.x, at.y, count) {
            let spawn = VitalsSpawn {
                vitals_id: lowercase_crc32(vitals),
                category_id: category.map_or(VitalsSpawn::default().category_id, lowercase_crc32),
                level,
                position: [x, y, at.z],
                ..VitalsSpawn::default()
            };
            match self.mobs.spawn_gm(spawn, ai.cloned(), None) {
                Some(entity) => entities.push(entity),
                None => {
                    self.remove_gm(&entities);
                    return Err(format!("no mob type {vitals} at level {level}"));
                }
            }
        }
        Ok(entities)
    }

    /// Removes the GM mobs `entities`; how many were here.
    pub(super) fn remove_gm(&mut self, entities: &[u64]) -> usize {
        entities
            .iter()
            .filter(|entity| self.mobs.remove_gm(**entity))
            .count()
    }

    fn despawn_gm_mobs(&mut self, entities: &[u64]) -> AdminReply {
        let targets = if entities.is_empty() {
            self.mobs.gm_mobs()
        } else {
            entities.to_vec()
        };
        let removed: Vec<u64> = targets
            .into_iter()
            .filter(|entity| self.mobs.remove_gm(*entity))
            .collect();
        if removed.is_empty() && !entities.is_empty() {
            AdminReply::NotMine
        } else {
            AdminReply::Done
        }
    }
}

/// Takes the whole first bag stack of `item_id`; whether the bag held one.
fn take_first_bag_stack(gear: &mut Gear, item_id: &str) -> bool {
    let Some(bag_slot) = gear.bag_slot_of(item_id) else {
        return false;
    };
    let quantity = gear
        .bag_item(bag_slot)
        .map_or(0, |(_, stack)| stack.quantity);
    gear.take_from_slot(bag_slot, quantity, ItemReason::GmGive)
}

#[cfg(test)]
mod tests {
    use nw_bus::{AdminAction, AdminCommand, AdminReply, Point};
    use uuid::Uuid;

    use super::*;
    use crate::combat::test_support::{TEST_LEVEL, TEST_MOB};
    use crate::world::tests::{NOW, SERVER_TIME, admit_at, world_with_spawns};

    const PLAYER: u64 = 41;
    const TARGET: Point = Point {
        x: 500.0,
        y: 600.0,
        z: 30.0,
    };

    fn command(action: AdminAction) -> AdminCommand {
        AdminCommand {
            request: Uuid::from_u128(1),
            actor: None,
            action,
        }
    }

    fn teleport(entity: u64, to: Point) -> AdminCommand {
        command(AdminAction::TeleportPlayer { entity, to })
    }

    fn admitted() -> SimWorld {
        let mut world = world_with_spawns(Vec::new());
        world
            .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
            .expect("admit");
        world
    }

    fn health(world: &mut SimWorld) -> u32 {
        let target = world.player_by_number(PLAYER).expect("player");
        world
            .world
            .get::<Vitals>(target)
            .expect("vitals")
            .health
            .current()
    }

    /// An instance exit is refused on an open world sim and for a player not here.
    #[test]
    fn an_instance_exit_on_the_open_world_is_refused() {
        let mut world = admitted();
        let exit = |entity| command(AdminAction::ExitInstance { entity });
        assert_eq!(
            world.admin(&exit(PLAYER), NOW),
            AdminReply::Failed {
                reason: NOT_IN_INSTANCE.to_owned()
            }
        );
        assert_eq!(world.admin(&exit(PLAYER + 1), NOW), AdminReply::NotMine);
    }

    #[test]
    fn a_teleport_moves_the_player() {
        let mut world = admitted();
        assert_eq!(
            world.admin(&teleport(PLAYER, TARGET), NOW),
            AdminReply::Done
        );
        let (players, _, _) = world.snapshot();
        let player = players
            .iter()
            .find(|player| player.entity == PLAYER)
            .expect("player");
        assert_eq!(
            (player.x, player.y, player.z),
            (TARGET.x, TARGET.y, TARGET.z)
        );
    }

    /// A floor 0.3 m above the asked point and another 61 m below it (live 2026-11-23,
    /// `nw_dungeon_brimstonesands_00`): the teleport lands on the near floor above.
    #[test]
    fn a_teleport_just_under_a_floor_lands_on_that_floor() {
        const NEAR_FLOOR_ABOVE_M: f32 = 0.3;
        const FAR_FLOOR_BELOW_M: f32 = 61.0;
        struct TwoFloors;
        impl nw_sim_core::Ground for TwoFloors {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(TARGET.z - FAR_FLOOR_BELOW_M)
            }
            fn floor_at(&self, _: f32, _: f32, z: f32) -> Option<f32> {
                let near = TARGET.z + NEAR_FLOOR_ABOVE_M;
                Some(if z >= near {
                    near
                } else {
                    TARGET.z - FAR_FLOOR_BELOW_M
                })
            }
        }
        let mut world = admitted();
        world.ground = std::sync::Arc::new(TwoFloors);
        assert_eq!(
            world.admin(&teleport(PLAYER, TARGET), NOW),
            AdminReply::Done
        );
        let (players, _, _) = world.snapshot();
        let player = players
            .iter()
            .find(|player| player.entity == PLAYER)
            .expect("player");
        assert_eq!(player.z, TARGET.z + NEAR_FLOOR_ABOVE_M);
    }

    /// `TriggerVol_16_SearchVault` (floor at z 210.2, the teleport asks for 211.3): a floor a
    /// little under the asked point is where the teleport lands; a floor far down is a drop.
    #[test]
    fn a_teleport_just_over_a_floor_lands_on_that_floor() {
        struct FloorUnder(f32);
        impl nw_sim_core::Ground for FloorUnder {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(TARGET.z - self.0)
            }
            fn floor_at(&self, _: f32, _: f32, _: f32) -> Option<f32> {
                Some(TARGET.z - self.0)
            }
        }
        const NEAR_M: f32 = 1.1;
        const FAR_M: f32 = 17.0;
        for (under_m, lands_m) in [(NEAR_M, NEAR_M), (FAR_M, 0.0)] {
            let mut world = admitted();
            world.ground = std::sync::Arc::new(FloorUnder(under_m));
            assert_eq!(
                world.admin(&teleport(PLAYER, TARGET), NOW),
                AdminReply::Done
            );
            let (players, _, _) = world.snapshot();
            let player = players
                .iter()
                .find(|player| player.entity == PLAYER)
                .expect("player");
            assert_eq!(player.z, TARGET.z - lands_m);
        }
    }

    /// A point over the sea with a shore 5 m east (live 2026-12-12, the admin place of Moonbay
    /// Hamlet: the body fell 25 m into the sea): the teleport lands on the nearest dry floor.
    #[test]
    fn a_teleport_over_the_sea_lands_on_the_nearest_shore() {
        const SHORE_EAST_M: f32 = 5.0;
        const SHORE_M: f32 = 25.0;
        const SEA_BED_M: f32 = 10.0;
        struct Shore;
        impl nw_sim_core::Ground for Shore {
            fn height_at(&self, x: f32, _: f32) -> Option<f32> {
                Some(if x >= TARGET.x + SHORE_EAST_M {
                    SHORE_M
                } else {
                    SEA_BED_M
                })
            }
        }
        let mut world = admitted();
        world.ground = std::sync::Arc::new(Shore);
        assert_eq!(
            world.admin(&teleport(PLAYER, TARGET), NOW),
            AdminReply::Done
        );
        let (players, _, _) = world.snapshot();
        let player = players
            .iter()
            .find(|player| player.entity == PLAYER)
            .expect("player");
        assert!(player.x >= TARGET.x + SHORE_EAST_M, "{}", player.x);
        assert_eq!(player.z, SHORE_M);
    }

    /// The z of player [`PLAYER`] in `world`'s snapshot.
    fn player_z(world: &mut SimWorld) -> f32 {
        let (players, _, _) = world.snapshot();
        players
            .iter()
            .find(|player| player.entity == PLAYER)
            .expect("player")
            .z
    }

    /// A point 7 m under the terrain with a structure floor 70 m under it (live 2026-12-08, the
    /// Prydwen landmark): the teleport lands on the terrain, not under it.
    #[test]
    fn a_teleport_under_the_terrain_lands_on_the_terrain() {
        const TERRAIN_ABOVE_M: f32 = 7.25;
        const FAR_FLOOR_BELOW_M: f32 = 70.0;
        struct TerrainOver;
        impl nw_sim_core::Ground for TerrainOver {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(TARGET.z + TERRAIN_ABOVE_M)
            }
            fn floor_at(&self, _: f32, _: f32, z: f32) -> Option<f32> {
                let terrain = TARGET.z + TERRAIN_ABOVE_M;
                Some(if z >= terrain {
                    terrain
                } else {
                    TARGET.z - FAR_FLOOR_BELOW_M
                })
            }
        }
        let mut world = admitted();
        world.ground = std::sync::Arc::new(TerrainOver);
        assert_eq!(
            world.admin(&teleport(PLAYER, TARGET), NOW),
            AdminReply::Done
        );
        assert_eq!(player_z(&mut world), TARGET.z + TERRAIN_ABOVE_M);
    }

    /// Live 2026-12-08: the admin place list's Prydwen (its settlement landmark) on the real
    /// open world. The teleport lands on the terrain there, as the floor of the player ground
    /// gives it from above.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_teleport_to_the_prydwen_landmark_lands_on_its_terrain() {
        use nw_sim_core::Ground;
        const PRYDWEN_LANDMARK: Point = Point {
            x: 7_348.941,
            y: 3_740.322_8,
            z: 104.163_35,
        };
        /// Over every floor at the landmark (the terrain there is 111.41 m).
        const HIGH_ABOVE_Z: f32 = 200.0;
        let (ground, _) = nw_sim_core::test_support::installed_player_ground(
            nw_world::dungeon_scripts::OPEN_WORLD_LEVEL,
        );
        let floor = ground
            .floor_at(PRYDWEN_LANDMARK.x, PRYDWEN_LANDMARK.y, HIGH_ABOVE_Z)
            .expect("a floor");
        assert!(floor > PRYDWEN_LANDMARK.z, "the landmark is under {floor}");
        let mut world = admitted();
        world.ground = std::sync::Arc::new(ground);
        assert_eq!(
            world.admin(&teleport(PLAYER, PRYDWEN_LANDMARK), NOW),
            AdminReply::Done
        );
        assert_eq!(player_z(&mut world), floor);
    }

    #[test]
    fn an_unknown_player_is_not_mine() {
        let mut world = world_with_spawns(Vec::new());
        assert_eq!(
            world.admin(&teleport(PLAYER, TARGET), NOW),
            AdminReply::NotMine
        );
        assert_eq!(
            world.admin(&command(AdminAction::Heal { entity: PLAYER }), NOW),
            AdminReply::NotMine
        );
    }

    #[test]
    fn a_target_off_the_level_fails() {
        let mut world = admitted();
        let off = Point { x: -10.0, ..TARGET };
        assert!(matches!(
            world.admin(&teleport(PLAYER, off), NOW),
            AdminReply::Failed { .. }
        ));
    }

    #[test]
    fn kill_then_heal_brings_the_player_back() {
        let mut world = admitted();
        let full = health(&mut world);
        assert!(full > 0);
        assert_eq!(
            world.admin(&command(AdminAction::Kill { entity: PLAYER }), NOW),
            AdminReply::Done
        );
        assert_eq!(health(&mut world), 0);
        assert_eq!(
            world.admin(&command(AdminAction::Heal { entity: PLAYER }), NOW),
            AdminReply::Done
        );
        assert_eq!(health(&mut world), full);
    }

    /// A GM heal of a player at death's door ends the door, as a revive does: the door's end
    /// kills it no more.
    #[test]
    fn a_heal_ends_deaths_door_so_its_end_kills_no_more() {
        const DOOR_MS: u64 = 10_000;
        const DELAY_MS: u64 = 500;
        const LETHAL: u32 = 100_000;
        const OTHER: u64 = PLAYER + 1;
        let mut world = admitted();
        std::sync::Arc::make_mut(&mut world.content).deaths_door =
            nw_content::deaths_door::DeathsDoorRules::new((DOOR_MS, DELAY_MS), &[], Some(10));
        crate::world::tests::join(&mut world, OTHER, 2.0);
        world.apply_hit(PLAYER, OTHER, LETHAL, 0, NOW);
        let vitals = |world: &mut SimWorld| {
            let target = world.player_by_number(PLAYER).expect("player");
            *world.world.get::<Vitals>(target).expect("vitals")
        };
        assert!(vitals(&mut world).downed(), "at death's door");
        assert_eq!(
            world.admin(&command(AdminAction::Heal { entity: PLAYER }), NOW),
            AdminReply::Done
        );
        world.tick_deaths_door(NOW + DOOR_MS);
        let healed = vitals(&mut world);
        assert!(!healed.fallen(), "alive, the door over");
        assert_eq!(healed.health.current(), healed.health.max());
    }

    #[test]
    fn god_mode_stops_damage_until_it_is_turned_off() {
        let mut world = admitted();
        let full = health(&mut world);
        world.admin(
            &command(AdminAction::GodMode {
                entity: PLAYER,
                on: true,
            }),
            NOW,
        );
        assert_eq!(world.apply_hit(PLAYER, 1, 10, 0, NOW), None);
        assert_eq!(health(&mut world), full);
        world.admin(
            &command(AdminAction::GodMode {
                entity: PLAYER,
                on: false,
            }),
            NOW,
        );
        assert!(world.apply_hit(PLAYER, 1, 10, 0, NOW).is_some());
        assert!(health(&mut world) < full);
    }

    #[test]
    fn an_unknown_quest_fails_and_another_player_is_not_mine() {
        let mut world = admitted();
        let start = |entity| {
            command(AdminAction::StartQuest {
                entity,
                objective: "NoSuchQuest".to_owned(),
            })
        };
        assert_eq!(
            world.admin(&start(PLAYER), NOW),
            AdminReply::Failed {
                reason: QuestRefusal::NoQuest.to_string()
            }
        );
        assert_eq!(world.admin(&start(PLAYER + 1), NOW), AdminReply::NotMine);
        let reset = |entity| {
            command(AdminAction::ResetQuest {
                entity,
                objective: "NoSuchQuest".to_owned(),
            })
        };
        assert_eq!(
            world.admin(&reset(PLAYER), NOW),
            AdminReply::Failed {
                reason: QuestRefusal::NoQuest.to_string()
            }
        );
        assert_eq!(world.admin(&reset(PLAYER + 1), NOW), AdminReply::NotMine);
    }

    #[test]
    fn an_unknown_item_fails() {
        let mut world = admitted();
        assert!(matches!(
            world.admin(
                &command(AdminAction::GiveItem {
                    entity: PLAYER,
                    item: "NoSuchItem".to_owned(),
                    quantity: 1,
                }),
                NOW
            ),
            AdminReply::Failed { .. }
        ));
    }

    #[test]
    fn gear_up_wears_the_best_item_of_each_kind_at_its_top_gear_score() {
        use nw_content::item_rolls::{ItemRollRow, ItemRolls};
        use nw_content::perks::PerkTable;

        use crate::player_content::PlayerContent;
        use crate::world::gear::tests::{BACKSTORY, CHARACTER, SWORD, kits_with};

        const LONGSWORD: &str = "Infix_Enrage_1hLongsword";
        const TOP: u32 = 800;
        const KIT_SWORD_TOP: u32 = 60;
        let sword_classes = || {
            ["EquippableMainHand", "Weapon", "Melee", "Sword"]
                .map(str::to_owned)
                .to_vec()
        };
        let mut world = admitted();
        let gear_up = command(AdminAction::GearUp { entity: PLAYER });
        assert_eq!(
            world.admin(&gear_up, NOW),
            AdminReply::Failed {
                reason: NO_BAG.to_owned()
            }
        );
        let kits = kits_with(&[(LONGSWORD, "Weapon+EquippableMainHand+Sword+Melee")]);
        // The long sword is a sword of the kit sword's row: both have the sword's attacks, so
        // the top gear score of the kind wins.
        let mut source = crate::combat::test_support::test_source();
        let sword_row = source.weapons[0].0.clone();
        source.item_stats.push((LONGSWORD.to_owned(), sword_row));
        world.combat.data = Arc::new(crate::combat::test_support::with_runner_tables(
            nw_content::combat::CombatData::build(
                source,
                &nw_content::combat::CombatRows::default(),
            )
            .expect("rows")
            .with_player_attacks(crate::combat::test_support::test_player_attacks()),
        ));
        world.content = Arc::new(PlayerContent {
            kits: kits.clone(),
            item_rolls: ItemRolls::build(
                [
                    ItemRollRow {
                        item_id: SWORD.to_owned(),
                        classes: sword_classes(),
                        max_gear_score: KIT_SWORD_TOP,
                        ..ItemRollRow::default()
                    },
                    ItemRollRow {
                        item_id: LONGSWORD.to_owned(),
                        classes: sword_classes(),
                        tier: 5,
                        min_gear_score: 726,
                        max_gear_score: TOP,
                        ..ItemRollRow::default()
                    },
                ],
                PerkTable::default(),
            ),
            ..PlayerContent::default()
        });
        let entity = world.player_by_number(PLAYER).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").gear =
            Some(Gear::starter(&kits, CHARACTER, Some(BACKSTORY)).expect("kit"));
        assert_eq!(world.admin(&gear_up, NOW), AdminReply::Done);
        let player = world.world.get::<Player>(entity).expect("player");
        let gear = player.gear.as_ref().expect("gear");
        assert_eq!(gear.main_weapon(), Some((LONGSWORD, TOP)));
        assert_eq!(gear.bag_count(SWORD), 1, "the kit sword went into the bag");
        assert!(
            gear.worn_items()
                .iter()
                .any(|(_, item)| item == "MysticArchetypeChest"),
            "an item without a better one of its kind stays worn"
        );
    }

    #[test]
    fn wear_puts_a_named_item_in_its_slot_take_off_puts_it_in_the_bag_and_take_by_index_takes_one_bag_stack()
     {
        use nw_content::item_rolls::{ItemRollRow, ItemRolls};
        use nw_content::perks::PerkTable;
        use nw_messages::paperdoll::slot;

        use crate::player_content::PlayerContent;
        use crate::world::gear::tests::{BACKSTORY, CHARACTER, SWORD, kits_with};

        const LONGSWORD: &str = "Infix_Enrage_1hLongsword";
        const TOP: u32 = 800;
        const ASKED: u32 = 900;
        let mut world = admitted();
        let kits = kits_with(&[(LONGSWORD, "Weapon+EquippableMainHand+Sword+Melee")]);
        world.content = Arc::new(PlayerContent {
            kits: kits.clone(),
            item_rolls: ItemRolls::build(
                [ItemRollRow {
                    item_id: LONGSWORD.to_owned(),
                    max_gear_score: TOP,
                    ..ItemRollRow::default()
                }],
                PerkTable::default(),
            ),
            ..PlayerContent::default()
        });
        let entity = world.player_by_number(PLAYER).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").gear =
            Some(Gear::starter(&kits, CHARACTER, Some(BACKSTORY)).expect("kit"));
        let index = kits.item(LONGSWORD).expect("long sword").item_index;
        let wear = |item: String, slot: u32| {
            command(AdminAction::WearItem {
                entity: PLAYER,
                item,
                slot,
                gear_score: ASKED,
            })
        };
        assert!(
            matches!(
                world.admin(&wear(LONGSWORD.to_owned(), slot::CHEST), NOW),
                AdminReply::Failed { .. }
            ),
            "a sword does not go on the chest"
        );
        assert_eq!(
            world.admin(&wear(format!("#{index}"), slot::MAIN_HAND_OPTION_1), NOW),
            AdminReply::Done
        );
        {
            let player = world.world.get::<Player>(entity).expect("player");
            let gear = player.gear.as_ref().expect("gear");
            assert_eq!(
                gear.main_weapon(),
                Some((LONGSWORD, TOP)),
                "worn by its client index, at the item's top gear score"
            );
            assert_eq!(gear.bag_count(SWORD), 1, "the kit sword went into the bag");
        }
        let take_off = command(AdminAction::TakeOff {
            entity: PLAYER,
            slot: slot::MAIN_HAND_OPTION_1,
        });
        assert_eq!(world.admin(&take_off, NOW), AdminReply::Done);
        assert_eq!(
            world.admin(&take_off, NOW),
            AdminReply::Done,
            "an empty slot stays empty"
        );
        {
            let player = world.world.get::<Player>(entity).expect("player");
            let gear = player.gear.as_ref().expect("gear");
            assert_eq!(gear.main_weapon(), None);
            assert_eq!(gear.bag_count(LONGSWORD), 1);
        }
        let take = |item: String| {
            command(AdminAction::TakeItem {
                entity: PLAYER,
                item,
            })
        };
        assert!(
            matches!(
                world.admin(&take(format!("#{}", u32::MAX)), NOW),
                AdminReply::Failed { .. }
            ),
            "an index of no item takes nothing"
        );
        // A second and a third wear: the second one's sword goes into the bag, so the bag holds
        // two stacks of the worn sword's id.
        for _ in 0..2 {
            assert_eq!(
                world.admin(&wear(format!("#{index}"), slot::MAIN_HAND_OPTION_1), NOW),
                AdminReply::Done
            );
        }
        let held = |world: &SimWorld| {
            let gear = world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .expect("gear");
            (
                gear.main_weapon().map(|(id, _)| id.to_owned()),
                gear.bag_count(LONGSWORD),
            )
        };
        assert_eq!(held(&world), (Some(LONGSWORD.to_owned()), 2));
        for bag_left in [1, 0] {
            assert_eq!(
                world.admin(&take(format!("#{index}")), NOW),
                AdminReply::Done
            );
            assert_eq!(
                held(&world),
                (Some(LONGSWORD.to_owned()), bag_left),
                "one bag stack taken by its client index; the worn sword stays"
            );
        }
        assert!(
            matches!(
                world.admin(&take(format!("#{index}")), NOW),
                AdminReply::Failed { .. }
            ),
            "no bag stack left: the worn sword is never taken by index"
        );
        assert_eq!(held(&world), (Some(LONGSWORD.to_owned()), 0));
        assert_eq!(
            world.admin(&take(LONGSWORD.to_owned()), NOW),
            AdminReply::Done
        );
        assert_eq!(held(&world), (None, 0), "taken by its id, the worn one too");
    }

    #[test]
    fn a_player_without_a_bag_is_told_apart_from_a_full_bag() {
        let mut world = admitted();
        let reply = world.admin(
            &command(AdminAction::GiveItem {
                entity: PLAYER,
                item: "AnyItem".to_owned(),
                quantity: 1,
            }),
            NOW,
        );
        assert_eq!(
            reply,
            AdminReply::Failed {
                reason: NO_BAG.to_owned()
            }
        );
    }

    #[test]
    fn gm_mobs_spawn_on_a_ring_and_despawn() {
        let mut world = world_with_spawns(Vec::new());
        let spawned = world.admin(
            &command(AdminAction::SpawnMobs {
                vitals: TEST_MOB.to_owned(),
                level: TEST_LEVEL,
                at: TARGET,
                count: 3,
            }),
            NOW,
        );
        let AdminReply::Spawned { entities } = spawned else {
            panic!("spawned: {spawned:?}");
        };
        assert_eq!(entities.len(), 3);
        assert_eq!(world.mobs.gm_mobs(), entities);
        assert_eq!(
            world.admin(
                &command(AdminAction::DespawnMobs {
                    entities: Vec::new()
                }),
                NOW
            ),
            AdminReply::Done
        );
        assert!(world.mobs.gm_mobs().is_empty());
    }

    #[test]
    fn a_spawn_out_of_range_fails() {
        let mut world = world_with_spawns(Vec::new());
        let too_many = crate::world::tests::MAX_GM_SPAWN + 1;
        for (level, count) in [(0, 1), (TEST_LEVEL, 0), (TEST_LEVEL, too_many)] {
            assert!(matches!(
                world.admin(
                    &command(AdminAction::SpawnMobs {
                        vitals: TEST_MOB.to_owned(),
                        level,
                        at: TARGET,
                        count,
                    }),
                    NOW
                ),
                AdminReply::Failed { .. }
            ));
        }
    }

    #[test]
    fn a_ring_keeps_its_spacing() {
        let points = ring(0.0, 0.0, 4);
        let (x0, y0) = points[0];
        let (x1, y1) = points[1];
        let apart = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
        assert!(
            apart > crate::mobs::SPAWN_SPACING_M * 0.8
                && apart < crate::mobs::SPAWN_SPACING_M * 1.2
        );
        assert_eq!(ring(5.0, 6.0, 1), [(5.0, 6.0)]);
    }
}

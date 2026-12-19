// SPDX-License-Identifier: AGPL-3.0-or-later
//! The content a sim needs for its players besides combat: the starter kit of each archetype
//! pick, the bit of each achievement, the look of each mob prefab, and the quests.

use nw_bus::MISSION_BOARD_ID_LEN;
use nw_content::attribute_bonuses::AttributeBonuses;
use nw_content::attribute_damage::AttributeDamage;
use nw_content::camps::CampRules;
use nw_content::carry_bonus::CarryBonuses;
use nw_content::charms::ItemNames;
use nw_content::chest_lockouts::EliteChests;
use nw_content::crafting::{Recipes, StructureCosts};
use nw_content::creature_animations::{CreatureAnimations, HitVolume};
use nw_content::deaths_door::DeathsDoorRules;
use nw_content::drop_rolls::DropRolls;
use nw_content::dungeon_entrances::{EntranceDoor, entrance_rest};
use nw_content::emotes::EmoteTable;
use nw_content::equip_load::EquipLoads;
use nw_content::fishing::FishingRules;
use nw_content::game_mode_rewards::ModeRewards;
use nw_content::gameplay_config::GameplayConfig;
use nw_content::gathering::{
    CrateLoot, CrateVariant, CyclicGatherables, DetectionSpheres, GatherRules, Gatherables,
    InstancedGathers, ToolEfficiencies,
};
use nw_content::instances::InstanceCatalog;
use nw_content::interact_tags::{InteractTags, gatherable_tags, variant_tags};
use nw_content::item_repair::GearScoreUpgrades;
use nw_content::item_rolls::ItemRolls;
use nw_content::item_rules::ItemRules;
use nw_content::kill_rewards::KillRewards;
use nw_content::leaderboards::LeaderboardStats;
use nw_content::loot::{LootTables, MobLoot, PlayerLootLevels};
use nw_content::loot_limits::{LootLimitRules, LootLimits};
use nw_content::meta_achievements::MetaAchievementRules;
use nw_content::mission_weights::MissionWeights;
use nw_content::mounts::MountRules;
use nw_content::music::MusicRules;
use nw_content::music_charts::MusicCharts;
use nw_content::mutations::MutationCatalog;
use nw_content::objective_limits::ObjectiveLimitGroup;
use nw_content::passive_abilities::PassiveAbilities;
use nw_content::perk_effects::PerkEffects;
use nw_content::poi_tags::PoiTags;
use nw_content::progression::Progression;
use nw_content::quick_courses::QuickCourseRules;
use nw_content::resets::ResetClock;
use nw_content::rewards::{EventGrants, KillExperience, Rewards};
use nw_content::salvage::Salvage;
use nw_content::skins::{DyeCatalog, SkinCatalog};
use nw_content::starting_ranks::StartingRanks;
use nw_content::status_effects::StatusEffectRules;
use nw_content::store::{EffectTokens, EntitlementIndexes};
use nw_content::titles::TitleRules;
use nw_content::tradeskill_xp::{BonusChances, TradeskillCurves};
use nw_formats::objectstream::lowercase_crc32;
use nw_login::config::ShopConfig;
use nw_protocol::store_api::StoreTable;
use nw_sim_core::{EquipLoad, Position};
use nw_world::camps::CampSlices;
use nw_world::claim_plots::PlacedClaimPlot;
use nw_world::collision::QuestVolume;
use nw_world::dungeon_areas::DungeonAreas;
use nw_world::dungeon_scripts::DungeonScripts;
use nw_world::interact_tags::TagOwner;
use nw_world::quick_courses::QuickCoursePaths;
use nw_world::records::{Capital, GatherablePoint, WorldFile};
use nw_world::sign_boards::SignBoard;
use nw_world::stations::CraftingStation;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use nw_content::Tables;
use nw_content::achievements::AchievementIndexes;
use nw_content::ftue_entities::FtueLevel;
use nw_content::mob_prefabs::{ASSET_ID_LEN, MobPrefabs, PrefabKey, PrefabMember, PrefabPlace};
use nw_content::starter::StarterKits;
use nw_messages::{
    AlcState, AssetId, BundleMember, MemberState, PositionInTheWorldReplicatedState, VitalsState,
};

use crate::asset_solids::{AssetSolids, SliceSolids};
use crate::charting::ChartRules;
use crate::invite_rules::InviteRules;
use crate::objectives::{
    KillTypes, ObjectiveTree, TaskBook, TaskRow, counted_game_events, quest_drop_sources, task_rows,
};
use crate::placed_points::PlacedPoints;
use crate::trading_post::{Settlements, TradingCatalog, TradingPostConfig};
use crate::travel_rules::TravelRules;
use crate::world::day_night::TimedPlaces;
use nw_content::shop::ShopCatalog;
use nw_world::capitals::{PLOT_SLICE, capital_id};
use nw_world::control_point_rules::ControlPointRules;

/// The tutorial quest's objective id (`Objectives`).
pub const TUTORIAL_OBJECTIVE: &str = "01_SoleSurvivor2";
/// The tutorial's sword (the login kit's weapon; `01_SoleSurvivor2_Tutorial_RemoveLongsword`
/// takes it after the S1 scene): no player keeps it past the tutorial (retail newchar
/// 2026-09-18: the class weapons from 448 s on, the sword gone).
pub const TUTORIAL_SWORD: &str = "1hSwordT2_FTUE";
/// The root task of the first open-world quest of the Monarch's Bluffs beach
/// ([`nw_sim_core::StartBeach::objective`]; xp-potion-exit note, section 3.3).
pub const OPEN_WORLD_QUEST_ROOT: &str = "12_getoffbeach_container";
/// The root task of the tutorial quest `01_SoleSurvivor2` (live-tutorial note, appendix A).
pub const TUTORIAL_QUEST_ROOT: &str = "01_SoleSurvivor2_Container";

/// One objective a player can run (admin studio spec section 6.3).
#[derive(Debug, Clone, PartialEq)]
pub struct QuestDef {
    /// `ObjectiveID`.
    pub id: String,
    /// Its task tree.
    pub tree: Arc<ObjectiveTree>,
    /// `ItemRewardName` and `ItemRewardQty`, given at completion.
    pub reward: Option<(String, u32)>,
    /// `Repeatable`: it can run again after it is done.
    pub repeatable: bool,
    /// `RequiredAchievementID`: the achievement expression an NPC offers it on.
    pub requirement: Option<String>,
    /// `RequiredFaction`: the faction its player must be of, or not be of
    /// ([`nw_content::factions::faction_requirement_met`]).
    pub required_faction: Option<String>,
    /// `AchievementId`: set at completion; the next quest of the chain requires it.
    pub achievement: Option<String>,
    /// `NPCDestinationId`: the NPC the player turns it in at; without one it is done when its
    /// tree is.
    pub turn_in: Option<String>,
    /// `SuccessGameEventID`: the game event whose reward the completion gives.
    pub success_event: Option<String>,
    /// The journal limit its `Type` counts against; `None`: no limit.
    pub limit_group: Option<ObjectiveLimitGroup>,
    /// The `ObjectiveID` the client's journal record names: the id, or a mission's template.
    pub wire_objective: String,
    /// A mission's CRC-32 of its lowercase `MissionID` (the record's `m_missionId`).
    pub mission: Option<u32>,
    /// `ProgressionReward`: the rank and points of a categorical progression its end gives.
    pub progression_reward: Option<ProgressionReward>,
    /// `ObjectiveReward`: the objective its end starts.
    pub next_objective: Option<String>,
    /// `ScheduleId`: the schedule it is taken in (a season event's, `EventSummer`), or the
    /// reset point of its cooldown (`Daily`).
    pub schedule: Option<String>,
    /// `ShouldResetInProgressQuestOnScheduleEnd`: it leaves the journal when its schedule
    /// closes.
    pub resets_at_schedule_end: bool,
}

/// An objective's `ProgressionReward` cell, `<CategoricalProgressionId> <rank> [<points>]`
/// (content bundle 25810808: `Covenant 1` on `9804_C_0001_RankUp`, `CovenantTokens 1 1500` on
/// `98_C_01_theapostate`). Observed, retail `98_c_01_theapostate`: the client completed the
/// quest at 932.778 s, and at 932.816 s `Covenant` and `CovenantTokens` went from rank 0 to
/// rank 1 and the token balance rose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressionReward {
    /// `CategoricalProgressionId`.
    pub id: String,
    /// The rank the progression gets.
    pub rank: u16,
    /// The points the progression gains.
    pub points: u32,
}

impl ProgressionReward {
    /// The reward of cell `cell`; `None` for a cell without an id and a rank (the lone `1` of
    /// `Vector_Kiln_PushQuest`).
    pub fn parse(cell: &str) -> Option<Self> {
        let mut words = cell.split_whitespace();
        let id = words.next()?.to_owned();
        let rank = words.next()?.parse().ok()?;
        let points = match words.next() {
            Some(points) => points.parse().ok()?,
            None => 0,
        };
        Some(Self { id, rank, points })
    }
}

/// `Type` of an objective that a town board or a faction board gives.
const MISSION_TYPE: &str = "Mission";
/// `Type` of a town board's community goal objective (`CM_procurer_acquire_X_items`): retail
/// takes one by the CRC of its `MissionData` row (3819 `OnCommunityGoalSelectionRequest`,
/// `Hivetownboardmissions` 24.045 s), as a board takes a mission.
const COMMUNITY_GOAL_TYPE: &str = "CommunityGoal";

/// The `Objectives` cells a quest needs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ObjectiveRow {
    /// `ObjectiveID`.
    pub id: String,
    /// `Task`: the root task.
    pub root: String,
    /// `ItemRewardName`.
    pub reward_item: Option<String>,
    /// `ItemRewardQty`.
    pub reward_quantity: Option<i64>,
    /// `Repeatable`.
    pub repeatable: bool,
    /// `RequiredAchievementID`.
    pub requirement: Option<String>,
    /// `RequiredFaction`.
    pub required_faction: Option<String>,
    /// `AchievementId`.
    pub achievement: Option<String>,
    /// `NPCDestinationId`.
    pub turn_in: Option<String>,
    /// `SuccessGameEventID`.
    pub success_event: Option<String>,
    /// `Type`.
    pub kind: String,
    /// `ProgressionReward`.
    pub progression_reward: Option<String>,
    /// `ObjectiveReward`.
    pub next_objective: Option<String>,
    /// `PushObjectiveOnReqMet`: the game gives it to a player who meets its requirement.
    pub pushed: bool,
    /// `ScheduleId`.
    pub schedule: Option<String>,
    /// `ShouldResetInProgressQuestOnScheduleEnd`.
    pub resets_at_schedule_end: bool,
}

/// One `MissionData` row (finding "mission board"): an objective template (`ObjectiveID`)
/// filled in with the mission's values. The client takes a town board mission by the CRC-32
/// of its lowercase `MissionID` (3819).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MissionRow {
    /// `MissionID`.
    pub id: String,
    /// `ObjectiveID`: the template.
    pub objective: String,
    /// `AvailableTerritoryID`: the territory whose town project the mission's points raise
    /// (Inferred: retail `FM_C_16_*` missions had 16, `FM_98_03_*` 3). The record's origin is
    /// the claim of the board it was taken at ([`crate::world`] missions).
    pub territory: u16,
    /// `SuccessGameEventIdOverride`.
    pub success_event: Option<String>,
    /// `RequiredFaction`: the faction board's faction (`Covenant`, `Marauder`, `Syndicate`).
    pub required_faction: Option<String>,
    /// `TaskHaveAndReturnItemsOverride`.
    pub items: Option<String>,
    /// `TaskHaveAndReturnItemsQtyOverride`.
    pub items_count: Option<i64>,
    /// `TaskHaveAndReturnItemsItemsDropVCOverride`: the enemy that drops the items.
    pub items_drop_enemy: Option<String>,
    /// `TaskHaveAndReturnItemsDropProbabilityOverride`.
    pub items_drop_percent: Option<i64>,
    /// `TaskKillContributionOverride`.
    pub kill: Option<String>,
    /// `TaskKillContributionQtyOverride`.
    pub kill_count: Option<i64>,
    /// `POITagOverride`: the place of its tasks that enforce a location.
    pub place: Option<String>,
    /// `TaskHaveAndReturnChestDropProbabilityOverride`: the chance a container in its place
    /// drops its items.
    pub chest_percent: Option<i64>,
    /// `TaskGiveAndTakeItemOverride`: the item its give task gives (a work order).
    pub given_item: Option<String>,
    /// `TerritoryIDOverride`: the territory of its go-to-territory tasks.
    pub territory_override: Option<u32>,
    /// `OverrideLocation`: the location of its go-to tasks.
    pub location: Option<String>,
    /// `PatrolPOI1`: the place of its patrol task.
    pub patrol_place: Option<String>,
    /// `PatrolDuration` (seconds): the stay of its patrol task.
    pub patrol_duration: Option<i64>,
    /// `TaskTimerOverride` (seconds): the duration of its timer task.
    pub timer: Option<i64>,
    /// `MissionGoalType`, lowercase: the type a board slot draws
    /// ([`nw_content::mission_weights`]).
    pub goal_type: String,
    /// `IsPvpMission`.
    pub pvp: bool,
    /// `MinLevel` and `MaxLevel`: the player levels a board offers it to; `None` for no limit.
    pub levels: (Option<u32>, Option<u32>),
}

impl MissionRow {
    /// The mission's value of template task `row`; `None` when the mission changes nothing in
    /// it. Item tasks take its items, count, drops and container chance; kill tasks its enemy
    /// and count; give tasks its work order item; go-to tasks its place, territory and
    /// location; a patrol its first patrol place and stay; a timer its duration; a task that
    /// enforces its location takes the mission's place.
    fn override_of(&self, row: &TaskRow) -> Option<TaskRow> {
        let original = row;
        let placed = TaskRow {
            poi_tag: if row.enforce_location {
                self.place.clone().or(row.poi_tag.clone())
            } else {
                row.poi_tag.clone()
            },
            ..row.clone()
        };
        let row = &placed;
        match row.kind.to_ascii_lowercase().as_str() {
            "taskhaveandreturnitems" | "taskgatherandreturnitems" | "taskhaveitems" => {
                let items = self.items.clone()?;
                Some(TaskRow {
                    item_name: Some(items),
                    target_qty: self.items_count.or(row.target_qty),
                    item_drop_vc: self.items_drop_enemy.clone().or(row.item_drop_vc.clone()),
                    item_drop_probability: self.items_drop_percent.or(row.item_drop_probability),
                    chest_drop_probability: self.chest_percent.or(row.chest_drop_probability),
                    ..row.clone()
                })
            }
            "taskgiveitem" | "taskgiveandtakeitem" => Some(TaskRow {
                item_name: Some(self.given_item.clone()?),
                ..row.clone()
            }),
            // A go-to template names no place: it goes to the mission's.
            "taskgotopoitag"
            | "taskexitpoitag"
            | "taskgototerritory"
            | "taskgotopoitagonterritory" => {
                let goes = TaskRow {
                    poi_tag: self.place.clone().or(row.poi_tag.clone()),
                    territory_id: self.territory_override.or(row.territory_id),
                    override_location: self.location.clone().or(row.override_location.clone()),
                    ..row.clone()
                };
                (goes != *original).then_some(goes)
            }
            // A control point template names no territory: the mission's
            // (`FM_02_PVP_Control_Point_Covenant_quest`, `TerritoryIDOverride` 2).
            "taskcontrolpoint" => Some(TaskRow {
                territory_id: Some(self.territory_override?),
                ..row.clone()
            }),
            "patroltask" => Some(TaskRow {
                poi_tag: Some(self.patrol_place.clone()?),
                duration: self
                    .patrol_duration
                    .map(|seconds| seconds as f64)
                    .or(row.duration),
                ..row.clone()
            }),
            "tasktimer" => Some(TaskRow {
                duration: Some(self.timer? as f64),
                ..row.clone()
            }),
            "taskkillcontribution" => Some(TaskRow {
                kill_enemy_type: Some(self.kill.clone()?),
                target_qty: self.kill_count.or(row.target_qty),
                ..row.clone()
            }),
            _ => None,
        }
    }
}

/// The missions of `tables`: the enabled rows with a mission id and a template.
fn mission_rows(tables: &Tables) -> Vec<MissionRow> {
    tables
        .mission_data
        .iter()
        .flat_map(|table| &table.rows)
        .filter(|row| row.enabled != Some(false))
        .filter(|row| !row.mission_id.is_empty() && !row.objective_id.is_empty())
        .map(|row| MissionRow {
            id: row.mission_id.clone(),
            objective: row.objective_id.clone(),
            territory: row
                .available_territory_id
                .as_deref()
                .and_then(|territory| territory.trim().parse().ok())
                .unwrap_or_default(),
            success_event: Some(row.success_game_event_id_override.clone())
                .filter(|event| !event.is_empty()),
            required_faction: cell(row.required_faction.as_ref()),
            items: cell(row.task_have_and_return_items_override.as_ref()),
            items_count: row.task_have_and_return_items_qty_override,
            items_drop_enemy: cell(
                row.task_have_and_return_items_items_drop_vc_override
                    .as_ref(),
            ),
            items_drop_percent: row.task_have_and_return_items_drop_probability_override,
            kill: cell(row.task_kill_contribution_override.as_ref()),
            kill_count: row.task_kill_contribution_qty_override,
            place: cell(row.poi_tag_override.as_ref()),
            chest_percent: row.task_have_and_return_chest_drop_probability_override,
            given_item: cell(row.task_give_and_take_item_override.as_ref()),
            territory_override: row
                .territory_id_override
                .and_then(|territory| u32::try_from(territory).ok())
                .filter(|territory| *territory != 0),
            location: cell(row.override_location.as_ref()),
            patrol_place: cell(row.patrol_poi1.as_ref()),
            patrol_duration: row.patrol_duration,
            timer: row.task_timer_override,
            goal_type: row.mission_goal_type.to_lowercase(),
            pvp: row.is_pvp_mission.unwrap_or_default(),
            levels: (
                row.min_level.and_then(|level| u32::try_from(level).ok()),
                row.max_level.and_then(|level| u32::try_from(level).ok()),
            ),
        })
        .collect()
}

/// Every objective and mission by lowercase id and by the CRC-32 of that id, with the task rows
/// to build their trees.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuestBook {
    tasks: TaskBook,
    objectives: HashMap<String, ObjectiveRow>,
    /// The lowercase id of each objective by its CRC-32 (the client names quests so: 3772, 794).
    by_crc: HashMap<u32, String>,
    /// The missions by lowercase `MissionID`.
    missions: HashMap<String, MissionRow>,
    /// The lowercase id of each mission by its CRC-32 (3819).
    mission_by_crc: HashMap<u32, String>,
}

/// A cell that is empty or missing as `None`.
fn cell(value: Option<&String>) -> Option<String> {
    value.filter(|text| !text.is_empty()).cloned()
}

impl QuestBook {
    /// The objectives of `tables` over their task rows `rows` ([`task_rows`]).
    pub fn from_tables(tables: &Tables, rows: Vec<TaskRow>) -> Self {
        Self::build(
            tables
                .objectives
                .iter()
                .flat_map(|table| &table.rows)
                .map(|row| ObjectiveRow {
                    id: row.objective_id.clone(),
                    root: row.task.clone(),
                    reward_item: row.item_reward_name.clone(),
                    reward_quantity: row.item_reward_qty,
                    repeatable: row.repeatable.unwrap_or_default(),
                    requirement: cell(row.required_achievement_id.as_ref()),
                    required_faction: cell(row.required_faction.as_ref()),
                    achievement: cell(row.achievement_id.as_ref()),
                    turn_in: cell(row.npc_destination_id.as_ref()),
                    success_event: cell(row.success_game_event_id.as_ref()),
                    kind: row.r#type.clone(),
                    progression_reward: cell(row.progression_reward.as_ref()),
                    next_objective: cell(row.objective_reward.as_ref()),
                    pushed: row.push_objective_on_req_met.unwrap_or_default(),
                    schedule: cell(row.schedule_id.as_ref()),
                    resets_at_schedule_end: row
                        .should_reset_in_progress_quest_on_schedule_end
                        .unwrap_or_default(),
                }),
            TaskBook::new(rows),
        )
        .with_missions(mission_rows(tables))
    }

    /// The same book for a level with the quest volumes of the lowercase tags `volume_tags`
    /// ([`TaskBook::with_volume_tags`]).
    #[must_use]
    pub fn with_volume_tags(mut self, volume_tags: HashSet<String>) -> Self {
        self.tasks = self.tasks.with_volume_tags(volume_tags);
        self
    }

    /// The same book with the missions `missions`; the first row of an id wins.
    pub fn with_missions(mut self, missions: impl IntoIterator<Item = MissionRow>) -> Self {
        for mission in missions {
            let id = mission.id.to_lowercase();
            self.mission_by_crc.insert(lowercase_crc32(&id), id.clone());
            self.missions.entry(id).or_insert(mission);
        }
        self
    }

    /// Mission `id` (any case).
    pub fn mission(&self, id: &str) -> Option<&MissionRow> {
        self.missions.get(&id.to_lowercase())
    }

    /// Every mission.
    pub fn missions(&self) -> impl Iterator<Item = &MissionRow> {
        self.missions.values()
    }

    /// The id of the mission whose lowercase `MissionID` has the CRC-32 `crc`.
    pub fn mission_id_by_crc(&self, crc: u32) -> Option<&str> {
        let id = self.mission_by_crc.get(&crc)?;
        self.missions.get(id).map(|mission| mission.id.as_str())
    }

    /// The book of `objectives` over `tasks`; the first row of an id wins.
    pub fn build(objectives: impl IntoIterator<Item = ObjectiveRow>, tasks: TaskBook) -> Self {
        let mut by_id = HashMap::new();
        for row in objectives {
            by_id.entry(row.id.to_lowercase()).or_insert(row);
        }
        let by_crc = by_id
            .keys()
            .map(|id| (lowercase_crc32(id), id.clone()))
            .collect();
        Self {
            tasks,
            objectives: by_id,
            by_crc,
            missions: HashMap::new(),
            mission_by_crc: HashMap::new(),
        }
    }

    /// Whether objective `id` (any case) is a board mission (`Type` `Mission` or
    /// `CommunityGoal`) that no data starts ([`Self::started_by_data`]): a board gives a mission
    /// only by a `MissionData` row, so no board gives this one (content bundle 25810808:
    /// `FM_0202_objective` and the courier template `CM_merchant_transport_item`, which only
    /// their own `Objectives` rows name).
    pub(crate) fn mission_without_start(&self, id: &str) -> bool {
        self.objectives.get(&id.to_lowercase()).is_some_and(|row| {
            [MISSION_TYPE, COMMUNITY_GOAL_TYPE]
                .iter()
                .any(|kind| row.kind.eq_ignore_ascii_case(kind))
        }) && !self.started_by_data(id)
    }

    /// Whether the game data starts objective `id` (any case) without an NPC's offer: it is a
    /// mission or a mission's template, the game pushes it, a quest's end starts it
    /// (`ObjectiveReward`) or a `TaskObjective` step tracks it.
    fn started_by_data(&self, id: &str) -> bool {
        self.missions.contains_key(&id.to_lowercase())
            || self
                .missions
                .values()
                .any(|mission| mission.objective.eq_ignore_ascii_case(id))
            || self.objectives.values().any(|row| {
                (row.pushed && row.id.eq_ignore_ascii_case(id))
                    || row
                        .next_objective
                        .as_deref()
                        .is_some_and(|next| next.eq_ignore_ascii_case(id))
            })
            || self.tasks.tracks_objective(id)
    }

    /// Every objective's id and `Type`, then every mission's id and its template's `Type`,
    /// each list sorted by id: every quest a player can run.
    pub(crate) fn listing(&self) -> Vec<(String, String)> {
        let mut objectives: Vec<(String, String)> = self
            .objectives
            .values()
            .map(|row| (row.id.clone(), row.kind.clone()))
            .collect();
        objectives.sort();
        let mut missions: Vec<(String, String)> = self
            .missions
            .values()
            .map(|mission| {
                let kind = self
                    .objectives
                    .get(&mission.objective.to_lowercase())
                    .map(|template| template.kind.clone())
                    .unwrap_or_default();
                (mission.id.clone(), kind)
            })
            .collect();
        missions.sort();
        objectives.extend(missions);
        objectives
    }

    /// The quest whose lowercase id has the CRC-32 `crc`, as [`QuestBook::quest`].
    pub fn quest_by_crc(&self, crc: u32) -> Option<QuestDef> {
        self.quest(self.by_crc.get(&crc)?)
    }

    /// The quest of objective or mission `id` (any case); `None` when there is no such one or
    /// its root task is not a task row. A mission runs its template's tree with its own values,
    /// under its own id, and gives its own success event.
    pub fn quest(&self, id: &str) -> Option<QuestDef> {
        let lower = id.to_lowercase();
        if let Some(mission) = self.missions.get(&lower) {
            let template = self.objectives.get(&mission.objective.to_lowercase())?;
            let tree = self
                .tasks
                .tree_with(&template.root, |row| mission.override_of(row))?;
            return Some(QuestDef {
                id: mission.id.clone(),
                tree: Arc::new(tree),
                success_event: mission
                    .success_event
                    .clone()
                    .or_else(|| template.success_event.clone()),
                mission: Some(lowercase_crc32(&lower)),
                required_faction: mission
                    .required_faction
                    .clone()
                    .or_else(|| template.required_faction.clone()),
                // A board offers a mission again after its refresh (Inferred: retail boards
                // offer new missions every half hour).
                repeatable: true,
                ..self.def_of(template, self.tasks.tree(&template.root)?)
            });
        }
        let row = self.objectives.get(&lower)?;
        Some(self.def_of(row, self.tasks.tree(&row.root)?))
    }

    /// The quest of objective `row` with its tree `tree`.
    fn def_of(&self, row: &ObjectiveRow, tree: ObjectiveTree) -> QuestDef {
        let reward = row
            .reward_item
            .as_ref()
            .filter(|item| !item.is_empty())
            .map(|item| {
                let quantity = row
                    .reward_quantity
                    .and_then(|quantity| u32::try_from(quantity).ok())
                    .filter(|quantity| *quantity > 0)
                    .unwrap_or(1);
                (item.clone(), quantity)
            });
        QuestDef {
            id: row.id.clone(),
            tree: Arc::new(tree),
            reward,
            repeatable: row.repeatable,
            requirement: row.requirement.clone(),
            required_faction: row.required_faction.clone(),
            achievement: row.achievement.clone(),
            turn_in: row.turn_in.clone(),
            success_event: row.success_event.clone(),
            limit_group: ObjectiveLimitGroup::of_type(&row.kind),
            wire_objective: row.id.clone(),
            mission: None,
            progression_reward: row
                .progression_reward
                .as_deref()
                .and_then(ProgressionReward::parse),
            next_objective: row.next_objective.clone(),
            schedule: row.schedule.clone(),
            resets_at_schedule_end: row.resets_at_schedule_end,
        }
    }
}

/// One token of an achievement expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    Name(&'a str),
    Not,
    And,
    Or,
    Open,
    Close,
}

/// The tokens of `expression`; `None` when it holds another character.
fn tokens(expression: &str) -> Option<Vec<Token<'_>>> {
    let mut tokens = Vec::new();
    let mut rest = expression.trim_start();
    while let Some(first) = rest.chars().next() {
        let (token, length) = match first {
            '!' => (Token::Not, 1),
            '(' => (Token::Open, 1),
            ')' => (Token::Close, 1),
            '&' if rest.starts_with("&&") => (Token::And, 2),
            '|' if rest.starts_with("||") => (Token::Or, 2),
            name if name.is_ascii_alphanumeric() || name == '_' => {
                let length = rest
                    .find(|next: char| !(next.is_ascii_alphanumeric() || next == '_'))
                    .unwrap_or(rest.len());
                (Token::Name(&rest[..length]), length)
            }
            _ => return None,
        };
        tokens.push(token);
        rest = rest[length..].trim_start();
    }
    Some(tokens)
}

/// Reads an expression of `tokens` from `at`: terms joined by `||`.
fn any_of(tokens: &[Token<'_>], at: &mut usize, has: &dyn Fn(&str) -> bool) -> Option<bool> {
    let mut value = all_of(tokens, at, has)?;
    while tokens.get(*at) == Some(&Token::Or) {
        *at += 1;
        // Every term is read, so a bad one later fails the whole expression.
        value |= all_of(tokens, at, has)?;
    }
    Some(value)
}

/// Reads a term: factors joined by `&&`.
fn all_of(tokens: &[Token<'_>], at: &mut usize, has: &dyn Fn(&str) -> bool) -> Option<bool> {
    let mut value = factor(tokens, at, has)?;
    while tokens.get(*at) == Some(&Token::And) {
        *at += 1;
        value &= factor(tokens, at, has)?;
    }
    Some(value)
}

/// Reads a factor: a name, a `!` factor or a bracketed expression.
fn factor(tokens: &[Token<'_>], at: &mut usize, has: &dyn Fn(&str) -> bool) -> Option<bool> {
    let token = *tokens.get(*at)?;
    *at += 1;
    match token {
        Token::Name(name) => Some(has(name)),
        Token::Not => factor(tokens, at, has).map(|value| !value),
        Token::Open => {
            let value = any_of(tokens, at, has)?;
            (tokens.get(*at) == Some(&Token::Close)).then(|| {
                *at += 1;
                value
            })
        }
        Token::And | Token::Or | Token::Close => None,
    }
}

/// Whether the achievement expression `expression` (`RequiredAchievementID`: names joined by
/// `&&` and `||`, `!` before a name or a bracket) holds for a player who has the achievements
/// that `has` names. An expression this cannot read does not hold.
pub fn requirement_met(expression: &str, has: impl Fn(&str) -> bool) -> bool {
    let Some(tokens) = tokens(expression) else {
        return false;
    };
    if tokens.is_empty() {
        return true;
    }
    let mut at = 0;
    any_of(&tokens, &mut at, &has).is_some_and(|value| value && at == tokens.len())
}

/// What a client needs to show one mob prefab (mob-cards note, section 2).
#[derive(Debug, Clone, PartialEq)]
pub struct MobLook {
    /// The creature slice asset of its spawn card.
    pub asset: AssetId,
    /// Where its place goes: its `ALCReplicatedState`, or the position state of a mob that
    /// stands (a totem).
    pub place: PrefabPlace,
    /// The component of its vitals state.
    pub vitals_component: u64,
    /// Its retail first `ALCReplicatedState`, moved to each spawn point; `None` when the table
    /// has none.
    pub alc: Option<AlcState>,
    /// Its retail first vitals state, with each mob's health written in; `None` when the table
    /// has none.
    pub vitals: Option<VitalsState>,
    /// Its retail first position state (a mob that stands), with each mob's place written in.
    pub position: Option<PositionInTheWorldReplicatedState>,
    /// Its other states when it comes into view.
    pub first: Vec<BundleMember>,
    /// Its other states when it dies.
    pub death: Vec<BundleMember>,
    /// The paperdoll states that draw its weapon right after a fresh spawn (retail sailor 1:
    /// with its first states, 102 to 136 ms after its card).
    pub drawn: Vec<BundleMember>,
    /// Whether retail showed it as an object, not a mob
    /// ([`nw_content::mob_prefabs::MobPrefab::is_object`]).
    pub object: bool,
}

/// The look of every mob prefab, by vitals id and slice asset.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MobLooks {
    by_key: HashMap<PrefabKey, MobLook>,
    /// The asset of each vitals id's most seen prefab.
    default_asset: HashMap<u32, [u8; ASSET_ID_LEN]>,
    /// For a vitals id without a prefab of its own, the prefab of the creature slice its
    /// spawners spawn ([`MobLooks::with_spawned_slices`]).
    spawned: HashMap<u32, PrefabKey>,
}

impl MobLooks {
    /// The looks of `prefabs`. A state whose body does not decode is left out of its prefab;
    /// the second value counts them.
    pub fn of(prefabs: &MobPrefabs) -> (Self, usize) {
        let mut skipped = 0;
        let mut members = |rows: &[PrefabMember]| -> Vec<BundleMember> {
            rows.iter()
                .filter_map(|row| match MemberState::decode(row.class, &row.body) {
                    Ok(state) => Some(BundleMember {
                        component: row.component,
                        state,
                    }),
                    Err(_) => {
                        skipped += 1;
                        None
                    }
                })
                .collect()
        };
        let by_key = prefabs
            .iter()
            .map(|(key, prefab)| {
                // The ALC and vitals states of the first group are taken apart: each mob gets
                // them with its own place and health.
                let mut alc = None;
                let mut vitals = None;
                let mut position = None;
                let mut first = Vec::new();
                for member in members(&prefab.first_members) {
                    match member.state {
                        MemberState::Alc(state) => alc = Some(state),
                        MemberState::Vitals(state) => vitals = Some(state),
                        MemberState::Position(state)
                            if prefab.place == PrefabPlace::Position(member.component) =>
                        {
                            position = Some(state);
                        }
                        state => first.push(BundleMember {
                            component: member.component,
                            state,
                        }),
                    }
                }
                let look = MobLook {
                    asset: AssetId {
                        id: prefab.asset,
                        sub_id: prefab.sub_id,
                    },
                    place: prefab.place,
                    vitals_component: prefab.vitals_component,
                    alc,
                    vitals,
                    position,
                    first,
                    death: members(&prefab.death_members),
                    drawn: members(&prefab.drawn_members),
                    object: prefab.is_object(),
                };
                (key, look)
            })
            .collect();
        let looks = Self {
            by_key,
            default_asset: prefabs.default_assets().collect(),
            spawned: HashMap::new(),
        };
        (looks, skipped)
    }

    /// The bodies of the creatures of `creatures`, and of each vitals id's own look
    /// ([`MobLooks::look`] without an asset).
    pub fn bodies(&self, creatures: &CreatureAnimations) -> crate::mobs::MobBodies {
        let radius = |asset: &[u8; ASSET_ID_LEN]| {
            let creature = creatures.get(asset)?;
            Some(crate::mobs::MobBody {
                radius_m: creature.collider_radius_m()?,
                offset_m: creature.collider_offset_m(),
                half_line_m: creature.collider_half_line_m(),
            })
        };
        let vitals_ids: std::collections::BTreeSet<u32> = self
            .by_key
            .keys()
            .map(|(vitals_id, _)| *vitals_id)
            .chain(self.spawned.keys().copied())
            .collect();
        let volumes: HashMap<[u8; ASSET_ID_LEN], std::sync::Arc<[HitVolume]>> = creatures
            .iter()
            .filter(|(_, creature)| !creature.hit_volumes().is_empty())
            .map(|(asset, creature)| (*asset, creature.hit_volumes().into()))
            .collect();
        let look_asset = |vitals_id: u32| Some(self.look(vitals_id, None)?.asset.id);
        crate::mobs::MobBodies::new(
            creatures
                .iter()
                .filter_map(|(asset, _)| Some((*asset, radius(asset)?))),
            vitals_ids
                .iter()
                .filter_map(|vitals_id| Some((*vitals_id, radius(&look_asset(*vitals_id)?)?))),
        )
        .with_hit_volumes(
            volumes.iter().map(|(asset, own)| (*asset, own.clone())),
            vitals_ids.iter().filter_map(|vitals_id| {
                Some((*vitals_id, volumes.get(&look_asset(*vitals_id)?)?.clone()))
            }),
        )
    }

    /// The look of vitals id `vitals_id` with slice asset `asset`; without an asset, or when the
    /// table has no prefab of it, the vitals id's most seen look.
    pub fn look(&self, vitals_id: u32, asset: Option<[u8; ASSET_ID_LEN]>) -> Option<&MobLook> {
        asset
            .and_then(|asset| self.by_key.get(&(vitals_id, asset)))
            .or_else(|| {
                let asset = self.default_asset.get(&vitals_id)?;
                self.by_key.get(&(vitals_id, *asset))
            })
            .or_else(|| self.by_key.get(self.spawned.get(&vitals_id)?))
    }

    /// The look of the object with slice asset `asset` (a boss's attack object, a hazard:
    /// [`MobLook::object`]); of two vitals ids with that asset, the lower one's.
    pub fn object(&self, asset: [u8; ASSET_ID_LEN]) -> Option<&MobLook> {
        self.by_key
            .iter()
            .filter(|((_, own), look)| *own == asset && look.object)
            .min_by_key(|((vitals_id, _), _)| *vitals_id)
            .map(|(_, look)| look)
    }

    /// These looks with the creature slices `spawned` (vitals id, slice asset) that the level's
    /// spawners spawn ([`nw_content::creature_animations::CreatureAnimations::spawned`]): a
    /// vitals id without a prefab of its own shows a prefab of its slice (the one of the lowest
    /// vitals id), with its own vitals written in at its card. Observed: the capture-made table
    /// holds no `Barbary_Lion_61`, whose spawner spawns `barbary_lion.dynamicslice`; retail sent
    /// that slice (asset `0b7ea009...`) as the card of `Barbary_Lion_60`, `_62`, `_63` and `_66`,
    /// each with its own vitals id. Without a look the sim sent the lion as a bare place (no
    /// vitals, no death), which neither a client nor the bot could see die (bot ledger
    /// 2026-11-22 15:38, 82.6 s).
    #[must_use]
    pub fn with_spawned_slices(
        mut self,
        spawned: impl IntoIterator<Item = (u32, [u8; ASSET_ID_LEN])>,
    ) -> Self {
        let mut of_asset: HashMap<[u8; ASSET_ID_LEN], PrefabKey> = HashMap::new();
        for key in self
            .by_key
            .iter()
            .filter(|(_, look)| !look.object)
            .map(|(key, _)| key)
        {
            of_asset
                .entry(key.1)
                .and_modify(|known| *known = (*known).min(*key))
                .or_insert(*key);
        }
        for (vitals_id, asset) in spawned {
            if self.default_asset.contains_key(&vitals_id) {
                continue;
            }
            if let Some(key) = of_asset.get(&asset) {
                self.spawned.insert(vitals_id, *key);
            }
        }
        self
    }

    /// These looks with the level variants `variants` (variant vitals id, base vitals id): a
    /// variant without a look of its own or of its spawners' slice shows its base type's most
    /// seen look, with its own vitals written in. Observed (mob prefab table): of the 95
    /// variants whose base retail also showed, 92 came with the base's slice asset.
    #[must_use]
    pub fn with_variants(mut self, variants: impl IntoIterator<Item = (u32, u32)>) -> Self {
        for (variant, base) in variants {
            if variant == base
                || self.default_asset.contains_key(&variant)
                || self.spawned.contains_key(&variant)
            {
                continue;
            }
            if let Some(asset) = self.default_asset.get(&base) {
                self.spawned.insert(variant, (base, *asset));
            }
        }
        self
    }

    /// The vitals ids that show the prefab of their spawners' creature slice, with that asset.
    pub fn spawned_assets(&self) -> impl Iterator<Item = (u32, [u8; ASSET_ID_LEN])> + '_ {
        self.spawned
            .iter()
            .map(|(vitals_id, (_, asset))| (*vitals_id, *asset))
    }

    /// Prefabs with a look.
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    /// Whether there is no look.
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }
}

/// Starts a localized name, such as a `LoreData` title and the title a client reads.
const LOCALIZED_MARK: char = '@';
/// Starts the achievement of a lore note whose `LoreData` row names none; the rest is its title
/// without the [`LOCALIZED_MARK`] (Inferred: the client names `@00_Aeternum_Title_31_01`, the
/// ship's manifest task of Lessons of a Pirate's Life waits for
/// `Lore_unlock_00_Aeternum_Title_31_01`, and every `Lore_unlock_` achievement has the game event
/// `Read_LoreItem`).
const LORE_ACHIEVEMENT_PREFIX: &str = "Lore_unlock_";

/// The key of a lore title in [`LoreNotes`]: lowercase, without the localized mark `@` the
/// client and `LoreData` start it with.
fn lore_title_key(title: &str) -> String {
    title.trim_start_matches(LOCALIZED_MARK).to_lowercase()
}

/// A `LoreData` note: what a read of it sets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoreNote {
    /// The lore id: the CRC-32 of the lowercase `LoreID`, as the level's lore points name it.
    pub id: u32,
    /// The title without its localized mark, in the case of the row.
    pub title: String,
    /// The achievement a read sets: the row's `AchievementId` (Observed, bundle 25810808: the
    /// plaque `@99A_MSQ_SoulwardenIntro_Title_01_01` names
    /// `Lore_unlock_99A_MSQ_SoulwardenIntro_01_01`, the achievement
    /// `99A_MSQ_01_LearnSoulwardens` waits for), or [`LORE_ACHIEVEMENT_PREFIX`] and the title
    /// when the row names none.
    pub achievement: String,
}

impl LoreNote {
    /// The note of lore id `lore_id` and title `title`, whose row names achievement
    /// `achievement_id` (`None` or blank: none).
    pub fn of(lore_id: &str, title: &str, achievement_id: Option<&str>) -> Self {
        let title = title.trim_start_matches(LOCALIZED_MARK).to_owned();
        let achievement = achievement_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map_or_else(
                || format!("{LORE_ACHIEVEMENT_PREFIX}{title}"),
                str::to_owned,
            );
        Self {
            id: lowercase_crc32(lore_id),
            title,
            achievement,
        }
    }
}

/// The `LoreData` notes, by title and by the achievement a read sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoreNotes {
    /// The notes, by [`lore_title_key`] of their title.
    by_title: HashMap<String, LoreNote>,
    /// The title key of each note, by its achievement in lowercase.
    by_achievement: HashMap<String, String>,
}

impl LoreNotes {
    /// The notes `notes`.
    pub fn build(notes: impl IntoIterator<Item = LoreNote>) -> Self {
        let by_title: HashMap<String, LoreNote> = notes
            .into_iter()
            .map(|note| (lore_title_key(&note.title), note))
            .collect();
        let by_achievement = by_title
            .iter()
            .map(|(key, note)| (note.achievement.to_lowercase(), key.clone()))
            .collect();
        Self {
            by_title,
            by_achievement,
        }
    }

    /// The note of title `title`, with or without its localized mark, in any case.
    pub fn titled(&self, title: &str) -> Option<&LoreNote> {
        self.by_title.get(&lore_title_key(title))
    }

    /// The note whose read sets achievement `achievement`, in any case.
    pub fn unlocking(&self, achievement: &str) -> Option<&LoreNote> {
        self.by_achievement
            .get(&achievement.to_lowercase())
            .and_then(|key| self.by_title.get(key))
    }
}

/// The player content of one content bundle and mob prefab table.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlayerContent {
    /// The login kit of each archetype pick.
    pub kits: StarterKits,
    /// The bit of each achievement.
    pub achievements: AchievementIndexes,
    /// The look of each mob prefab.
    pub mob_looks: MobLooks,
    /// The animation names of each creature slice.
    pub creature_animations: CreatureAnimations,
    /// The achievement each archetype pick unlocks: (backstory id, achievement id), from
    /// `BackstoryDefinition.AchievementUnlockOverride`.
    pub archetype_unlocks: Vec<(String, String)>,
    /// Each `PlayerMilestoneModalStaticData` row's achievement conditional, keyed by the CRC-32
    /// of its lowercase `PlayerMilestoneModalId` (used by `RequestUnlockMilestoneModal`, 5929).
    pub milestone_modals: HashMap<u32, String>,
    /// The vitals id and categories of every mob type, for quest kill tasks.
    pub kill_types: KillTypes,
    /// The task tree of the tutorial quest; `None` when the content lacks it.
    pub tutorial_quest: Option<Arc<ObjectiveTree>>,
    /// Every quest; the first open-world quest is one of them.
    pub quests: QuestBook,
    /// The tutorial level's entities: its static entities, its asset entities and the retail
    /// causes of their groups.
    pub tutorial_level: FtueLevel,
    /// The gatherables.
    pub gatherables: Gatherables,
    /// The gatherable points of the sim's level, by gatherable: a gather needs one in reach.
    pub gather_points: PlacedPoints,
    /// The lore points of the sim's level, by lore id: a lore read needs one in reach.
    pub lore_points: PlacedPoints,
    /// The time of day of the sim level's spawns, gatherable points and encounter slices.
    pub time_of_day: TimedPlaces,
    /// When each schedule of the game data is open (the table and the remote config's
    /// overrides): an open world encounter whose spawner names one runs only then.
    pub schedules: nw_content::schedules::Schedules,
    /// The `LoreData` notes.
    pub lore_notes: LoreNotes,
    /// The crafting recipes.
    pub recipes: Recipes,
    /// The reward of each game event, for quest completions.
    pub rewards: Rewards,
    /// Every loot table and bucket, for gathering and mob kills.
    pub loot: LootTables,
    /// What each mob type drops when killed.
    pub mob_loot: MobLoot,
    /// The loot table of each loot crate of the level.
    pub crates: CrateLoot,
    /// The soul trials: the daily repeat of each story trial.
    pub soul_trials: nw_content::soul_trials::SoulTrials,
    /// The level's objects whose gathers are instanced (the gatherer's own).
    pub instanced_gathers: InstancedGathers,
    /// The interact tags of the level's objects, for `TaskInteract`.
    pub interact_tags: InteractTags,
    /// The row of each variant in its variation table: a start object's card names its slice's
    /// variant by it ([`nw_content::variation_rows`]).
    pub variation_rows: nw_content::variation_rows::VariationRows,
    /// The NPC ids of each talk name: a talk request names its NPC by the name the NPC's
    /// variants share ([`nw_content::npc_talk_names`]).
    pub npc_talk_names: nw_content::npc_talk_names::NpcTalkNames,
    /// The start fragment of the interaction animation of each of the level's objects (its
    /// bed, chair, rug or pet), for the player script runner's `Interaction` source
    /// ([`nw_world::interaction_animations`]); set with [`SliceAnimations`] after
    /// [`PlayerContent::new`].
    ///
    /// [`SliceAnimations`]: nw_world::interaction_animations::SliceAnimations
    pub interaction_animations: nw_world::interaction_animations::ObjectAnimations,
    /// The level's quest trigger volumes, for `TaskTriggerArea` (their `m_targetTag` is a place
    /// the player is in while its body is inside); set with [`Self::set_quest_volumes`].
    pub quest_volumes: Vec<QuestVolume>,
    /// The level's zone, area and point of interest shapes and discovery circles: the player is
    /// in a territory while its body is inside one of its polygons.
    pub territory_map: crate::territory_map::TerritoryMap,
    /// The level's zone capital plots: each one's place and raw id, the provider a mission board
    /// in its zone names.
    pub zone_plots: Vec<([f32; 3], [u8; MISSION_BOARD_ID_LEN])>,
    /// The level's crafting stations.
    pub stations: Vec<CraftingStation>,
    /// The resources each structure blueprint costs, for the stations' committed resources.
    pub structure_costs: StructureCosts,
    /// The camp blueprints and skins.
    pub camps: CampRules,
    /// The camp slices, for a placed camp's spawn group; empty until the sim loads the camp
    /// slice file.
    pub camp_slices: CampSlices,
    /// The alias spawners laid over the level's vitals spawns: one spawn per spawner, with its
    /// looks; none until the sim loads their file.
    pub spawn_looks: Arc<nw_world::alias_spawners::SpawnLooks>,
    /// The seasonal spawn groups of the open world; empty until the sim loads their file.
    pub seasonal_spawns: nw_world::seasonal_spawns::SeasonalSpawns,
    /// The hit boxes of the open world's damageable structures; empty until the sim loads their
    /// file.
    pub structure_boxes: nw_world::structure_boxes::StructureBoxes,
    /// The catacombs tiles, for the tile entities of a run; empty until the sim loads the
    /// catacombs tile file.
    pub catacomb_tiles: nw_world::catacomb_tiles::CatacombTiles,
    /// The solids of the catacombs' art tiles; empty until the sim sets them from the level
    /// collision (the catacombs level's file holds them).
    pub catacomb_solids: nw_world::catacomb_tiles::CatacombSolids,
    /// The level's claim plots, for the land claim entities; empty until the sim loads the
    /// claim plot file.
    pub claim_plots: Vec<PlacedClaimPlot>,
    /// The quick course rules.
    pub quick_courses: QuickCourseRules,
    /// The store: the mounts it sells and the entitlements every account holds; empty until the
    /// sim builds it from the content bundle.
    pub store: StoreTable,
    /// Whether the store sells, and its prices (`[shop]` of the edge config).
    pub shop: ShopConfig,
    /// The status effect each status effect token starts when spent (5818).
    pub effect_tokens: EffectTokens,
    /// The bit of each entitlement in the client's entitlement state.
    pub entitlement_indexes: EntitlementIndexes,
    /// The emotes a player may play, by the emote id of its input records.
    pub emotes: EmoteTable,
    /// The quick course paths; empty until the sim loads the quick course file.
    pub quick_course_paths: QuickCoursePaths,
    /// The settlement and fort props the server spawns; empty until the sim loads their file.
    pub town_props: nw_content::town_props::TownProps,
    /// The settlements' crafting and refining station slots and slices; empty until the sim
    /// loads their file.
    pub town_stations: nw_content::town_stations::TownStations,
    /// The solids of the level's deferred slices, the settlement stations' among them; empty
    /// until the sim sets them from the level collision.
    pub slice_solids: SliceSolids,
    /// The root groups of the open world's encounter slices, in the town props table form;
    /// empty until the sim loads their file.
    pub encounter_roots: nw_content::town_props::TownProps,
    /// The start objects of the open world's encounters, in the town props table form; empty
    /// until the sim loads their file.
    pub encounter_objects: nw_content::town_props::TownProps,
    /// The dungeon entrances of the level that are network entities ([`entrance_entities`]);
    /// empty until the sim loads the entrance table.
    pub entrance_entities: Vec<EntranceEntity>,
    /// The door capitals of the level ([`nw_content::level_doors`]); empty until the sim loads
    /// their file.
    pub level_doors: nw_content::level_doors::LevelDoors,
    /// Where a pass of each level door lands ([`nw_world::door_frames`]); empty until the
    /// sim loads the door capitals.
    pub level_door_frames: nw_world::door_frames::DoorFrames,
    /// The war boards of the level's towns ([`nw_world::sign_boards`]); empty until the sim
    /// loads the level.
    pub war_boards: Vec<SignBoard>,
    /// The town project boards of the level's towns ([`nw_world::sign_boards`]); empty until the
    /// sim loads the level.
    pub town_boards: Vec<SignBoard>,
    /// The forts of the territory wars ([`nw_content::war_forts`]); empty until the sim loads
    /// their file.
    pub war_forts: nw_content::war_forts::WarForts,
    /// The invasions of the forts ([`nw_content::invasion_forts`]); empty until the sim loads
    /// their file.
    pub invasion_forts: nw_content::invasion_forts::InvasionForts,
    /// The siege structure build costs and the supply generator recipes.
    pub siege_blueprints: nw_content::war_forts::SiegeBlueprints,
    /// The structures of the Outpost Rush outposts ([`nw_content::outpost_structures`]); empty
    /// until the sim loads their file.
    pub outpost_structures: nw_content::outpost_structures::OutpostStructures,
    /// The health and build time of the Outpost Rush structure blueprints.
    pub outpost_blueprints: nw_content::outpost_structures::OutpostBlueprints,
    /// The stats of the Outpost Rush war board ([`nw_content::warboard_stats`]).
    pub outpost_rush_board: nw_content::warboard_stats::BoardStats,
    /// The stats of the 3v3 arena war board.
    pub arena_board: nw_content::warboard_stats::BoardStats,
    /// The slice each spell spawns; empty until the sim loads the spell slice file.
    pub spell_slices: nw_content::spell_slices::SpellSlices,
    /// The status effect areas of the sim's level and of the spell slices
    /// ([`nw_world::effect_areas`]); empty until the sim loads them.
    pub effect_areas: nw_world::effect_areas::EffectAreas,
    /// The ability instance type of each spell slice and the player's instance limits
    /// ([`nw_content::ability_instances`]); empty until the sim loads their file.
    pub ability_instances: nw_content::ability_instances::AbilityInstanceTable,
    /// The projectile entity of each shot ([`nw_content::shot_entities`]).
    pub shot_entities: nw_content::shot_entities::ShotEntities,
    /// The gates of each instance level ([`nw_content::dungeon_gates`]).
    pub dungeon_gates: nw_content::dungeon_gates::DungeonGates,
    /// The mined rules that open and close them.
    pub dungeon_gate_rules: nw_content::dungeon_gates::GateRules,
    /// The loot value of a player's level by its experience.
    pub player_loot_levels: PlayerLootLevels,
    /// The point-of-interest tags of each territory, for go-to and exit tasks.
    pub poi_tags: PoiTags,
    /// The upkeep cost of each territory claim.
    pub upkeep_costs: nw_content::territory_upkeep::UpkeepCosts,
    /// The town projects and the town board missions that add points to them.
    pub territory_projects: nw_content::territory_projects::TerritoryProjects,
    /// The level's quest objects that the player breaks with its weapons.
    pub quest_objects: QuestObjects,
    /// The doors of the level's locked interact plots ([`crate::world::locked_doors`]).
    pub locked_doors: crate::world::locked_doors::LockedDoors,
    /// The leaderboards each stat feeds.
    pub leaderboards: LeaderboardStats,
    /// The gameplay values of the remote config layers (`crate::gameplay`).
    pub gameplay: GameplayConfig,
    /// The experience of a kill by the mob's level, before the multipliers.
    pub kill_experience: KillExperience,
    /// The creature type and level gap factors of a kill and the weapon mastery of each
    /// weapon item.
    pub kill_rewards: KillRewards,
    /// The affliction meters, their effects and abilities ([`crate::world`] afflictions).
    pub afflictions: nw_content::afflictions::AfflictionRules,
    /// The meta achievements of the achievements window.
    pub meta_achievements: MetaAchievementRules,
    /// The live season's pass: reward track, journey, activity card and tracked stats.
    pub seasons: nw_content::seasons::SeasonCatalog,
    /// The lowercase ids of the items that `javelin.disabled-item-classes` disables.
    pub disabled_items: HashSet<String>,
    /// The artifact objective that equipping each artifact starts.
    pub artifact_objectives: nw_content::artifacts::ArtifactObjectives,
    /// The loot limits and their resets; `None` applies no limit.
    pub loot_limits: Option<LootLimitRules>,
    /// The level table and the weapon masteries.
    pub progression: Progression,
    /// The player titles and what earns each.
    pub titles: TitleRules,
    /// The solids of the tutorial's asset entities; empty until the sim sets them from the
    /// level collision.
    pub asset_solids: AssetSolids,
    /// The fishing rules and the level's fishing hotspots.
    pub fishing: FishingRules,
    /// The musical performance rules: songs, sheets, rewards and grades.
    pub music: MusicRules,
    /// The note chart of each music sheet (`content-tool music-charts`): a played note is a hit
    /// only when it fits its chart note.
    pub music_charts: MusicCharts,
    /// The item weights and the player's equip load limits.
    pub equip_loads: EquipLoads,
    /// How level and attributes scale a weapon's damage ([`nw_content::attribute_damage`]).
    pub attribute_damage: AttributeDamage,
    /// The goal types of each board slot ([`nw_content::mission_weights`]).
    pub mission_weights: MissionWeights,
    /// The AFK rules ([`nw_content::afk_modes`]).
    pub afk_modes: nw_content::afk_modes::AfkModes,
    /// The free-for-all areas: the `TerritoryID` of each `TerritoryDefinitions` row with
    /// `IsFFA` (8 areas of the Cursed Mists in the retail data).
    pub ffa_areas: std::collections::HashSet<u16>,
    /// What each cursed item becomes when its holder's free-for-all flag goes off: item id to
    /// `MasterItemDefinitions.FFAConvertedItemId` (the cursed resources and doubloons).
    pub ffa_conversions: HashMap<String, String>,
    /// The tiers of the unique items: a higher tier given replaces the lower ones the player
    /// holds ([`nw_content::unique_tiers`]).
    pub unique_tiers: nw_content::unique_tiers::UniqueTiers,
    /// The status effects worn perks hold ([`nw_content::perk_effects`]).
    pub perk_effects: PerkEffects,
    /// The carry weight that worn bags and their perks add ([`nw_content::carry_bonus`]).
    pub carry_bonuses: CarryBonuses,
    /// The abilities attribute values hold and their mana and cooldown shares
    /// ([`nw_content::attribute_bonuses`]).
    pub attribute_bonuses: AttributeBonuses,
    /// The CRC-32 of the lowercase `CooldownData` ability ids, in table order: the abilities of
    /// each key's whole cooldown map (retail `general-other-01` 0.501 s: `cdmap1` to `cdmap3`
    /// each name the 98 abilities of the table, `(1, 1)`).
    pub cooldown_abilities: Vec<u32>,
    /// The passive abilities combat events fire, and the traits of the damage rows
    /// ([`nw_content::passive_abilities`]).
    pub passive_abilities: PassiveAbilities,
    /// When a player goes down to death's door first ([`nw_content::deaths_door`]).
    pub deaths_door: DeathsDoorRules,
    /// The mounts, their types, movement rows and dyes.
    pub mounts: MountRules,
    /// The landmarks, discoverable territories, spawn points and timings of travel.
    pub travel: TravelRules,
    /// The influence towers ([`nw_world::control_point_rules`]).
    pub control_points: ControlPointRules,
    /// The respawn points of an expedition's level ([`crate::world::dungeon_respawns`]).
    pub dungeon_landmarks: Vec<[f32; 3]>,
    /// The chartable areas, the territory of each area and what a chart and a standing rank
    /// give.
    pub charting: ChartRules,
    /// The level's phasing areas ([`phasing_areas`]).
    pub phasing_areas: Vec<u32>,
    /// The categorical progression and coins of each game event, for the tradeskill experience
    /// of gathers and crafts and the coins of salvages.
    pub event_grants: EventGrants,
    /// What the end event of a game mode match gives (capture the flag).
    pub mode_rewards: ModeRewards,
    /// The gather level modifiers and craft roll bonuses of each tradeskill's rank table.
    pub tradeskill_curves: TradeskillCurves,
    /// The `BonusItemChance` of each crafting recipe.
    pub bonus_chances: BonusChances,
    /// The categorical progression ranks a new character of each archetype pick starts with.
    pub starting_ranks: StartingRanks,
    /// The elite chests: their lock lasts until the next daily reset.
    pub elite_chests: EliteChests,
    /// The tradeskill ranks and items that gatherables ask for.
    pub gather_rules: GatherRules,
    /// The cyclic states each gatherable shows.
    pub cyclic_gatherables: CyclicGatherables,
    /// The gathering efficiency of each tool item.
    pub tools: ToolEfficiencies,
    /// What the salvage of each item gives.
    pub salvage: Salvage,
    /// What using and dropping each item does.
    pub item_rules: ItemRules,
    /// The rules of every status effect and the effects attack rows put on their target.
    pub status_effects: StatusEffectRules,
    /// Each item's gear score range, perks, durability and repair data, and the perk table.
    pub item_rolls: ItemRolls,
    /// The skin each item gives to the transmog collection and the free skins.
    pub skins: SkinCatalog,
    /// The dye colors and the dye items.
    pub dyes: DyeCatalog,
    /// The gear score rules of dropped items by player and mob level.
    pub drop_rolls: DropRolls,
    /// The `Name` text key of each item (the charm notification's `itemname`).
    pub item_names: ItemNames,
    /// The cost of each gear score upgrade level (3008).
    pub gear_score_upgrades: GearScoreUpgrades,
    /// The items the trading post takes, with their trading fields.
    pub trading: TradingCatalog,
    /// The trading post's durations, limits, fees and taxes (`[trading_post]` of the config).
    pub trading_post: TradingPostConfig,
    /// The level's settlements and outposts, which trading post orders and storages name.
    pub settlements: Settlements,
    /// Test worlds only: the tools a new character wears at its first spawn (`start_tools` of
    /// the config).
    pub start_tools: Vec<crate::config::StartTool>,
    /// What the shops sell (faction, camp, stable and event shops).
    pub shops: ShopCatalog,
    /// The generic invite activities (trade invites).
    pub invites: InviteRules,
    /// The expeditions, raids and trials.
    pub instances: InstanceCatalog,
    /// The procedural generation rules of the catacombs level (`LevelGeneratorFeatureId`
    /// `Catacombs`); `None` when the tables hold none.
    pub catacombs: Option<nw_content::catacombs::CatacombRules>,
    /// The weekly expedition mutations and what each difficulty does.
    pub mutations: MutationCatalog,
    /// The expedition entrances of the level: the slice name of each entrance capital, by its
    /// entity id (the facet entity of an `OpenDungeonMenu` or `EnterDungeon` interaction).
    pub entrances: HashMap<u64, EntranceDoor>,
    /// The encounters and loot containers of each instance game mode's level script
    /// (`instances/dungeon-scripts.json`).
    pub dungeon_scripts: DungeonScripts,
    /// What the level holds that the quests' steps need, for `!questplan` and the quest walk.
    pub quest_guide: crate::world::QuestGuide,
}

/// The catacombs generation rules of `tables`; `None` (with a warning) when they do not read.
fn catacomb_rules(tables: &Tables) -> Option<nw_content::catacombs::CatacombRules> {
    match nw_content::catacombs::CatacombRules::for_game_mode(
        tables,
        nw_content::instances::CATACOMBS_GAME_MODE,
    ) {
        Ok(rules) => Some(rules),
        Err(error) => {
            tracing::warn!(%error, "no catacombs generation rules: no catacombs run");
            None
        }
    }
}

/// Whether `capital` is an instance entrance ([`entrance_rest`]).
fn is_entrance(capital: &Capital) -> bool {
    capital
        .slice_name
        .rsplit('/')
        .next()
        .is_some_and(|name| entrance_rest(&name.to_lowercase()).is_some())
}

/// The expedition entrances among the capitals of `level`: each one's door (its slice and the
/// dungeon area of `tables` it stands in) by its entity id (`capital_id`).
pub fn dungeon_entrances(level: &WorldFile, tables: &Tables) -> HashMap<u64, EntranceDoor> {
    let areas = DungeonAreas::of_level(level, tables);
    level
        .capitals
        .iter()
        .filter(|capital| is_entrance(capital))
        .filter_map(|capital| {
            let door = EntranceDoor {
                slice: capital.slice_name.clone(),
                area_mode: areas.mode_at(capital.position).map(str::to_owned),
            };
            Some((capital_id(&capital.id)?, door))
        })
        .collect()
}

/// A dungeon entrance capital of the level as a network entity (dungeon entrance note,
/// 2026-11-12; [`nw_content::dungeon_entrances`]).
#[derive(Debug, Clone, PartialEq)]
pub struct EntranceEntity {
    /// The capital's entity id (the `GdeRef` of its card and the facet entity of its
    /// interactions).
    pub capital: u64,
    /// Where it stands.
    pub position: Position,
    /// The component of its `DungeonEntranceReplicatedState`.
    pub entrance_component: u64,
    /// Its other spawn states, each as the bytes of one bundle member.
    pub members: Vec<Vec<u8>>,
}

/// The expedition entrances among the capitals of `level` whose slice has a row in `table`,
/// as network entities. An entrance whose slice no retail capture shows has no row and stays a
/// level object only.
pub fn entrance_entities(
    level: &WorldFile,
    table: &nw_content::dungeon_entrances::DungeonEntrances,
) -> Vec<EntranceEntity> {
    level
        .capitals
        .iter()
        .filter(|capital| is_entrance(capital))
        .filter_map(|capital| {
            let id = capital_id(&capital.id)?;
            let slice = table.of_slice(&capital.slice_name)?;
            let [x, y, z] = capital.position;
            Some(EntranceEntity {
                capital: id,
                position: Position { x, y, z },
                entrance_component: slice.entrance_component,
                members: slice.members.clone(),
            })
        })
        .collect()
}

/// The phasing areas of `tables`: the `TerritoryID` of each row with a `PhasingBoundsMargin` (10
/// rows in build 25810808: the start beaches 9009 and 9011, the settlements 30155, 40186 and
/// 20333, 30112, 40102, 9196, 10330 and 30082). Retail's area phasing entries named only these
/// (40102, 9009, 30112, 40186, 9011 and 30155 over Monarch's Bluffs, Windsward and Everfall).
pub fn phasing_areas(tables: &Tables) -> Vec<u32> {
    tables
        .territory_definition
        .iter()
        .flat_map(|table| &table.rows)
        .filter(|row| {
            row.phasing_bounds_margin
                .as_deref()
                .is_some_and(|margin| !margin.is_empty())
        })
        .filter_map(|row| u32::try_from(row.territory_id).ok())
        .collect()
}

/// The smallest side of a detection square, in metres.
const MIN_DETECTION_CELL_M: f32 = 1.0;

/// The scale of a capital that names none.
const UNSCALED: f32 = 1.0;

/// The detection square of side `cell_m` that holds `at`.
fn detection_cell(at: Position, cell_m: f32) -> (i32, i32) {
    // Level places are a few thousand metres: the squares fit an i32.
    (
        (at.x / cell_m).floor() as i32,
        (at.y / cell_m).floor() as i32,
    )
}

/// A quest object of the level: a gatherable point whose gather is a game event that a quest's
/// `TaskGameEvent` counts (Grace's corruption nodules, `MSQ_CorruptedNodule_1_interact`), or a
/// damageable quest capital whose gatherable a quest's item task drops from (the tablet of
/// `12A_MSQ_08_DestroyRune`: `ItemDropVC` `MB_MSQ2_DestroyRune_Tablet` on the capital
/// `Master_Quest_Damageable_Instanced`). Retail broke both with weapon hits, with no interaction
/// from the client (newchar 2026-09-18; `12a_msq_08_destroyrune` 133.92 s, a 2071 on the tablet
/// and its 2724, then `12A_MSQ_08_RuneShards` in the bag and the task done at 133.96 s).
#[derive(Debug, Clone, PartialEq)]
pub struct QuestObject {
    /// Its gatherable's `GatherableID`.
    pub gatherable: String,
    /// The game event of its gatherable.
    pub event: String,
    /// Its gatherable is a quest drop's source and its capital is damageable: a break gives the
    /// drops of the waiting item tasks ([`crate::objectives::ObjectiveRun::gather_drops`]).
    pub drops: bool,
    /// Where it stands (the level's gatherable point).
    pub position: Position,
    /// How long it stays broken: its gatherable's `MinRespawnRate`.
    pub respawn_ms: u64,
    /// The GDE id of the level capital that stands on its point, when one does: the client knows
    /// the object by it (Observed: retail newchar 2026-09-18 carded Grace's four nodules, the
    /// capitals `IO_Custom_MSQ_CorruptedNodule_A` to `_D` on their points, by these ids).
    pub id: Option<u64>,
    /// Its capital is the object's own entity with a damage receiver: the client gets its card
    /// and damage receiver ([`crate::world`]'s quest object group). Only a capital of a slice
    /// that weapon hits break ([`HIT_OBJECT_SLICE_MARKS`]) is one. Every other capital on a
    /// point keeps its id and gets no group: its component at the damage receiver's number is
    /// Unknown, and on a spawner slice it is a spawner's. Live 2026-11-30 and 2026-12-01: a game
    /// client that got the group for the capital
    /// `Nautilez_of_Nunez_Boat_Encounter_SpawnGroup_Master` (the point of
    /// `Gimmick_BreakingWallsCannon` at 6766.87, 2175.18) closed in
    /// `SpawnerComponentClientFacet` (client function `0x143c13cd0`): the state it took was a
    /// `DamageReceiverComponentReplicatedState` (vtable `0x1485528c0`), and its second field
    /// read is not a field there. Retail sent no group of that capital's own id in the capture
    /// of the same camp (`retail-2026-11-30-monarchs-pirate-camp-sleeping-navigator`).
    pub takes_hits: bool,
    /// The radius of its gatherable's detection sphere ([`DetectionSpheres`]) times its
    /// capital's scale, in metres: a player inside it sets off its game event (Observed:
    /// GothicTorch capitals scale 1.5, entries at 9.1-11.4 m of a 7 m sphere).
    pub detection_m: Option<f32>,
    /// The quest tags of its gatherable's damageable variants
    /// ([`nw_content::interact_tags::damageable_quest_tags`]): a hit breaks it while an active
    /// task of the player names one, whether or not a task counts its game event.
    pub quest_tags: Vec<String>,
}

/// The parts of a slice name (lower case) that mark an object with a damage receiver at its
/// component 1: the `*_Damageable_*` quest slices ([`DAMAGEABLE_SLICE_MARK`]; retail's hits
/// named their ids) and the corruption nodules (Observed: retail newchar 2026-09-18 sent the
/// card and damage receiver of the capitals `IO_Custom_MSQ_CorruptedNodule_A` to `_D`).
const HIT_OBJECT_SLICE_MARKS: [&str; 2] = [DAMAGEABLE_SLICE_MARK, "io_custom_msq_corruptednodule"];

/// Whether slice `name` is an object that weapon hits break ([`HIT_OBJECT_SLICE_MARKS`]).
fn is_hit_object_slice(name: &str) -> bool {
    let name = name.to_lowercase();
    HIT_OBJECT_SLICE_MARKS
        .iter()
        .any(|mark| name.contains(mark))
}

/// The slices of the zone capital plots (`Darkness/Zone_CapitalPlot_SouthWindsward`), one per
/// zone.
const ZONE_PLOT_SLICE: &str = "zone_capitalplot";

/// The zone capital plots of `level`: each one's place and raw id (its capital key's bytes, low
/// byte first, then zeros). Observed: both retail board captures (2026-06-13, the Windsward town
/// board and faction representative) named `Zone_CapitalPlot_SouthWindsward` as the provider.
fn zone_plots(level: &WorldFile) -> Vec<([f32; 3], [u8; MISSION_BOARD_ID_LEN])> {
    level
        .capitals
        .iter()
        .filter(|capital| capital.slice_name.to_lowercase().contains(ZONE_PLOT_SLICE))
        .filter_map(|capital| {
            let mut id = [0; MISSION_BOARD_ID_LEN];
            let key = capital_id(&capital.id)?.to_le_bytes();
            id[..key.len()].copy_from_slice(&key);
            Some((capital.position, id))
        })
        .collect()
}

/// The interact tags of `level`'s capitals and spawned slices: their slices' tags and their
/// gatherable variants' `InteractTag` (`tables`), and those of each gatherable's variants for the
/// gathers of region points.
pub(crate) fn level_interact_tags(tables: &Tables, level: &WorldFile) -> InteractTags {
    let mut capital_tags = HashMap::new();
    let mut spawned_tags = HashMap::new();
    for tagged in &level.interact_tags {
        match &tagged.owner {
            TagOwner::Capital(guid) => {
                capital_tags.insert(guid.as_str(), tagged.tags.as_slice());
            }
            TagOwner::Spawned(id) => {
                spawned_tags.insert(*id, tagged.tags.as_slice());
            }
        }
    }
    InteractTags::build(
        &variant_tags(tables),
        level.capitals.iter().map(|capital| {
            (
                capital.id.as_str(),
                capital.variant_name.as_deref(),
                capital_tags
                    .get(capital.id.as_str())
                    .copied()
                    .unwrap_or(&[]),
            )
        }),
        level.spawned.iter().map(|slice| {
            (
                slice.id,
                slice.variant.as_str(),
                spawned_tags.get(&slice.id).copied().unwrap_or(&[]),
            )
        }),
    )
    .with_gatherables(gatherable_tags(tables))
    .with_places(
        level
            .capitals
            .iter()
            .map(|capital| (capital.id.as_str(), capital.position)),
        level.spawned.iter().map(|slice| (slice.id, slice.position)),
    )
}

/// The objects of `level` whose gathers are instanced, with their slices' values.
fn level_instanced_gathers(level: &WorldFile) -> InstancedGathers {
    let gathers = || level.instanced_gathers.iter();
    InstancedGathers::build(
        gathers().filter_map(|gather| match &gather.owner {
            TagOwner::Capital(guid) => Some((guid.as_str(), gather.object)),
            TagOwner::Spawned(_) => None,
        }),
        gathers().filter_map(|gather| match gather.owner {
            TagOwner::Capital(_) => None,
            TagOwner::Spawned(id) => Some((id, gather.object)),
        }),
    )
    .with_places(
        level
            .capitals
            .iter()
            .map(|capital| (capital.id.as_str(), capital.position)),
    )
}

/// The largest difference on each axis between a quest object's point and the capital on it, m
/// (Observed: 0 on the four nodules; a float's rounding).
pub(crate) const CAPITAL_ON_POINT_M: f32 = 0.01;

/// The capitals that are no spawn group (`SPAWN_MASTER_FOLDER`), by the cell of
/// [`CAPITAL_ON_POINT_M`] they stand in: a point's capitals are in its cell and the 26 around
/// it. Each point scanned every capital of the level before, and the open world's quest points
/// held the sim's start for 59 s (live 2026-11-13: since then a client could not rejoin after a
/// restart, the world refused it while the sims loaded).
struct CapitalsOnPoints<'a> {
    capitals: &'a [Capital],
    cells: HashMap<[i64; 3], Vec<usize>>,
}

impl<'a> CapitalsOnPoints<'a> {
    fn of(capitals: &'a [Capital]) -> Self {
        let mut cells: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
        for (index, capital) in capitals.iter().enumerate() {
            if !capital.slice_name.starts_with(SPAWN_MASTER_FOLDER) {
                cells
                    .entry(on_point_cell(capital.position))
                    .or_default()
                    .push(index);
            }
        }
        Self { capitals, cells }
    }

    /// The capitals on `point` (each axis within [`CAPITAL_ON_POINT_M`]), in their order.
    fn on(&self, point: [f32; 3]) -> Vec<&'a Capital> {
        let [x, y, z] = on_point_cell(point);
        let mut near: Vec<usize> = (-1..=1)
            .flat_map(|dx| {
                (-1..=1).flat_map(move |dy| (-1..=1).map(move |dz| [x + dx, y + dy, z + dz]))
            })
            .filter_map(|cell| self.cells.get(&cell))
            .flatten()
            .copied()
            .filter(|&index| {
                self.capitals[index]
                    .position
                    .iter()
                    .zip(point)
                    .all(|(a, b)| (a - b).abs() <= CAPITAL_ON_POINT_M)
            })
            .collect();
        near.sort_unstable();
        near.into_iter()
            .map(|index| &self.capitals[index])
            .collect()
    }
}

/// The [`CAPITAL_ON_POINT_M`] cell of `position`.
fn on_point_cell(position: [f32; 3]) -> [i64; 3] {
    // A world coordinate over a centimetre fits an i64.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "world coordinates in metres"
    )]
    position.map(|axis| (axis / CAPITAL_ON_POINT_M).floor() as i64)
}
/// The part of a capital's slice name that marks an object broken by weapon hits (lower case:
/// the 162 `Master_Quest_Damageable_Instanced` capitals of the open world and the other
/// `*_Damageable_*` quest slices).
const DAMAGEABLE_SLICE_MARK: &str = "damageable";
/// The folder of the generated spawn masters (`CoatGen\\<hash>\\WorldEvent_SpawnGroup_…_Master_…`,
/// `Master_Plants_…`). Such a capital spawns the object on its point as an entity of its own; it
/// is a spawner, not the object (Observed: the tutorial's spawn group at (484.5, 218.9); carding
/// it by its id crashed the client in its spawner facet, `FUN_143c13cd0`, live 2026-09-29
/// twice at 99.7 m. The nodules' capitals are placed slices, `IO_Custom_MSQ_CorruptedNodule_A`).
const SPAWN_MASTER_FOLDER: &str = "CoatGen\\";

/// The quest objects of a level.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuestObjects {
    objects: Vec<QuestObject>,
    /// The objects with a detection sphere, by their square of [`Self::detection_cell_m`].
    detecting: HashMap<(i32, i32), Vec<usize>>,
    /// The side of a detection square: the largest sphere radius, so a sphere reaches no farther
    /// than the squares next to its own.
    detection_cell_m: f32,
}

impl QuestObjects {
    /// The quest objects among the level's gatherable `points` whose game event is one of
    /// `counted` ([`Self::with_drops`] with no drop sources and no quest tags).
    pub fn build(
        points: &[GatherablePoint],
        gatherables: &Gatherables,
        spheres: &DetectionSpheres,
        counted: &HashSet<String>,
        capitals: &[Capital],
    ) -> Self {
        Self::with_drops(
            points,
            gatherables,
            spheres,
            counted,
            &HashSet::new(),
            &HashMap::new(),
            capitals,
        )
    }

    /// These objects, each without a capital's id taking the GDE id of the damageable slice of
    /// `spawned` that stands on its point (each axis within [`CAPITAL_ON_POINT_M`]): the gongs
    /// of `PuzzleMSQGong` are spawned slices of `master_quest_damageable_instanced_scripted`
    /// (variants `99f_gong_a`, `_bf`, `_c` on the points of `99F_MSQ_02_Puzzle1` to `3`), and
    /// retail's hits named those ids (`99f_msq_er_meetwiseman` 340.729 s: 2071 to
    /// `14d1789a25a8180f`, the id of `99f_gong_bf`).
    #[must_use]
    pub fn with_spawned_ids(mut self, spawned: &[nw_world::slice_data::SpawnedSlice]) -> Self {
        let damageable: Vec<&nw_world::slice_data::SpawnedSlice> = spawned
            .iter()
            .filter(|slice| slice.slice.to_lowercase().contains(DAMAGEABLE_SLICE_MARK))
            .collect();
        for object in self.objects.iter_mut().filter(|object| object.id.is_none()) {
            let point = [object.position.x, object.position.y, object.position.z];
            object.id = damageable
                .iter()
                .find(|slice| {
                    slice
                        .position
                        .iter()
                        .zip(point)
                        .all(|(a, b)| (a - b).abs() <= CAPITAL_ON_POINT_M)
                })
                .map(|slice| slice.id);
            object.takes_hits = object.id.is_some();
        }
        self
    }

    /// The quest objects among the level's gatherable `points`: those of a gatherable in
    /// `gatherables` whose game event is one of `counted` (lowercase ids), those of a gatherable
    /// of `drop_sources` (lowercase ids) on a damageable capital, and those of a gatherable with
    /// tags in `quest_tags` (by lowercase id, [`QuestObject::quest_tags`]), each with the GDE id
    /// of the capital of `capitals` on its point and its sphere of `spheres`.
    pub fn with_drops(
        points: &[GatherablePoint],
        gatherables: &Gatherables,
        spheres: &DetectionSpheres,
        counted: &HashSet<String>,
        drop_sources: &HashSet<String>,
        quest_tags: &HashMap<String, Vec<String>>,
        capitals: &[Capital],
    ) -> Self {
        let on_points = CapitalsOnPoints::of(capitals);
        let objects: Vec<QuestObject> = points
            .iter()
            .filter_map(|point| {
                let gatherable = gatherables.get(point.gatherable_id)?;
                let event = gatherable.game_event.clone()?;
                let on_point = on_points.on(point.position);
                // The damageable capital is the object when one stands on the point (the
                // tablet's point holds another capital too).
                let damageable = on_point.iter().copied().find(|capital| {
                    capital
                        .slice_name
                        .to_lowercase()
                        .contains(DAMAGEABLE_SLICE_MARK)
                });
                // A plot on the point is not the object: its own capital is (Observed: the
                // point of a corruption nodule of `12_survivors` at 7131.53, 3258.50 holds a
                // plot and the nodule's capital, and retail's card, 2071 and loot tracker
                // entry name the nodule's, `1bd1f62a3e1373b0`).
                let capital = damageable
                    .or_else(|| {
                        on_point
                            .iter()
                            .copied()
                            .find(|capital| capital.slice_name != PLOT_SLICE)
                    })
                    .or_else(|| on_point.first().copied());
                let drops =
                    damageable.is_some() && drop_sources.contains(&gatherable.id.to_lowercase());
                let tags = quest_tags
                    .get(&gatherable.id.to_lowercase())
                    .cloned()
                    .unwrap_or_default();
                (drops || !tags.is_empty() || counted.contains(&event.to_lowercase())).then(|| {
                    let [x, y, z] = point.position;
                    QuestObject {
                        gatherable: gatherable.id.clone(),
                        event,
                        drops,
                        position: Position { x, y, z },
                        respawn_ms: gatherable.respawn_ms.0,
                        id: capital.and_then(|capital| capital_id(&capital.id)),
                        takes_hits: capital
                            .is_some_and(|capital| is_hit_object_slice(&capital.slice_name)),
                        detection_m: spheres.radius_of(point.gatherable_id).map(|radius_m| {
                            radius_m
                                * capital
                                    .and_then(|capital| capital.scale)
                                    .unwrap_or(UNSCALED)
                        }),
                        quest_tags: tags,
                    }
                })
            })
            .collect();
        let detection_cell_m = objects
            .iter()
            .filter_map(|object| object.detection_m)
            .fold(MIN_DETECTION_CELL_M, f32::max);
        let mut detecting: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        for (index, object) in objects.iter().enumerate() {
            if object.detection_m.is_some() {
                detecting
                    .entry(detection_cell(object.position, detection_cell_m))
                    .or_default()
                    .push(index);
            }
        }
        Self {
            objects,
            detecting,
            detection_cell_m,
        }
    }

    /// The indexes of the objects whose detection sphere holds `at`.
    pub fn detected_at(&self, at: Position) -> Vec<usize> {
        if self.detecting.is_empty() {
            return Vec::new();
        }
        let (east, north) = detection_cell(at, self.detection_cell_m);
        (east - 1..=east + 1)
            .flat_map(|cell_east| {
                (north - 1..=north + 1).map(move |cell_north| (cell_east, cell_north))
            })
            .filter_map(|cell| self.detecting.get(&cell))
            .flatten()
            .copied()
            .filter(|index| {
                self.objects[*index].detection_m.is_some_and(|radius_m| {
                    let object = self.objects[*index].position;
                    let (east, north, up) = (at.x - object.x, at.y - object.y, at.z - object.z);
                    east * east + north * north + up * up <= radius_m * radius_m
                })
            })
            .collect()
    }

    /// The nearest object within `reach_m` of `at` that `wanted` takes, with its index.
    pub fn nearest(
        &self,
        at: Position,
        reach_m: f32,
        wanted: impl Fn(usize, &QuestObject) -> bool,
    ) -> Option<(usize, &QuestObject)> {
        self.objects
            .iter()
            .enumerate()
            .map(|(index, object)| (index, object, object.position.horizontal_distance(at)))
            .filter(|(index, object, distance)| *distance <= reach_m && wanted(*index, object))
            .min_by(|(_, _, a), (_, _, b)| a.total_cmp(b))
            .map(|(index, object, _)| (index, object))
    }

    /// The object of index `index`.
    pub fn get(&self, index: usize) -> Option<&QuestObject> {
        self.objects.get(index)
    }

    /// The indexes of the objects with a GDE id within `radius_m` of `at`.
    pub fn known_near(&self, at: Position, radius_m: f32) -> impl Iterator<Item = usize> + '_ {
        self.objects
            .iter()
            .enumerate()
            .filter(move |(_, object)| {
                object.id.is_some() && object.position.horizontal_distance(at) <= radius_m
            })
            .map(|(index, _)| index)
    }

    /// Objects in the level.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// Whether the level has none.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }
}

impl PlayerContent {
    /// Takes the level's quest volumes `volumes`: the sim counts a player in a volume's tag
    /// while its body is inside, and each `TaskTriggerArea` of such a tag waits in the tag's
    /// volumes ([`QuestBook::with_volume_tags`]).
    pub fn set_quest_volumes(&mut self, volumes: Vec<QuestVolume>) {
        let tags = volumes
            .iter()
            .map(|volume| volume.tag.to_lowercase())
            .collect();
        self.quests = std::mem::take(&mut self.quests).with_volume_tags(tags);
        self.quest_volumes = volumes;
    }

    /// The player content of `tables` (with the datasheet overrides of `gameplay` applied)
    /// with the mob looks `mob_looks`, the creature animations `creature_animations`, the
    /// tutorial level's entities `tutorial_level`, the gatherable points and capitals of the
    /// sim's level `level`, the gameplay values `gameplay` and the server's resets `resets`.
    pub fn new(
        tables: &Tables,
        mob_looks: MobLooks,
        creature_animations: CreatureAnimations,
        tutorial_level: FtueLevel,
        level: &WorldFile,
        gameplay: GameplayConfig,
        resets: ResetClock,
    ) -> Self {
        let cyclic_gatherables = CyclicGatherables::from_tables(tables);
        let level_gatherables =
            &nw_world::gather_points::level_gather_points(level, &cyclic_gatherables);
        let rows = task_rows(tables);
        let gatherables = Gatherables::from_tables(tables);
        let quest_objects = QuestObjects::with_drops(
            level_gatherables,
            &gatherables,
            &DetectionSpheres::from_tables(tables),
            &counted_game_events(&rows),
            &quest_drop_sources(&rows),
            &nw_content::interact_tags::damageable_quest_tags(tables),
            &level.capitals,
        )
        .with_spawned_ids(&level.spawned);
        let kits = StarterKits::from_tables(tables);
        let travel = TravelRules::of(tables, level, &gameplay, &kits);
        let charting = ChartRules::of(tables, level);
        Self {
            kits,
            achievements: AchievementIndexes::from_tables(tables),
            mob_looks,
            creature_animations,
            archetype_unlocks: tables
                .backstory_definition
                .iter()
                .flat_map(|table| &table.rows)
                .filter_map(|row| {
                    let unlock = row.achievement_unlock_override.clone()?;
                    Some((row.backstory_id.clone(), unlock))
                })
                .collect(),
            milestone_modals: tables
                .player_milestone_modal_static_data
                .iter()
                .flat_map(|table| &table.rows)
                .filter(|row| {
                    !row.player_milestone_modal_id.is_empty()
                        && !row.modal_milestone_conditional.is_empty()
                })
                .map(|row| {
                    (
                        lowercase_crc32(&row.player_milestone_modal_id),
                        row.modal_milestone_conditional.clone(),
                    )
                })
                .collect(),
            kill_types: KillTypes::from_tables(tables),
            tutorial_quest: ObjectiveTree::build(&rows, TUTORIAL_QUEST_ROOT).map(Arc::new),
            quests: QuestBook::from_tables(tables, rows),
            tutorial_level,
            gatherables,
            gather_points: PlacedPoints::of(
                level_gatherables
                    .iter()
                    .map(|point| (point.gatherable_id, Position::of_point(point.position))),
            ),
            time_of_day: TimedPlaces::of(level),
            lore_points: PlacedPoints::of(
                level
                    .lore
                    .iter()
                    .map(|point| (point.lore_id, Position::of_point(point.position))),
            ),
            lore_notes: LoreNotes::build(
                tables
                    .lore_data
                    .iter()
                    .flat_map(|table| &table.rows)
                    .map(|row| {
                        LoreNote::of(&row.lore_id, &row.title, row.achievement_id.as_deref())
                    }),
            ),
            recipes: Recipes::from_tables(tables),
            rewards: Rewards::from_tables(tables),
            loot: LootTables::from_tables(tables),
            mob_loot: MobLoot::from_tables(tables),
            soul_trials: nw_content::soul_trials::SoulTrials::from_tables(tables),
            crates: CrateLoot::build(
                CrateVariant::from_tables(tables),
                level.capitals.iter().filter_map(|capital| {
                    Some((capital.id.as_str(), capital.variant_name.as_deref()?))
                }),
                level
                    .spawned
                    .iter()
                    .map(|slice| (slice.id, slice.variant.as_str())),
            ),
            interact_tags: level_interact_tags(tables, level),
            variation_rows: nw_content::variation_rows::VariationRows::from_tables(tables),
            npc_talk_names: nw_content::npc_talk_names::NpcTalkNames::from_tables(tables),
            interaction_animations: nw_world::interaction_animations::ObjectAnimations::default(),
            instanced_gathers: level_instanced_gathers(level),
            quest_volumes: Vec::new(),
            territory_map: crate::territory_map::TerritoryMap::default(),
            zone_plots: zone_plots(level),
            stations: level.stations.clone(),
            structure_costs: StructureCosts::from_tables(tables),
            camps: CampRules::from_tables(tables),
            camp_slices: CampSlices::default(),
            spawn_looks: Arc::default(),
            seasonal_spawns: nw_world::seasonal_spawns::SeasonalSpawns::default(),
            structure_boxes: nw_world::structure_boxes::StructureBoxes::default(),
            catacomb_tiles: nw_world::catacomb_tiles::CatacombTiles::default(),
            catacomb_solids: nw_world::catacomb_tiles::CatacombSolids::default(),
            claim_plots: Vec::new(),
            quick_courses: QuickCourseRules::from_tables(tables),
            store: StoreTable::default(),
            shop: ShopConfig::default(),
            effect_tokens: EffectTokens::from_tables(tables),
            entitlement_indexes: EntitlementIndexes::from_tables(tables),
            emotes: EmoteTable::from_tables(tables),
            quick_course_paths: QuickCoursePaths::default(),
            town_props: nw_content::town_props::TownProps::default(),
            town_stations: nw_content::town_stations::TownStations::default(),
            slice_solids: SliceSolids::default(),
            encounter_roots: nw_content::town_props::TownProps::default(),
            encounter_objects: nw_content::town_props::TownProps::default(),
            entrance_entities: Vec::new(),
            level_doors: nw_content::level_doors::LevelDoors::default(),
            level_door_frames: nw_world::door_frames::DoorFrames::default(),
            war_boards: Vec::new(),
            town_boards: Vec::new(),
            war_forts: nw_content::war_forts::WarForts::default(),
            invasion_forts: nw_content::invasion_forts::InvasionForts::default(),
            siege_blueprints: nw_content::war_forts::SiegeBlueprints::from_tables(tables),
            outpost_structures: nw_content::outpost_structures::OutpostStructures::default(),
            outpost_blueprints: nw_content::outpost_structures::OutpostBlueprints::from_tables(
                tables,
            ),
            outpost_rush_board: nw_content::warboard_stats::BoardStats::from_tables(
                tables,
                nw_content::warboard_stats::OUTPOST_RUSH_TABLE,
            ),
            arena_board: nw_content::warboard_stats::BoardStats::from_tables(
                tables,
                nw_content::warboard_stats::ARENA_TABLE,
            ),
            spell_slices: nw_content::spell_slices::SpellSlices::default(),
            effect_areas: nw_world::effect_areas::EffectAreas::default(),
            ability_instances: nw_content::ability_instances::AbilityInstanceTable::default(),
            shot_entities: nw_content::shot_entities::ShotEntities::default(),
            dungeon_gates: nw_content::dungeon_gates::DungeonGates::default(),
            dungeon_gate_rules: nw_content::dungeon_gates::GateRules::default(),
            player_loot_levels: PlayerLootLevels::from_tables(tables),
            poi_tags: PoiTags::from_tables(tables),
            upkeep_costs: nw_content::territory_upkeep::UpkeepCosts::from_tables(tables),
            territory_projects: nw_content::territory_projects::TerritoryProjects::from_tables(
                tables,
            ),
            quest_objects,
            locked_doors: crate::world::locked_doors::LockedDoors::build(
                &level.capitals,
                &crate::world::locked_doors::locked_rows(tables),
            ),
            leaderboards: LeaderboardStats::from_tables(tables),
            kill_experience: KillExperience::from_tables(tables),
            kill_rewards: KillRewards::from_tables(tables),
            afflictions: nw_content::afflictions::AfflictionRules::of_tables(tables),
            meta_achievements: MetaAchievementRules::from_tables(tables),
            seasons: nw_content::seasons::SeasonCatalog::from_tables(tables),
            disabled_items: disabled_items(
                tables
                    .master_item_definitions
                    .iter()
                    .flat_map(|table| &table.rows)
                    .map(|row| (row.item_id.as_str(), row.item_class.as_deref())),
                &gameplay,
            ),
            artifact_objectives: nw_content::artifacts::ArtifactObjectives::from_tables(tables),
            loot_limits: Some(LootLimitRules {
                limits: LootLimits::from_tables(tables),
                clock: resets,
            }),
            schedules: nw_content::schedules::Schedules::build(
                tables.schedule_data.iter().flat_map(|table| &table.rows),
                &gameplay.schedule_overrides,
            ),
            gameplay,
            progression: Progression::of_tables(tables),
            titles: TitleRules::from_tables(tables),
            equip_loads: EquipLoads::from_tables(tables),
            attribute_damage: AttributeDamage::from_tables(tables),
            mission_weights: MissionWeights::from_tables(tables),
            afk_modes: nw_content::afk_modes::AfkModes::from_tables(tables),
            ffa_areas: tables
                .territory_definition
                .iter()
                .flat_map(|table| &table.rows)
                .filter(|row| row.is_ffa == Some(true))
                .filter_map(|row| u16::try_from(row.territory_id).ok())
                .collect(),
            ffa_conversions: tables
                .master_item_definitions
                .iter()
                .flat_map(|table| &table.rows)
                .filter_map(|row| {
                    let into = row.ffa_converted_item_id.as_ref()?;
                    Some((row.item_id.clone(), into.clone()))
                })
                .collect(),
            unique_tiers: nw_content::unique_tiers::UniqueTiers::from_tables(tables),
            perk_effects: PerkEffects::from_tables(tables),
            carry_bonuses: CarryBonuses::from_tables(tables),
            attribute_bonuses: AttributeBonuses::from_tables(tables),
            cooldown_abilities: tables
                .cooldown_data
                .iter()
                .flat_map(|table| &table.rows)
                .map(|row| lowercase_crc32(&row.ability_id))
                .collect(),
            passive_abilities: PassiveAbilities::from_tables(tables),
            deaths_door: DeathsDoorRules::from_tables(tables),
            mounts: MountRules::from_tables(tables),
            item_rules: ItemRules::from_tables(tables),
            status_effects: StatusEffectRules::from_tables(tables),
            item_rolls: ItemRolls::from_tables(tables),
            skins: SkinCatalog::from_tables(tables),
            dyes: DyeCatalog::from_tables(tables),
            drop_rolls: DropRolls::from_tables(tables),
            item_names: ItemNames::from_tables(tables),
            gear_score_upgrades: GearScoreUpgrades::from_tables(tables),
            trading: TradingCatalog::from_tables(tables),
            trading_post: TradingPostConfig::default(),
            start_tools: Vec::new(),
            settlements: Settlements::from_capitals(&level.capitals),
            shops: ShopCatalog::from_tables(tables),
            invites: InviteRules::from_tables(tables),
            travel,
            control_points: ControlPointRules::of(tables, level),
            dungeon_landmarks: crate::world::dungeon_respawns::respawn_landmarks(level),
            charting,
            phasing_areas: phasing_areas(tables),
            event_grants: EventGrants::from_tables(tables),
            mode_rewards: ModeRewards::from_tables(tables),
            tradeskill_curves: TradeskillCurves::from_tables(tables),
            bonus_chances: BonusChances::from_tables(tables),
            starting_ranks: StartingRanks::from_tables(tables),
            elite_chests: EliteChests::from_tables(tables),
            gather_rules: GatherRules::from_tables(tables),
            cyclic_gatherables,
            tools: ToolEfficiencies::from_tables(tables),
            salvage: Salvage::from_tables(tables),
            asset_solids: AssetSolids::default(),
            fishing: FishingRules::from_tables(tables).with_hotspots(
                level
                    .spawned
                    .iter()
                    .map(|slice| (slice.slice.as_str(), slice.position)),
            ),
            music: MusicRules::from_tables(tables),
            // The chart file comes apart from the tables: the run loads it.
            music_charts: MusicCharts::default(),
            instances: InstanceCatalog::from_tables(tables),
            catacombs: catacomb_rules(tables),
            mutations: MutationCatalog::from_tables(tables),
            entrances: dungeon_entrances(level, tables),
            dungeon_scripts: DungeonScripts::default(),
            quest_guide: crate::world::QuestGuide::default(),
        }
    }

    /// The equip load category of a character wearing `items` (item ids and their perks);
    /// `None` without the player's limits ([`nw_sim_core::equip_load::category_of`]).
    pub fn equip_load<'a>(
        &self,
        items: impl IntoIterator<Item = (&'a str, &'a [String])>,
    ) -> Option<EquipLoad> {
        nw_sim_core::equip_load::category_of(&self.equip_loads, items)
    }

    /// The share the equip load category `load` adds to the damage of a player's hits
    /// (`EquipLoadDamageMult*`); 0 without the player's limits.
    pub fn equip_load_damage(&self, load: EquipLoad) -> f64 {
        self.equip_loads.limits.map_or(0.0, |limits| {
            let mods = limits.damage_mods;
            match load {
                EquipLoad::Fast => mods.fast,
                EquipLoad::Normal => mods.normal,
                EquipLoad::Slow => mods.slow,
                EquipLoad::Overburdened => mods.overburdened,
            }
        })
    }

    /// Whether item `item_id` (any case) is disabled.
    pub fn is_item_disabled(&self, item_id: &str) -> bool {
        self.disabled_items.contains(&item_id.to_lowercase())
    }

    /// Whether item `item_id` (any case) is of UI item class number `class` (the by-class item
    /// calls 3938, 2946, 2945; `nw_content::ui_item_class`).
    pub fn is_of_ui_class(&self, item_id: &str, class: u64) -> bool {
        self.item_rolls.item(item_id).is_some_and(|row| {
            nw_content::ui_item_class::is_of_ui_class(row.ui_item_class.as_deref(), class)
        })
    }
}

/// The lowercase ids of the master `items` (`ItemID`, `ItemClass`) whose class list holds a
/// class that `gameplay` disables (client check `FUN_14443ea80`, build 25810808: an item is
/// disabled when one of its classes is in `javelin.disabled-item-classes`).
fn disabled_items<'a>(
    items: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    gameplay: &GameplayConfig,
) -> HashSet<String> {
    items
        .into_iter()
        .filter(|(_, class)| class.is_some_and(|class| gameplay.is_class_disabled(class)))
        .map(|(item_id, _)| item_id.to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use nw_content::gathering::InstancedObject;
    use nw_world::instanced_loot::{InstancedGather, POI_LOOT};

    use super::*;

    /// The content table gives the `0716_0101_malevolentofferings` totem its retail card: no
    /// ALC state, its place in its position state (retail asset `dfca856d...`).
    #[test]
    fn the_totem_of_malevolent_offerings_has_a_look_that_stands() {
        let prefabs = MobPrefabs::load(&nw_content::layout::repo_layout()).expect("table");
        let (looks, _) = MobLooks::of(&prefabs);
        let totem = looks
            .look(
                nw_formats::objectstream::lowercase_crc32("Lost_Totem_60"),
                None,
            )
            .expect("the totem's look");
        assert!(
            matches!(totem.place, PrefabPlace::Position(_)),
            "{:?}",
            totem.place
        );
        assert!(totem.alc.is_none() && totem.position.is_some());
        assert_eq!(
            hex::encode(totem.asset.id),
            "dfca856db79554028007299f865ece4c"
        );
    }

    #[test]
    fn a_progression_reward_cell_names_its_progression_rank_and_points() {
        // Content bundle 25810808: `9804_C_0001_RankUp`, `98_C_01_theapostate` and
        // `Vector_Kiln_PushQuest`.
        assert_eq!(
            ProgressionReward::parse("Covenant 1"),
            Some(ProgressionReward {
                id: "Covenant".to_owned(),
                rank: 1,
                points: 0,
            })
        );
        assert_eq!(
            ProgressionReward::parse("CovenantTokens 1 1500"),
            Some(ProgressionReward {
                id: "CovenantTokens".to_owned(),
                rank: 1,
                points: 1_500,
            })
        );
        assert_eq!(ProgressionReward::parse("1"), None);
        assert_eq!(ProgressionReward::parse("Covenant one"), None);
    }

    #[test]
    fn the_data_starts_a_mission_a_template_a_pushed_a_next_and_a_tracked_objective() {
        use crate::objectives::{TaskBook, TaskRow};
        const TEMPLATE: &str = "FM_killx_location";
        const MISSION: &str = "FM_Raid_0205";
        const PUSHED: &str = "Quest_28007";
        const FIRST: &str = "98_C_01_theapostate";
        const NEXT: &str = "98_C_0102_RankUp";
        const TRACKED: &str = "0402_0401_factionhandoff";
        const LEGACY: &str = "FM_0202_objective";
        const COURIER: &str = "CM_merchant_transport_item";
        let row = |id: &str| ObjectiveRow {
            id: id.to_owned(),
            root: "root".to_owned(),
            ..ObjectiveRow::default()
        };
        let book = QuestBook::build(
            [
                ObjectiveRow {
                    pushed: true,
                    ..row(PUSHED)
                },
                ObjectiveRow {
                    next_objective: Some(NEXT.to_owned()),
                    progression_reward: Some("CovenantTokens 1 1500".to_owned()),
                    ..row(FIRST)
                },
                row(NEXT),
                row(TRACKED),
                ObjectiveRow {
                    kind: MISSION_TYPE.to_owned(),
                    ..row(LEGACY)
                },
                ObjectiveRow {
                    kind: COMMUNITY_GOAL_TYPE.to_owned(),
                    ..row(COURIER)
                },
                ObjectiveRow {
                    kind: MISSION_TYPE.to_owned(),
                    ..row(TEMPLATE)
                },
            ],
            TaskBook::new(vec![
                TaskRow {
                    task_id: "root".to_owned(),
                    kind: "ConsecutiveTaskContainer".to_owned(),
                    sub_tasks: vec!["push".to_owned()],
                    ..TaskRow::default()
                },
                TaskRow {
                    task_id: "push".to_owned(),
                    kind: "TaskObjective".to_owned(),
                    item_name: Some(TRACKED.to_owned()),
                    ..TaskRow::default()
                },
            ]),
        )
        .with_missions([MissionRow {
            id: MISSION.to_owned(),
            objective: TEMPLATE.to_owned(),
            ..MissionRow::default()
        }]);
        for started in [MISSION, TEMPLATE, PUSHED, NEXT, TRACKED] {
            assert!(book.started_by_data(&started.to_uppercase()), "{started}");
        }
        assert!(!book.started_by_data(FIRST), "an NPC offers it");
        assert!(!book.started_by_data(LEGACY), "nothing names it");
        assert!(book.mission_without_start(LEGACY));
        assert!(
            book.mission_without_start(COURIER),
            "a town board goal no mission row names"
        );
        assert!(
            !book.mission_without_start(TEMPLATE),
            "a mission row's template"
        );
        assert!(!book.mission_without_start(FIRST), "no board mission");
        let first = book.quest(FIRST).expect("quest");
        assert_eq!(first.next_objective.as_deref(), Some(NEXT));
        assert_eq!(
            first.progression_reward.map(|reward| reward.points),
            Some(1_500)
        );
    }

    #[test]
    fn the_levels_instanced_capitals_and_spawned_slices_have_instanced_gathers() {
        /// The retail start-beach armour chest's capital and the facet entity of its retail
        /// request (ledger newchar-retail-2026-09-18).
        const CHEST_GUID: &str = "aabcf082-9526-2edf-760b-043d3db212c4";
        const CHEST_FACET: u64 = 0xdcb7_f4bf_a894_3c1b;
        const SPAWNED_WELL: u64 = 0x1234_5678_9abc_def0;
        /// `master_lootcontainer`: `InstancedLootType::POILoot`, `m_aoiRadius` 80 m.
        const CHEST: InstancedObject = InstancedObject {
            loot_type: POI_LOOT,
            aoi_radius_m: Some(80.0),
        };
        /// `master_quest_instanced`: `InstancedLootType::Quest`, `m_aoiRadius` 100 m.
        const WELL: InstancedObject = InstancedObject {
            loot_type: 4,
            aoi_radius_m: Some(100.0),
        };
        let level = WorldFile {
            instanced_gathers: vec![
                InstancedGather {
                    owner: TagOwner::Capital(CHEST_GUID.to_owned()),
                    object: CHEST,
                },
                InstancedGather {
                    owner: TagOwner::Spawned(SPAWNED_WELL),
                    object: WELL,
                },
            ],
            ..WorldFile::default()
        };
        let instanced = level_instanced_gathers(&level);
        assert_eq!(instanced.of(CHEST_FACET), Some(CHEST));
        assert_eq!(instanced.of(SPAWNED_WELL), Some(WELL));
        assert!(
            !instanced.instanced(CHEST_FACET + 8),
            "another object is shared"
        );
    }

    /// The gong `99F_MSQ_02_Puzzle2` (world file of build 25810808): its point holds no capital
    /// but the damageable spawned slice `99f_gong_bf` (id `14d1789a25a8180f`, the facet entity of
    /// retail's hits), whose id the quest object takes; another spawned slice there is no object.
    #[test]
    fn a_gong_quest_object_takes_the_id_of_the_damageable_slice_on_its_point() {
        use nw_content::gathering::{DetectionSpheres, Gatherable, Gatherables};
        const GONG: &str = "99F_MSQ_02_Puzzle2";
        const EVENT: &str = "99F_MSQ_02_Puzzle2_interact";
        const GONG_ID: u64 = 0x14d1_789a_25a8_180f;
        const GONG_AT: [f32; 3] = [8288.1, 6693.65, 188.34];
        let gatherables = Gatherables::build([Gatherable {
            id: GONG.to_owned(),
            gather_ms: 1_000,
            respawn_ms: (0, 0),
            loot_table: None,
            loot_container: true,
            tradeskill: Some("None".to_owned()),
            tool_required: false,
            by_hand: true,
            game_event: Some(EVENT.to_owned()),
            action: None,
            fragment: None,
        }]);
        let point = GatherablePoint {
            gatherable_id: lowercase_crc32(GONG),
            position: GONG_AT,
            ..GatherablePoint::default()
        };
        let spawned = |id: u64, slice: &str| nw_world::slice_data::SpawnedSlice {
            id,
            slice: slice.to_owned(),
            variant: String::new(),
            position: GONG_AT,
        };
        let objects = QuestObjects::build(
            &[point],
            &gatherables,
            &DetectionSpheres::default(),
            &HashSet::from([EVENT.to_lowercase()]),
            &[],
        )
        .with_spawned_ids(&[
            spawned(GONG_ID + 1, "slices/props/gong_base_mesh"),
            spawned(
                GONG_ID,
                "slices/gatherables/master_quest_damageable_instanced_scripted",
            ),
        ]);
        let at = Position {
            x: GONG_AT[0],
            y: GONG_AT[1],
            z: GONG_AT[2],
        };
        let (_, gong) = objects.nearest(at, 1.0, |_, _| true).expect("the gong");
        assert_eq!(gong.id, Some(GONG_ID));
    }

    /// The pylon `09A_S16_ReroutePylonA` (capital `75fe1bfe-...`, slice `Master_Quest_Instanced`,
    /// world file of build 25810808): a gather that names it by its gatherable point finds the
    /// instanced capital on that point; a point beside it finds none.
    #[test]
    fn an_instanced_capital_is_found_by_the_point_it_stands_on() {
        const PYLON_GUID: &str = "75fe1bfe-9b34-30fb-a1d0-f73e72b0709f";
        const PYLON_AT: [f32; 3] = [8364.0, 1421.0, 279.79];
        const QUEST: InstancedObject = InstancedObject {
            loot_type: 4,
            aoi_radius_m: Some(100.0),
        };
        let level = WorldFile {
            capitals: vec![nw_world::records::Capital {
                id: PYLON_GUID.to_owned(),
                position: PYLON_AT,
                ..nw_world::records::Capital::default()
            }],
            instanced_gathers: vec![InstancedGather {
                owner: TagOwner::Capital(PYLON_GUID.to_owned()),
                object: QUEST,
            }],
            ..WorldFile::default()
        };
        let instanced = level_instanced_gathers(&level);
        assert_eq!(instanced.at(PYLON_AT, CAPITAL_ON_POINT_M), Some(QUEST));
        let [x, y, z] = PYLON_AT;
        assert_eq!(instanced.at([x + 1.0, y, z], CAPITAL_ON_POINT_M), None);
    }

    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_phasing_areas_are_the_rows_with_a_phasing_margin() {
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let mut areas = phasing_areas(&bundle.tables);
        areas.sort_unstable();
        assert_eq!(
            areas,
            [
                9_009, 9_011, 9_196, 10_330, 20_333, 30_082, 30_112, 30_155, 40_102, 40_186
            ]
        );
    }

    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_war_declaration_cost_and_the_pvp_mission_influence_are_the_bundle_values() {
        /// The PvP faction mission influence grants (`FactionInfluenceAmount`).
        const GRANTS: [u64; 3] = [50, 100, 200];
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let tables = &bundle.tables;
        let modifiers: std::collections::HashMap<i64, f64> = tables
            .territory_definition
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| Some((row.territory_id, row.upkeep_modifier?)))
            .collect();
        for row in tables
            .territory_upkeep_definition
            .iter()
            .flat_map(|table| &table.rows)
        {
            for key in nw_messages::CLAIM_KEYS {
                let modifier = modifiers[&i64::from(key)];
                let cost = (row.wardec_cost as f64 * modifier).round() as u64;
                assert_eq!(
                    cost,
                    nw_db::WAR_DECLARATION_COST,
                    "level {} claim {key}",
                    row.level
                );
            }
        }
        let grants = nw_content::rewards::EventGrants::from_tables(tables);
        for (event, points) in [
            ("PVPFaction-V2_15", GRANTS[0]),
            ("PVPFactionV2_15", GRANTS[1]),
            ("PVPFaction+V2_15", GRANTS[2]),
        ] {
            assert_eq!(
                grants.get(event).expect(event).faction_influence,
                points,
                "{event}"
            );
        }
    }

    #[test]
    fn a_mission_fills_its_go_to_patrol_timer_and_transport_templates() {
        // Template rows `M_task_goto_POITag`, `M_task_goto_territoryID`, `PVP_task_patrol`,
        // `M_task_give_transport_item` and a timer.
        let mission = MissionRow {
            place: Some("Windsward_Settlement_01".to_owned()),
            territory_override: Some(12),
            patrol_place: Some("Fort_A".to_owned()),
            patrol_duration: Some(60),
            timer: Some(90),
            given_item: Some("WorkOrder_T1".to_owned()),
            ..MissionRow::default()
        };
        let row = |kind: &str| TaskRow {
            task_id: kind.to_owned(),
            kind: kind.to_owned(),
            ..TaskRow::default()
        };
        let goes = mission.override_of(&row("TaskGoToPOITag")).expect("go-to");
        assert_eq!(goes.poi_tag.as_deref(), Some("Windsward_Settlement_01"));
        let territory = mission
            .override_of(&row("TaskGoToTerritory"))
            .expect("territory");
        assert_eq!(territory.territory_id, Some(12));
        let patrol = mission.override_of(&row("PatrolTask")).expect("patrol");
        assert_eq!(
            (patrol.poi_tag.as_deref(), patrol.duration),
            (Some("Fort_A"), Some(60.0))
        );
        let timer = mission.override_of(&row("TaskTimer")).expect("timer");
        assert_eq!(timer.duration, Some(90.0));
        let carried = mission
            .override_of(&row("TaskGiveAndTakeItem"))
            .expect("transport");
        assert_eq!(carried.item_name.as_deref(), Some("WorkOrder_T1"));
        assert_eq!(
            MissionRow::default().override_of(&row("TaskGoToPOITag")),
            None,
            "a mission without a place changes nothing"
        );
    }

    #[test]
    fn the_capitals_on_a_point_are_those_within_a_centimetre_in_their_order() {
        const HALF_CELL_M: f32 = CAPITAL_ON_POINT_M / 2.0;
        let capital = |id: &str, slice: &str, position| Capital {
            id: id.to_owned(),
            slice_name: slice.to_owned(),
            position,
            ..Capital::default()
        };
        let capitals = [
            capital(
                "near-across-a-cell",
                "slices/a",
                [-HALF_CELL_M, 0.0, HALF_CELL_M],
            ),
            capital("too-far", "slices/b", [3.0 * CAPITAL_ON_POINT_M, 0.0, 0.0]),
            capital("spawn-group", "CoatGen\\x\\Master", [0.0, 0.0, 0.0]),
            capital("on-it", "slices/c", [HALF_CELL_M, 0.0, 0.0]),
        ];
        let on = CapitalsOnPoints::of(&capitals);
        let ids: Vec<&str> = on
            .on([HALF_CELL_M / 2.0, 0.0, 0.0])
            .into_iter()
            .map(|capital| capital.id.as_str())
            .collect();
        assert_eq!(ids, ["near-across-a-cell", "on-it"]);
        assert!(on.on([100.0, 0.0, 0.0]).is_empty());
    }

    #[test]
    fn a_quest_object_takes_the_id_of_a_placed_capital_not_of_a_spawn_master() {
        const NODULE: &str = "IO_MSQ_Nodule";
        const EVENT: &str = "MSQ_CorruptedNodule_1_interact";
        const PLACED: &str = "aaaaaaaa-0000-0000-0000-000000000001";
        const MASTER: &str = "bbbbbbbb-0000-0000-0000-000000000002";
        const PLOT: &str = "cccccccc-0000-0000-0000-000000000003";
        const ON_PLOT: &str = "dddddddd-0000-0000-0000-000000000004";
        const SPAWNER_PLOT: &str = "eeeeeeee-0000-0000-0000-000000000005";
        const SPAWNER: &str = "ffffffff-0000-0000-0000-000000000006";
        const BOAT_GROUP: &str = "abababab-0000-0000-0000-000000000007";
        const TABLET_PLOT: &str = "cdcdcdcd-0000-0000-0000-000000000008";
        const TABLET: &str = "efefefef-0000-0000-0000-000000000009";
        let gatherables = Gatherables::build([nw_content::gathering::Gatherable {
            id: NODULE.to_owned(),
            gather_ms: 0,
            respawn_ms: (0, 0),
            loot_table: None,
            loot_container: false,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: Some(EVENT.to_owned()),
            action: None,
            fragment: None,
        }]);
        let point = |x| GatherablePoint {
            gatherable_id: lowercase_crc32(NODULE),
            position: [x, 0.0, 0.0],
            ..GatherablePoint::default()
        };
        let capital = |id: &str, slice: &str, x| Capital {
            id: id.to_owned(),
            slice_name: slice.to_owned(),
            position: [x, 0.0, 0.0],
            ..Capital::default()
        };
        let objects = QuestObjects::build(
            &[
                point(0.0),
                point(10.0),
                point(20.0),
                point(30.0),
                point(40.0),
                point(50.0),
            ],
            &gatherables,
            &DetectionSpheres::default(),
            &HashSet::from([EVENT.to_lowercase()]),
            &[
                capital(PLOT, PLOT_SLICE, 20.0),
                capital(ON_PLOT, "slices/IO_Custom_MSQ_CorruptedNodule_A", 20.0),
                capital(PLACED, "slices/IO_Custom_MSQ_CorruptedNodule_A", 0.0),
                capital(SPAWNER_PLOT, PLOT_SLICE, 30.0),
                capital(SPAWNER, "Master_Quest_Instanced", 30.0),
                capital(
                    BOAT_GROUP,
                    "WorldEvents/Universal/BoatLanding/POI/Nautilez_of_Nunez_Boat_Encounter_SpawnGroup_Master",
                    40.0,
                ),
                capital(TABLET_PLOT, PLOT_SLICE, 50.0),
                capital(TABLET, "Master_Quest_Damageable_Instanced", 50.0),
                capital(
                    MASTER,
                    "CoatGen\\831a57a1\\WorldEvent_SpawnGroup_Single_Master_bbbbbbbb",
                    10.0,
                ),
            ],
        );
        assert_eq!(
            objects.get(0).and_then(|object| object.id),
            capital_id(PLACED)
        );
        assert_eq!(
            objects.get(1).and_then(|object| object.id),
            None,
            "a spawn master is not the object"
        );
        assert_eq!(
            objects.get(2).and_then(|object| object.id),
            capital_id(ON_PLOT),
            "a plot on the point is not the object"
        );
        assert!(
            objects.get(2).is_some_and(|object| object.takes_hits),
            "a nodule's own capital takes hits"
        );
        // A capital that is no hit object keeps its id (the loot tracker names it), and the
        // client gets no damage receiver for it: a master spawner and a spawn group of a world
        // event are spawners.
        for (index, guid) in [(3, SPAWNER), (4, BOAT_GROUP)] {
            let object = objects.get(index).expect("the object");
            assert_eq!(object.id, capital_id(guid));
            assert!(!object.takes_hits, "object {index} is no hit object");
        }
        let tablet = objects.get(5).expect("the sixth object");
        assert_eq!(tablet.id, capital_id(TABLET));
        assert!(tablet.takes_hits, "a damageable slice takes hits");
    }

    #[test]
    fn the_tutorial_swordsman_s_gear_is_a_slow_equip_load() {
        // The player row of the retail encumbrance limits, the Swordsman kit's tutorial armor
        // overrides and sword: 304.5 of 500, slow; retail's newchar dodges fit the slow clips.
        let content = PlayerContent {
            equip_loads: EquipLoads::new(
                [
                    (
                        "SwordsmanArchetypeChest",
                        Some(120.0),
                        Some("HeavyChest_Balanced"),
                    ),
                    (
                        "SwordsmanArchetypeHands",
                        Some(60.0),
                        Some("HeavyHands_Balanced"),
                    ),
                    (
                        "SwordsmanArchetypeLegs",
                        Some(80.0),
                        Some("HeavyLegs_Balanced"),
                    ),
                    (
                        "SwordsmanArchetypeFeet",
                        Some(60.0),
                        Some("HeavyFeet_Balanced"),
                    ),
                    ("1hSwordT2_FTUE", Some(36.0), Some("1hSwordT2_FTUE")),
                ],
                [
                    ("HeavyChest_Balanced", Some(110.555_807_775)),
                    ("HeavyHands_Balanced", Some(47.381_060_475)),
                    ("HeavyLegs_Balanced", Some(63.174_747_3)),
                    ("HeavyFeet_Balanced", Some(47.381_060_475)),
                ],
                Some(nw_content::equip_load::EquipLoadRatios {
                    base_max: 500.0,
                    normal_percent: 26.0,
                    slow_percent: 46.0,
                    overburdened_percent: 100.0,
                    damage_mods: nw_content::equip_load::EquipLoadDamage::default(),
                }),
            ),
            ..PlayerContent::default()
        };
        let worn = [
            "SwordsmanArchetypeChest",
            "SwordsmanArchetypeHands",
            "SwordsmanArchetypeLegs",
            "SwordsmanArchetypeFeet",
            "1hSwordT2_FTUE",
        ]
        .map(|item| (item, &[][..]));
        assert_eq!(content.equip_load(worn), Some(EquipLoad::Slow));
        assert_eq!(
            content.equip_load([("1hSwordT2_FTUE", &[][..])]),
            Some(EquipLoad::Fast)
        );
        assert_eq!(PlayerContent::default().equip_load(worn), None);
    }

    #[test]
    fn the_items_of_a_disabled_class_are_disabled() {
        let gameplay = GameplayConfig {
            disabled_item_classes: vec!["Dagger".to_owned()],
            ..GameplayConfig::default()
        };
        let content = PlayerContent {
            disabled_items: disabled_items(
                [
                    (
                        "1hDaggerDropT2",
                        Some("Weapon+EquippableMainHand+Dagger+Melee"),
                    ),
                    (
                        "1hSwordT2_FTUE",
                        Some("Weapon+EquippableMainHand+Sword+Melee"),
                    ),
                    ("NoClass", None),
                ],
                &gameplay,
            ),
            ..PlayerContent::default()
        };
        assert!(content.is_item_disabled("1hdaggerdropt2"));
        assert!(!content.is_item_disabled("1hSwordT2_FTUE"));
        assert!(!content.is_item_disabled("NoClass"));
    }

    const SAILOR: u32 = 2_288_616_137;

    #[test]
    fn a_requirement_reads_the_retail_expressions() {
        // Retail RequiredAchievementID cells (beach-quests note).
        const GET_OFF_BEACH: &str = "!S_introtosettlement && !Watched_IGC_Aelstrom_WW";
        const BOAR_FEAST: &str = "S_skinningknife_mb && !Archetype_Mercenary && \
            !Archetype_Warmonger && !Archetype_Tracker && !Archetype_Musketeer && \
            !Archetype_Occultist && !Archetype_Theurgist && !Archetype_Wanderer";
        const BOAR_FEAST_MYSTIC: &str = "S_skinningknife_mb && Archetype_Theurgist";
        let mystic = |name: &str| ["S_skinningknife_mb", "Archetype_Theurgist"].contains(&name);
        let nobody = |_: &str| false;
        assert!(requirement_met(GET_OFF_BEACH, nobody));
        assert!(!requirement_met(GET_OFF_BEACH, |name| name == "S_introtosettlement"));
        assert!(requirement_met(BOAR_FEAST_MYSTIC, mystic));
        assert!(
            !requirement_met(BOAR_FEAST, mystic),
            "the mystic gets its own variant"
        );
        assert!(requirement_met(BOAR_FEAST, |name| name == "S_skinningknife_mb"));
        assert!(requirement_met("(A || B) && !C", |name| name == "B"));
        assert!(!requirement_met("(A || B) && !C", |name| name != "A"));
        assert!(requirement_met("", nobody), "no requirement");
        assert!(!requirement_met("A &&", |_| true), "a cut expression");
        assert!(!requirement_met("(A", |_| true));
        assert!(!requirement_met("A = B", |_| true));
    }

    #[test]
    fn a_quest_is_found_by_the_crc_of_its_id() {
        // Retail 3772 of 12_skinningknife.
        const SKINNING_KNIFE: u32 = 0xf523_32f7;
        let book = QuestBook::build(
            [ObjectiveRow {
                id: "12_skinningknife".to_owned(),
                root: "root".to_owned(),
                turn_in: Some("01_UrdaMB_01".to_owned()),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![crate::objectives::TaskRow {
                task_id: "root".to_owned(),
                kind: "ConsecutiveTaskContainer".to_owned(),
                ..crate::objectives::TaskRow::default()
            }]),
        );
        let quest = book.quest_by_crc(SKINNING_KNIFE).expect("quest");
        assert_eq!(quest.turn_in.as_deref(), Some("01_UrdaMB_01"));
        assert!(book.quest_by_crc(0).is_none());
    }

    #[test]
    fn prefab_bodies_become_states_and_bad_ones_are_left_out() {
        let text = format!(
            r#"[{{"vitals_id":{SAILOR},"vitals_name":null,
                "asset":"b7e33b294bcf57b8a476abdc3a31fae7","sub_id":2,
                "alc_component":5,"vitals_component":9,
                "first_members":[{{"component":6,"class":12,"body":"010104"}},
                                 {{"component":3,"class":1528,"body":"01"}}],
                "death_members":[{{"component":20,"class":3139,"body":"010201"}}],
                "seen":1}}]"#
        );
        let prefabs = MobPrefabs::parse(&text).expect("table");
        let (looks, skipped) = MobLooks::of(&prefabs);
        assert_eq!(skipped, 1, "a cut damage receiver body");
        let sailor = looks.look(SAILOR, None).expect("sailor");
        assert_eq!(sailor.asset.sub_id, 2);
        assert_eq!(sailor.first.len(), 1);
        assert_eq!(sailor.first[0].component, 6);
        assert_eq!(sailor.death.len(), 1);
    }

    #[test]
    fn a_mob_with_its_own_asset_gets_its_own_look() {
        // Retail: the door legionnaire (179393) and the signifier (202592) share their vitals id.
        const LEGIONNAIRE: u32 = 3_705_015_359;
        const DOOR: [u8; ASSET_ID_LEN] =
            0xc05f_c957_8487_5559_afe8_74a7_8f95_fb64_u128.to_be_bytes();
        const SIGNIFIER: [u8; ASSET_ID_LEN] =
            0x87a3_35e7_6b86_50d5_a465_fe08_10bd_a5df_u128.to_be_bytes();
        let row = |asset: [u8; ASSET_ID_LEN], sub_id: u32, seen: u32| {
            let asset: String = asset.iter().map(|byte| format!("{byte:02x}")).collect();
            format!(
                r#"{{"vitals_id":{LEGIONNAIRE},"vitals_name":null,"asset":"{asset}",
                    "sub_id":{sub_id},"alc_component":5,"vitals_component":9,
                    "first_members":[],"death_members":[],"seen":{seen}}}"#
            )
        };
        let text = format!("[{},{}]", row(DOOR, 1, 2), row(SIGNIFIER, 2, 3));
        let (looks, _) = MobLooks::of(&MobPrefabs::parse(&text).expect("table"));
        let sub_id = |asset| looks.look(LEGIONNAIRE, asset).map(|look| look.asset.sub_id);
        assert_eq!(sub_id(Some(DOOR)), Some(1));
        assert_eq!(sub_id(Some(SIGNIFIER)), Some(2));
        assert_eq!(sub_id(None), Some(2), "the most seen look without an asset");
        assert_eq!(
            sub_id(Some([0; ASSET_ID_LEN])),
            Some(2),
            "and for an asset not in the table"
        );
    }

    #[test]
    fn a_mob_without_a_prefab_shows_its_spawners_slice_else_its_base_types_look() {
        // Retail cards of `barbary_lion.dynamicslice` came with `Barbary_Lion_62`; the table has
        // no `Barbary_Lion_61`, whose spawner spawns that slice. Made-up ids for the rest.
        let crc = nw_formats::objectstream::lowercase_crc32;
        let (lion_62, lion_61) = (crc("barbary_lion_62"), crc("barbary_lion_61"));
        let (base, variant, stranger) = (crc("test_wolf_40"), crc("test_wolf_48"), crc("ghost_9"));
        const LION: [u8; ASSET_ID_LEN] = [0x0b; ASSET_ID_LEN];
        const WOLF: [u8; ASSET_ID_LEN] = [0x0c; ASSET_ID_LEN];
        let row = |vitals: u32, asset: [u8; ASSET_ID_LEN], sub_id: u32| {
            let asset: String = asset.iter().map(|byte| format!("{byte:02x}")).collect();
            format!(
                r#"{{"vitals_id":{vitals},"vitals_name":null,"asset":"{asset}",
                    "sub_id":{sub_id},"alc_component":5,"vitals_component":9,
                    "first_members":[],"death_members":[],"seen":1}}"#
            )
        };
        let text = format!("[{},{}]", row(lion_62, LION, 2), row(base, WOLF, 3));
        let (looks, _) = MobLooks::of(&MobPrefabs::parse(&text).expect("table"));
        assert!(looks.look(lion_61, None).is_none(), "no prefab of its own");
        let looks = looks
            .with_spawned_slices([(lion_61, LION), (stranger, [0; ASSET_ID_LEN])])
            .with_variants([(variant, base), (lion_61, lion_62)]);
        let asset = |vitals| looks.look(vitals, None).map(|look| look.asset.id);
        assert_eq!(asset(lion_61), Some(LION), "its spawners' slice");
        assert_eq!(asset(variant), Some(WOLF), "its base type's look");
        assert_eq!(asset(stranger), None, "a slice without a prefab");
        assert_eq!(asset(lion_62), Some(LION), "its own");
        let mut borrowed: Vec<_> = looks.spawned_assets().collect();
        borrowed.sort_unstable();
        let mut want = vec![(lion_61, LION), (variant, WOLF)];
        want.sort_unstable();
        assert_eq!(borrowed, want);
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! The world state of `sim` (M4 spec sections 3.1, 7.3; M5 spec sections 3.3, 3.4, 7), in a
//! `bevy_ecs` world, with no I/O: the caller passes times in and sends what a tick returns.
//!
//! Every tick, each player gets replication bundles on channel 1, unreliable, as in the captures:
//! the player's own state first, then the nearest players, mobs and ghosts inside the interest
//! radius, at most [`MAX_BUNDLE_MEMBERS`] members' bytes per bundle. Other players go by priority
//! ([`replica`]): near or fighting ones every tick, far ones less often, each state with its full
//! position, so a lost datagram costs one state. How the retail service removes an entity from a
//! client is Unknown, so a player who leaves the radius is simply not in the next bundles.
//!
//! With a cell table, a tick also starts the handoff of each player that is past the margin into
//! another sim's cells (the player is frozen until the answer), and lists the players near each
//! other sim's cells as ghosts for that sim.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use bevy_ecs::change_detection::Mut;
use bevy_ecs::component::Component;
use bevy_ecs::entity::Entity;
use bevy_ecs::query::Has;
use bevy_ecs::world::World;
use nw_bus::{
    AccountBalances, Admit, BusId, CarriedItem, CellTable, ConnectionRef, Ghost, GhostName,
    HandoffMotion, HandoffOffer, ItemPlace, ListVersions, MOB_STATES, MissionTake, MobGhost,
    OwnStream, PlayerGhost, PlayerInventory, PlayerProgression, PlayerQuests, Point, QuestRun,
    ScriptLogLine, SimSlot, SnapMob, SnapPlayer,
};
use nw_common::logging::PLAY_TARGET;
use nw_content::equip_load::EquipLoads;
use nw_content::mutations::MutationCatalog;
use nw_content::recipe_cooldowns::{CooldownCount, RecipeCooldownCounts};
use nw_content::resets::{ResetClock, ResetCycle};
use nw_content::shop::ShopCatalog;
use nw_formats::mannequin_motion::Traversal;
use nw_messages::client_input::{
    ADD_TO_JOURNAL_KIND, CRAFTING_STATION_KIND, GATHER_KIND, LOOT_KIND, LORE_KIND,
    PLAY_CINEMATIC_VIDEO_KIND, PLAY_INTERACTION_ANIMATION_KIND, REVIVE_PLAYER_KIND, TALK_KIND,
    TOWN_BOARD_KIND, TRIGGER_KIND, WAR_BOARD_KIND, WATER_GATHER_KIND,
};
use nw_messages::entity_ids::IdHolder;
use nw_messages::items::{FIRST_VERSION, FullList};
use nw_messages::paperdoll::slot::QUICK_SLOT_1;
use nw_messages::{
    ABILITY_COMPONENT, ATTRIBUTE_COMPONENT, Adopted, BundleGroup, BundleMember, ClientFacetMsg,
    ClientInputMsg, ConsumableCooldown, CooldownChange, CooldownMap, CooldownsState, CurrencyState,
    DisableCollisionMsg, GatheringInterruptedMsg, Hands, HealthChange, InputRecord,
    InteractionEndedMsg, InteractionRequest, InteractionValidatedMsg, LOGIN_CLIENT_CONTEXT,
    LevelSpec, LookDir, LookupRequest, MeleeHitMsg, MemberState, MessageError, OwnMigration,
    PlayerIdentity, PlayerLook, PlayerSeenByAiMsg, PlayerStates, ProgressionState, RemoteMoveFlags,
    SelectedAsTargetMsg, ServerMessage, ShownItem, TUTORIAL_LEVEL, TargetMsg, TeleportStep,
    TimeSynchMsg, UnselectedAsTargetMsg, VitalsData, WorldPosition, facet_entity,
    put_looking_through_loadout, put_member, teleport_and_migration_id,
};
use nw_messages::{SyncExecuteEntitiesMsg, TriggerAddress};
use nw_sim_core::cage_runner::CageRunner;
use nw_sim_core::equip_load::EQUIP_LOAD_SLOTS;
use nw_sim_core::{
    AmongCharacters, CellBounds, CellGrid, CellOwners, Dice, Footing, Ground, GroundCheck, Health,
    Interest, LevelGround, MobState, Motion, MotionState, MoveLimits, MoveRefusal, Position, Seen,
    SpatialGrid, StartBeach, TrackedBody, at_tutorial_exit,
};
use nw_world::collision_index::CollisionIndex;
use thiserror::Error;
use uuid::Uuid;

mod abilities;
mod ability_instances;
mod admin;
mod afflictions;
mod afk;
mod anti_cheat;
mod arena_match;
mod asset_script;
mod attack;
mod barber;
mod boss_phases;
mod boss_plan;
mod boss_scripts;
mod cage;
mod camp_raids;
mod camps;
mod capture_the_flag;
mod catacombs;
mod charms;
mod claim_entities;
mod combat_status;
mod community_goals;
mod company_looks;
mod control_points;
mod conversation;
mod crafting;
pub(crate) mod day_night;
mod duel;
mod dungeon_entrances;
pub(crate) mod dungeon_respawns;
mod dungeon_script;
pub mod economy;
mod effect_areas;
mod encounter;
mod encounter_roots;
mod events;
mod expedition_mode;
mod expedition_scripts;
mod facing;
mod faction;
mod faction_board;
mod fall_damage;
mod fishing;
mod game_event_log;
mod game_mode;
mod game_mode_entity;
mod gates;
mod gathering;
mod gear;
mod gm_chat;
mod gm_client;
mod governance;
mod health_floors;
mod hit_reaction;
mod hit_shape;
mod housing_states;
mod influence;
mod input_throttle;
pub(crate) mod instances;
mod invasions;
mod invites;
mod item_calls;
mod kill_rewards;
pub(crate) mod land_claims;
mod level_assets;
mod level_boards;
mod level_doors;
mod level_flow;
mod linked_bosses;
mod live_stats;
pub mod locked_doors;
mod loot_bag;
mod members;
mod meta_achievements;
mod missions;
mod mob_copies;
mod mob_shot;
mod mob_timeline;
mod mob_trail;
mod mount;
mod music;
mod mutations;
mod notifications;
mod outpost_rush;
mod outpost_rush_boss;
mod outpost_rush_doors;
mod outpost_rush_events;
mod outpost_rush_structures;
mod outpost_rush_summons;
mod own_floor;
mod passives;
mod points;
mod progression;
mod projectile;
mod puzzles;
mod quest_cooldowns;
mod quest_credit;
mod quest_objects;
mod quest_tracker;
mod quest_walk;
mod queue;
mod quick_course;
mod raids;
mod remote_now;
mod repair;
mod replica;
mod report_proof;
mod rested;
mod revive;
mod rolled_loot;
mod run_plan;
mod salvage;
mod schedule_gate;
mod scripts;
mod seasonal_spawns;
mod seasons;
mod shot_entity;
mod siege_areas;
mod siege_structures;
mod slayer;
mod slots;
pub mod social;
mod social_bus;
mod social_states;
mod soul_trials;
mod spell_areas;
mod staff;
mod stamina;
mod statics;
mod status_effects;
mod storage_search;
pub(crate) mod store_purchase;
mod supply_generators;
mod swing_hits;
mod title_choice;
mod town_projects;
mod town_props;
mod town_stations;
mod trade_plan;
mod tradeskill;
mod trading_post_cards;
pub mod transmog;
mod travel;
mod turrets;
mod walked_floor;
mod wallet;
mod war_fight;
mod wars;
#[cfg(test)]
mod world_event_doors;
pub(crate) mod world_map;

use asset_script::Step;
use combat_status::CombatTimer;
use encounter::{BAG_PREFIX, Order, Shove, Tutorial};
pub(crate) use gathering::DepletedNode;
use gathering::{GATHERABLE_ENTITY_BASE, KeptGathers, Nodes, OpenGather};
use gear::{Gear, HandMove, ItemReason, unix_ns};
use level_assets::{ASSET_ENTITY_BASE, AssetViews, asset_gde_ref, spell_gde_ref};
use level_flow::{AchievementRules, LevelFlow};
use members::{
    CARD_REFRESH_BUNDLES, EntityKind, MobCard, OwnCard, OwnClock, OwnPlaces, OwnTeleport, OwnTick,
    StateNumber, bundles, card_of, log_mob_group, log_mob_health, log_player_card,
    log_player_state, mob_group, own_group, own_state_counter, remote_group,
};
pub use members::{OWN_STATE_LEAD_FREE, OWN_STATE_LEAD_RETAIL};
use mob_timeline::{Animations, MobPose, MobTimelines, TreeEntry, TreePose, animations_of};
use quest_tracker::{JournalRecord, QuestTracker, instance_of};
pub use quest_walk::QuestGuide;
pub(crate) use quest_walk::{Outcome, QuestWalk};
use replica::{RemoteCandidate, Replica, ReplicaSource};
use slots::Slots;
use stamina::Stamina;
use statics::{
    GatherCounters, STATIC_ENTITY_BASE, StaticViews, bag_emptied, bag_loot, chest_gather_ended,
    chest_gather_started, facet_of, interactor_target,
};

pub use attack::{
    AttackKeys, Blow, ChargePlay, INPUT_RECORD_MS, KeyAttack, KeyFire, homing_body_among,
    names_answered_charge, record_share, start_attack_motion,
};
pub use gathering::GATHER_REACH_M;
pub use gm_chat::{GmChat, answer_lines};
pub use mount::MountDash;
pub use war_fight::CAPTURE_RADIUS_M as WAR_CAPTURE_RADIUS_M;

use attack::{PendingMobSwing, PlayerSwing, Vitals};

use crate::combat::{AttackOutcome, AttackRefusal, CombatSettings};
use crate::login::{SessionIds, WorldIds, level_change_messages, login_level_info, login_messages};
use crate::mob_ai::SpawnAi;
use crate::mobs::{MobAttackIntent, MobChanges, Mobs};
use crate::objectives::{Effect, Event, Facts, ObjectiveRun, TaskProgress};
use crate::player_content::{
    MobLooks, PlayerContent, QuestDef, QuestObjects, TUTORIAL_OBJECTIVE, TUTORIAL_SWORD,
};
use crate::stats::StatEvent;
use crate::tail_trace::{
    BundleEntity, BundlePart, EntityClock, InputPart, JoinSite, PartClock, PlayGroup, input_part,
};
use nw_content::creature_animations::CreatureAnimations;
use nw_content::ftue_entities::{self, FACET_LEN, FtueLevel};
use nw_content::mob_prefabs::{ASSET_ID_LEN, PrefabPlace};
use nw_content::progression::Progression;
use nw_content::store::EntitlementIndexes;
use nw_messages::FRAG_TAGS_LEN;
use nw_messages::raw_id_of_entity;
use nw_protocol::store_api::StoreTable;

/// Degrees in a full turn.
const FULL_TURN_DEG: f32 = 360.0;

/// How far a player's input clock may fall behind the sim's clock, ms (our choice, near retail's
/// stamp age: in the 2026-11-18 timing study of 398 ledgers retail stamped another player's
/// states 4 to 28 ms before it first sent them).
const MAX_INPUT_CLOCK_LAG_MS: u64 = 100;
/// The share of its lag behind a record's arrival that a player's input clock closes at each
/// record: one part in this many (our choice, Inferred: it closes a lag to a third in about 9
/// records, 0.3 s at 30 Hz, and moves a stamp 1 to 3 ms for the 10 to 20 ms arrival jitter of
/// the live 2026-11-19c records). Without it a clock that fell behind stayed behind: the frame
/// times, in whole ms, of some clients count fewer ms than the server's clock (live 2026-11-19e,
/// player 185: its stamps fell from 13 to 70 ms before its states went out over 20:39:23 to
/// 20:39:27 UTC, about 14 ms a second, then stayed 65 to 115 ms before them on the
/// [`MAX_INPUT_CLOCK_LAG_MS`] floor; 19c player 184 the same from 17:36:26; Inferred cause: a
/// 1/30 s frame time rounds to 33 ms, 1 % short, and the client's frame times may run slow).
/// The viewer's client saw stamp ages of -136/-107/-13 ms, p10/50/90, where retail's were
/// -36/-23/-12 ms, and set its delay for the player to 154 ms at the median, retail 71 ms.
const INPUT_CLOCK_CATCH_UP_RECORDS: u64 = 8;
/// Milliseconds per second, for the input clock.
const INPUT_CLOCK_MS_PER_S: f32 = 1_000.0;

/// The client's time of its next input record on the sim's clock: the time of the record before
/// (`clock`) plus the record's frame time (`frame_s`) and a share of its lag behind `now_ms`
/// ([`INPUT_CLOCK_CATCH_UP_RECORDS`]), at most `now_ms` and at least [`MAX_INPUT_CLOCK_LAG_MS`]
/// before it; `now_ms` for the first record. Retail stamps a player's states by its client's
/// frame times (Observed, 2026-11-18 timing study: exactly 33.3 or 50.0 ms per state number);
/// ours stamped the server time each record came at, and when a controller's records came in
/// bursts its states carried stamps up to 1,132 ms old, then jumped (live 2026-11-18: other
/// players saw it late and jerky).
fn input_clock_after(clock: Option<u64>, frame_s: f32, now_ms: u64) -> u64 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a frame time of a fraction of a second"
    )]
    let frame_ms = (frame_s.max(0.0) * INPUT_CLOCK_MS_PER_S).round() as u64;
    clock.map_or(now_ms, |clock| {
        let stepped = clock + frame_ms;
        let catch_up = now_ms.saturating_sub(stepped) / INPUT_CLOCK_CATCH_UP_RECORDS;
        (stepped + catch_up)
            .min(now_ms)
            .max(now_ms.saturating_sub(MAX_INPUT_CLOCK_LAG_MS))
    })
}

/// How far a body goes from the place its client last got before it counts as moved, m.
const STOP_SYNC_MOVED_M: f32 = 0.05;
/// The input records a body stands at one place before it is at rest.
const STOP_SYNC_REST_RECORDS: u8 = 3;

/// When the server gives a client its body's place again: once each time the body comes to rest
/// after it moved. Own rule (the rollback of a server that alone places the body, for a client
/// that does not correct itself): the body's own motion decides, nothing the client says about
/// its place.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct StopSync {
    /// The place the client last got, once the body stood somewhere.
    synced_at: Option<Position>,
    /// The body's place in the record before.
    last: Option<Position>,
    /// The records the body stood at `last`.
    still_records: u8,
}

impl StopSync {
    /// The body is at `at` after one more input record. `true` once when it has come to rest
    /// away from the place its client last got.
    fn came_to_rest(&mut self, at: Position) -> bool {
        let same = |a: Position, b: Position| a.distance(b) < STOP_SYNC_MOVED_M;
        if self.last.is_some_and(|last| last.distance(at) == 0.0) {
            self.still_records = self.still_records.saturating_add(1);
        } else {
            self.still_records = 0;
        }
        self.last = Some(at);
        let Some(synced_at) = self.synced_at else {
            self.synced_at = Some(at);
            return false;
        };
        if self.still_records == STOP_SYNC_REST_RECORDS && !same(synced_at, at) {
            self.synced_at = Some(at);
            return true;
        }
        false
    }
}

/// The longest frame time an input record may move the body by, s: the client's frame while the
/// server throttles its input to 20 Hz (Observed: 0.0333 s in every unthrottled retail record,
/// 0.05 s in every throttled one).
const MAX_INPUT_FRAME_S: f32 = 0.05;
/// The actions of the player's block list that hold the block (`playeractions_block.actionlist`,
/// build 25810808): `Block_UpperBody` raises it at the block input, `Block_Continue_UpperBody`
/// holds it on. While one runs, the right-click is a block and the body takes the block pace
/// ([`nw_sim_core::Character::set_blocks_not_aims`]).
const BLOCK_ACTIONS: [&str; 2] = ["Block_UpperBody", "Block_Continue_UpperBody"];
/// The unstuck's kneel (`playeractions_cheat.actionlist`): the move keys do not move the body
/// while it runs. Retail (capture `unstuck`, own ledger): the player held the four move keys from
/// 2.8 s to 8.5 s after the request, the body moved 0.3 m, and the move came at 10.09 s; no
/// retail capture has an unstuck cancel. The grid's `Traversal` to `Nav` rule waits for a
/// `CanTransition` marker, which the kneel's fragment lacks.
const KNEEL_ACTION: &str = "Unstuck_Teleport";
/// The player actions that jump the body on the jump key (build 25810808): the plain jumps of
/// `playeractions_traversal.actionlist` and the horse's of `playeractions_mount.actionlist`
/// (`mount_jump`). The body jumps only while one of them runs: their gates (`IfCanNav`,
/// `IfCanDodge`, `JumpDelayTimer`, the grid) hold the press. Live 2026-12-18 02:29:19 UTC
/// (patched client trace, records 1331 to 1358): a jump pressed in an exhausted sprint up some
/// steps started no `Jump` in the client or in ours, ours lifted the body by the key alone, rose
/// up to 0.46 m over the client's place, started its fall a record early and landed two records
/// after the client.
const JUMP_ACTIONS: [&str; 4] = ["Jump", "Jump_Diagonal", "Standing_Jump", "MountJump"];
/// The player action that plays `Idle` on the base layer (`playeractions_*.actionlist`). Live
/// replay `test-20261208c`: it ran in 2,928 of the 2,929 records whose base layer played `Idle`
/// and in none of the others.
const IDLE_ACTION: &str = "Idle";
/// The traversal actions of `playeractions_traversal.actionlist` that climb the body, and their
/// types. `StepUp_Automatic` (the step-up of a walk, with no jump key and a top up to 0.65 m) has
/// the activities of `StepUp`: `ClearMotion`, `AnimationDrivenMotion` with `RotationMultiplier` 0
/// and `TraversalFixUp` `FixupZ`. Observed (live 2026-12-11, client trace records 59115 to 59124):
/// the client climbed in it along its yaw by the `StepUp_Low` root, 0.2 m up, the side key held;
/// ours played the same fragment but walked the body by the keys and did not rise.
const TRAVERSAL_ACTIONS: [(&str, Traversal); 4] = [
    ("Vault", Traversal::Vault),
    ("Mantle", Traversal::Mantle),
    ("StepUp", Traversal::StepUp),
    ("StepUp_Automatic", Traversal::StepUp),
];

/// The weapon in a player's hand as one record of its moves reads it: whether it is out (the attack key changes that from its own record on, before the hand
/// does; the player's actions change the hand itself: [`Gear::take_hands`]).
#[derive(Debug, Clone, Copy)]
struct HandWeapon {
    /// The weapon is out.
    drawn: bool,
}

impl HandWeapon {
    /// The weapon in the hand of `gear` ([`Gear::main_weapon`]): out while an option is drawn
    /// and no sheathe of deep water plays ([`Gear::sheathes`]); `None` with no weapon or no row
    /// of it in `combat`.
    fn of(combat: &nw_content::combat::CombatData, gear: &Gear) -> Option<Self> {
        let (item, _) = gear.main_weapon()?;
        combat.weapon_of_item(item)?;
        Some(Self {
            drawn: gear.drawn().is_some() && !gear.sheathes(),
        })
    }
}
/// How much faster than the server's clock a client's frame times may run and still be paid in
/// full (own rule: a client's 30 Hz input came at 28.1 to 30.2 records a second, live
/// 2026-12-01).
const INPUT_TIME_MARGIN: f32 = 0.05;
/// The most unused server time kept for a player's input, s (own rule: the records of a network
/// delay of a second all count).
const INPUT_TIME_KEPT_S: f32 = 1.0;
/// A frame this much past the time left is still paid, s (float sums).
const INPUT_TIME_SLACK_S: f32 = 0.005;
const MS_PER_S_F32: f32 = 1_000.0;

/// The server time a player's input records had to move its body by: the measure of a client
/// whose frame times run ahead of the server's clock. Each record pays its frame time from the
/// server time that passed since the records before it; time not used is kept up to
/// [`INPUT_TIME_KEPT_S`], so the records that come together after a network delay all count.
/// Own rule (the client's time fields are the client's word). No record is refused here: a
/// record past the time counts for the anti-cheat score ([`anti_cheat::Suspect::ClockAhead`]),
/// except the records of the player's first input on this sim (those the client made before it
/// came: retail's first input of a capture held up to 1.7 s of them).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct InputTime {
    /// The time left, s.
    left_s: f32,
    /// The server time of the last record, ms.
    at_ms: Option<u64>,
}

impl InputTime {
    /// A record of frame time `frame_s` comes at server time `now_ms`; at most `most_s` of time
    /// is kept. `false` when its frame is past the server time that passed.
    fn spend(&mut self, frame_s: f32, now_ms: u64, most_s: f32) -> bool {
        // The time between two inputs: seconds at most.
        #[allow(
            clippy::cast_precision_loss,
            reason = "milliseconds between two inputs"
        )]
        let passed_s = self.at_ms.map_or(most_s, |at_ms| {
            now_ms.saturating_sub(at_ms) as f32 / MS_PER_S_F32 * (1.0 + INPUT_TIME_MARGIN)
        });
        self.at_ms = Some(now_ms);
        self.left_s = (self.left_s + passed_s).min(most_s);
        if frame_s > self.left_s + INPUT_TIME_SLACK_S {
            return false;
        }
        self.left_s = (self.left_s - frame_s).max(0.0);
        true
    }
}

/// Carrier channel of the login messages and the time messages.
pub const MESSAGE_CHANNEL: u8 = 0;
/// Carrier channel of the replication bundles.
pub const REPLICATION_CHANNEL: u8 = 1;

/// First replication-bundle sequence of a fresh login. The real client drops a bundle whose
/// sequence is not greater than its `m_lastUnreliableReplicationSeq`, which is already 1 right
/// after `LevelInfoChanged`, so a login that started its sequence at 0 had its first bundles
/// rejected and never spawned. A fresh login starts above that mark; a handed-off player keeps
/// its own running sequence (see [`SimWorld::take`]).
const FIRST_LOGIN_BUNDLE_SEQUENCE: u64 = 2;

/// Thousandths per unit of a saved mana or stamina ([`nw_bus::VitalsAtSave`]).
const VITALS_MILLI_PER_UNIT: f32 = 1_000.0;

/// `value` (mana or stamina, at least 0 and at most some hundreds) in thousandths.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "mana and stamina are at least 0 and at most some hundreds"
)]
fn to_milli(value: f32) -> u32 {
    (value.max(0.0) * VITALS_MILLI_PER_UNIT).round() as u32
}

/// A saved mana or stamina in thousandths, as its value.
#[allow(
    clippy::cast_precision_loss,
    reason = "mana and stamina are at most some hundreds"
)]
fn from_milli(milli: u32) -> f32 {
    milli as f32 / VITALS_MILLI_PER_UNIT
}

/// Wait after a fresh login before the one-time own spawn card goes out. The card is sent once
/// before the client spawns (see [`Neighbourhood`]); a card sent on the login tick reaches the
/// client before it has applied `LevelInfoChanged` (channel 0), so the client drops it as a
/// bundle "for a previous ClientContext", never loads the level, and never moves to spawn.
pub(crate) const OWN_CARD_DELAY_MS: u64 = 1_000;
/// The age of the last move of a player that enters this level from another ([`SimWorld::take`]):
/// it arrives now.
const ARRIVAL_MOVE_AGE_MS: u64 = 0;
/// Time between two sends of the own spawn card bundle while the client loads its level.
/// Retail resends its first bundle about every 350 ms until the client answers with its
/// first time sync request (Soul Survivor capture, 2026-09-27: bundle 1 at 0, 348 and
/// 697 ms, the stream from 797 ms). One send is not enough: the client drops every bundle
/// that reaches it while its level context is down (live 2026-09-22, the beach switch).
const OWN_CARD_RESEND_MS: u64 = 350;
/// The longest pause between two inputs that repeat one interaction request: after the client's
/// cancel, a longer one starts a new press of it (Observed: retail `Hive_Dye` repeats every 50 ms, then the second water
/// gather's requests came 0.5 s after the first's with the same interaction id; live clients
/// repeat every 30 to 40 ms; the value between them is Inferred).
const INTERACTION_REPEAT_GAP_MS: u64 = 250;

/// The last interaction request of a player: the client repeats it in each input until
/// it ends the interaction, and retail answers each one once (retail 2026-09-18: one 3743 for a
/// talk the client held 20 s; ours answered all 667 inputs). One interaction id can carry two
/// kinds: an inn's open (70) and its check in (18) (retail `12a_msq_02_inntutorial`, 110.8 s and
/// 112.5 s). The same request is a new press only after the client's cancel of it and a pause
/// of more than [`INTERACTION_REPEAT_GAP_MS`] (retail `Hive_Dye`: a second water gather on the
/// same id came 0.5 s after the first's cancel; the client repeated for 100 ms after that cancel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LastInteraction {
    /// Its (kind, interaction id).
    asked: (u8, u64),
    /// When the client last asked, ms.
    at_ms: u64,
    /// Whether the client cancelled it, its inputs stopped asking for it
    /// ([`SimWorld::interaction_over`]), or a door pass ended it, since.
    cancelled: bool,
}

impl LastInteraction {
    /// Whether request `asked` at `now_ms` repeats this one.
    fn repeats(&self, asked: (u8, u64), now_ms: u64) -> bool {
        self.asked == asked
            && !(self.cancelled && now_ms.saturating_sub(self.at_ms) > INTERACTION_REPEAT_GAP_MS)
    }
}
/// Time after the client's time-sync (InGame) before other entities go out.
/// Retail starts the stream about 797 ms after the first own bundle; dumping
/// every nearby first-card in the same tick as InGame failed the live client's
/// StateReplication (Game.log 2026-09-24, `stateSequence` 4585).
const OTHER_ENTITY_SETTLE_MS: u64 = 800;
/// Sentinel: the time-sync just ended the spawn hold; the next bundle starts
/// the settle clock.
const OTHER_ENTITY_SETTLE_PENDING: u64 = u64::MAX;
/// How long a mob stands from the start of its alert before it moves (retail sailors: 2.0 s from
/// sailor 1's `Alert_Turn` at 73978 to its run at 76014; 2.8-3.1 s for sailors 2 and 3).
const ALERT_STAND_MS: u64 = 2_000;
/// How long a player who asked to leave the tutorial (502) stays: its last states (the quest's
/// end, the lore, the potions) go out before the handoff (retail: 3951 at 653944, the bundles to
/// 654011, the empty 6310 at 654271, 361 ms after the 502).
const LEAVE_DELAY_MS: u64 = 361;
/// How long after the empty phasing of a leave the handoff starts (retail 6310 at 654271 ms, the
/// open world's level change at 654344 ms).
const PHASING_BEFORE_HANDOFF_MS: u64 = 73;

/// How long a row of refused moves may run before the server moves the player back to the last
/// good position. A refused move leaves the client where it was — but it never sees that, because
/// it only applies the teleport-numbered own state (own-player-position note). Without this
/// move-back the client keeps walking on its own while the server keeps the stale position:
/// later moves miss the distance check too, and area tasks never see the player (live run of
/// 2026-09-14). The honest case — one unlucky refused move — resynchronises on the next input.
const REFUSED_RESYNC_MS: u64 = 1_000;
/// How long the client camera still glides back after the inventory closes, while its view is
/// not yet the player's look (retail 2026-09-18: 663 ms, 870114 to 870777).
const LOADOUT_CAMERA_SETTLE_MS: u64 = 700;

/// How a body the server puts somewhere lands there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// It stands at the place (the last good place of a player whose moves were refused).
    Stand,
    /// It falls from the place to the floor it finds (a teleport, a respawn, a script's move:
    /// retail's move into the tutorial sea put the player 7.6 m above the water, and it fell).
    Drop,
}

/// How far under the terrain a body estimate may be and still count as standing on it (our
/// choice: the terrain samples are about 0.06 m apart in height; the camera estimate is good to
/// about 0.1 m, retail median).
const GROUNDED_SLACK_M: f32 = 0.5;

/// Debug bisection knob (env `NW_RELIABLE_BUNDLES`): send the replication bundles reliably on
/// channel 1 instead of unreliably. Off by default; used to test a client that ignores our
/// unreliable channel-1 frames. The name is outside the `NW_SIM_` prefix on purpose, because the
/// sim config parser rejects unknown `NW_SIM_*` env vars. Read once.
fn reliable_bundles() -> bool {
    use std::sync::OnceLock;
    static RELIABLE: OnceLock<bool> = OnceLock::new();
    *RELIABLE.get_or_init(|| std::env::var_os("NW_RELIABLE_BUNDLES").is_some())
}

/// Debug bisection knob (env `NW_POSITIONS_ONLY`): put only the own player's group in the
/// bundles and omit every other entity, to test the local-player spawn with nothing else in the
/// bundles. Off by default. Read once.
fn positions_only() -> bool {
    use std::sync::OnceLock;
    static POSITIONS_ONLY: OnceLock<bool> = OnceLock::new();
    *POSITIONS_ONLY.get_or_init(|| std::env::var_os("NW_POSITIONS_ONLY").is_some())
}
/// Time between two `TimeSynchMsg` of one player (about 3 s in the captures).
pub const TIME_SYNCH_INTERVAL_MS: u64 = 3000;
/// Most members in one bundle. An unreliable carrier message must fit one datagram (it is never
/// chunked), and a member takes at most 18 bytes (a 5-byte entity number, a 1-byte class, a
/// 12-byte position), so 48 members leave room for the headers.
pub const MAX_BUNDLE_MEMBERS: usize = 48;

/// Settings of the world state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorldSettings {
    /// The world this sim serves: every player's home world on its card (3935 `homeWorldId`).
    pub world_id: Uuid,
    /// Players see each other inside this radius, in metres.
    pub interest_radius_m: f32,
    /// Most other players and ghosts in a player's bundles: the nearest.
    pub max_visible_players: usize,
    /// Most players in this world.
    pub max_players: u32,
    /// The movement limits.
    pub limits: MoveLimits,
    /// The edges of the level.
    pub bounds: CellBounds,
    /// How far into another sim's cells a player goes before its handoff starts.
    pub handoff_margin_m: f32,
    /// Wait after a refused or late handoff, and after a take, before the next handoff.
    pub handoff_retry_ms: u64,
    /// Ghosts not renewed for this long are dropped.
    pub ghost_ttl_ms: u64,
    /// Threads of the bundle step.
    pub tick_threads: usize,
    /// The level this sim runs. The tutorial is a set of private instances: it hands players
    /// on only at its exit, into the open world (new-player-start note).
    pub level: LevelSpec,
    /// Duration percentage of a normal logging/mining gather (100 = original server timing).
    pub logging_mining_duration_percent: u32,
    /// The height of the level's sea (`terrain.json` `oceanLevel`), in metres: a player near it
    /// swims.
    pub ocean_level_m: f32,
    /// Whether this sim has the instance role: it runs one expedition, raid or trial at a time
    /// ([`instances`]).
    pub instance_role: bool,
    /// Whether this sim runs the open world's encounters (the open map role on
    /// [`nw_world::dungeon_scripts::OPEN_WORLD_LEVEL`]).
    pub world_events: bool,
    /// Longest wait for the director's answer to an expedition request.
    pub instance_request_timeout_ms: u64,
    /// Most GM mobs one command spawns (`[admin] max_gm_spawn`).
    pub max_gm_spawn: u32,
    /// The queued modes whose queue is closed here (`closed_queues`).
    pub closed_queues: crate::config::ClosedQueues,
    /// Tutorial sims: the beach every new character goes to (`start_beach`); `None`: a random
    /// one.
    pub start_beach: Option<StartBeach>,
    /// How far the own state numbers of this world's players run ahead of their clients' input
    /// counters, records (`own_state_lead`; [`OWN_STATE_LEAD_RETAIL`] or
    /// [`OWN_STATE_LEAD_FREE`]). Each world holds its own: on 2026-12-14 one number for the
    /// whole process let a test that built a sim world from the config renumber the players of
    /// the other tests' worlds in the middle of their runs.
    pub own_state_lead: u16,
}

/// Players for each thread of the bundle step: one more thread for every this many players, at
/// most `tick_threads`. It caps no players. Observed (250-bot runs of 2026-12-10): a player's
/// bundle took about 76 us of thread time at 55 players in sight, and starting the tick threads
/// 12 to 25 us a tick.
pub const PLAYERS_PER_BUNDLE_THREAD: usize = 8;

/// What one input message of a player did ([`SimWorld::client_input`]).
#[derive(Debug)]
pub struct InputOutcome {
    /// The move's result and the place checked; `None` when no record was new.
    pub moved: Option<(Result<GroundCheck, MoveError>, Position)>,
    /// The attacks the message started, or why each was refused.
    pub attacks: Vec<Result<AttackOutcome, AttackRefusal>>,
}

/// Why a move did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MoveError {
    /// The connection has no player in the world.
    #[error("no player on this connection")]
    NotInWorld,
    /// The player waits for the answer to its handoff; its moves are ignored.
    #[error("the player is frozen for a handoff")]
    Frozen,
    /// The movement checks refused the move; the player keeps its last good position.
    #[error("move refused: {}", .0.reason())]
    Refused(MoveRefusal),
    /// The player is dead.
    #[error("the player is dead")]
    Dead,
    /// The server moves the player now (a pull or push); its client's moves wait.
    #[error("the server moves the player")]
    Pushed,
}

/// A move of the player that the server makes over time (a boss's pull or push).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Push {
    from: Position,
    to: Position,
    start_ms: u64,
    end_ms: u64,
    /// The player got to `to`: the next tick ends the push, after its last own state.
    arrived: bool,
}

/// Messages for one connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    /// The connection.
    pub connection: ConnectionRef,
    /// The carrier channel.
    pub channel: u8,
    /// Whether the carrier sends them reliably.
    pub reliable: bool,
    /// The envelopes.
    pub envelopes: Vec<Vec<u8>>,
}

/// A player who left, for the last save.
#[derive(Debug, Clone, PartialEq)]
pub struct Departure {
    /// The connection the player had.
    pub connection: ConnectionRef,
    /// The character.
    pub character: Uuid,
    /// Its account.
    pub account: Uuid,
    /// The last good position.
    pub position: Position,
    /// Server time of the last good move: a save of an older move never overwrites a newer one.
    pub moved_at_ms: u64,
    /// The quests to save; `None` when there is nothing to save (no change since the last save,
    /// or the tutorial).
    pub quests: Option<PlayerQuests>,
    /// The items to save; `None` when there is nothing to save (no change since the last save,
    /// or the tutorial, which always starts from the starter kit).
    pub items: Option<Vec<CarriedItem>>,
    /// The storage chests and loadouts, saved with the items: `Some` with them.
    pub inventory: Option<PlayerInventory>,
    /// The progression to save; `None` when there is nothing to save (no change since the last
    /// save, or the tutorial).
    pub progression: Option<PlayerProgression>,
    /// Whether the character is female: its worn armor shows the female appearances on the
    /// character select screen.
    pub female: bool,
}

/// A handoff that a tick started: the player is frozen until [`SimWorld::handoff_done`].
#[derive(Debug, Clone, PartialEq)]
pub struct HandoffStart {
    /// The sim that owns the player's cell.
    pub target: SimSlot,
    /// What the target needs.
    pub offer: HandoffOffer,
}

/// The end of a handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffEnd {
    /// The target took the player; it is gone from this world.
    Moved,
    /// The target refused or did not answer; the player stays and may move again.
    Kept,
    /// The player left during the handoff.
    Gone,
}

/// Time of each part of one tick, in seconds, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TickParts {
    /// Old ghosts, handoffs to start and the ghost lists for other sims.
    pub ghosts: f64,
    /// Mob minds, their swings and shots.
    pub mobs: f64,
    /// Everything players do: quests, effects, gathers, crafts, abilities, travel.
    pub gameplay: f64,
    /// The replicas of the players and the cards of the shown mobs, on one thread.
    pub cards: f64,
    /// The bundles of every player and the messages of the tick.
    pub bundles: f64,
}

impl TickParts {
    /// Label value of the ghost part.
    pub const GHOSTS: &'static str = "ghosts";
    /// Label value of the mob part.
    pub const MOBS: &'static str = "mobs";
    /// Label value of the gameplay part.
    pub const GAMEPLAY: &'static str = "gameplay";
    /// Label value of the card part.
    pub const CARDS: &'static str = "cards";
    /// Label value of the bundle part.
    pub const BUNDLES: &'static str = "bundles";

    /// Each part with its label value.
    #[must_use]
    pub fn labelled(&self) -> [(&'static str, f64); 5] {
        [
            (Self::GHOSTS, self.ghosts),
            (Self::MOBS, self.mobs),
            (Self::GAMEPLAY, self.gameplay),
            (Self::CARDS, self.cards),
            (Self::BUNDLES, self.bundles),
        ]
    }
}

/// What one tick sends.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TickOutput {
    /// Hit and death messages, then bundles and time messages.
    pub messages: Vec<Outgoing>,
    /// Handoffs to ask for.
    pub handoffs: Vec<HandoffStart>,
    /// Ghost lists for other sims; an empty list clears the receiver's last one.
    pub ghosts: Vec<(BusId, Vec<Ghost>)>,
    /// What the mobs' hits on players did this tick.
    pub mob_hits: Vec<AttackOutcome>,
    /// What the players' swings that landed this tick did.
    pub player_attacks: Vec<Result<AttackOutcome, AttackRefusal>>,
    /// Players who died since the last tick, to save at once (M6-A spec section 8).
    pub deaths: Vec<Departure>,
    /// Time of each part of the tick.
    pub parts: TickParts,
    /// Members put in this tick's bundles: each player's own member and every other entity.
    pub bundle_members: u64,
    /// The script run log lines of this tick.
    pub script_log: Vec<ScriptLogLine>,
}

/// The bundle messages of some players and the members they hold.
#[derive(Debug, Default)]
struct Bundled {
    outgoing: Vec<Outgoing>,
    members: u64,
    /// Time of the replicas and mob cards before the bundles, in seconds.
    cards_seconds: f64,
}

/// A refused world change.
#[derive(Debug, Error)]
pub enum WorldError {
    /// The connection is already in the world.
    #[error("connection {0:?} is already in the world")]
    AlreadyJoined(ConnectionRef),
    /// The position is not a finite point.
    #[error("position is not finite")]
    NotFinite,
    /// The character is already in the world on another connection.
    #[error("character {0} is already in the world")]
    CharacterInWorld(Uuid),
    /// The world has `max_players` players.
    #[error("the sim is full")]
    Full,
    /// No random bytes for the session ids.
    #[error("no random bytes: {0}")]
    Random(#[from] getrandom::Error),
    /// A message cannot be encoded.
    #[error(transparent)]
    Message(#[from] MessageError),
    /// An instance sim takes only the members of the instance it runs.
    #[error("character {0} is not a member of this sim's instance")]
    NotInInstance(Uuid),
}

/// A cell table that does not fit the level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TableError {
    /// Its grid is not the grid of this level, or its owner list has another length.
    #[error("the cell table does not fit the level")]
    WrongSize,
}

/// The ALC fields of a player frozen when its state moves on to its number
/// ([`SimWorld::step_state`]).
#[derive(Debug, Clone, PartialEq)]
struct StateSnapshot {
    place: Position,
    view: Option<LookDir>,
    facing: Option<f32>,
    sequence: Option<f32>,
    upper_sequence: [Option<f32>; nw_messages::UPPER_SLOTS],
    movement: (u64, u64),
    action: Option<nw_messages::SlayerState>,
    upper: Option<nw_messages::RemoteUpper>,
    posture: nw_messages::AlcPosture,
    flags: RemoteMoveFlags,
    stamina_segments: u8,
    movement_accuracy: f32,
}

impl Player {
    /// The body's place frozen at its last [`SimWorld::step_state`], if any.
    pub(super) const fn state_place(&self) -> Option<Position> {
        match &self.state_snapshot {
            Some(snapshot) => Some(snapshot.place),
            None => None,
        }
    }

    /// Whether its body stands on a floor for the floor bit of its states, its own and the
    /// others' (`dataBits` bit 4): not off the floor past a jump's first part
    /// ([`slayer::SlayerTrack::jump_holds_floor`]) or in a fall, and not swimming.
    fn stands_on_floor(&self) -> bool {
        self.slayer.jump_holds_floor() || (!self.tracked.is_lifted() && !self.tracked.is_swimming())
    }

    /// Snapshots the live ALC fields at `place` for the current `state_number`.
    fn snapshot_state(&self, place: Position) -> StateSnapshot {
        StateSnapshot {
            place,
            view: self.view,
            facing: self.facing.yaw,
            sequence: self.slayer.remote_sequence(),
            upper_sequence: self.slayer.remote_upper_seconds(),
            movement: self.slayer.card_movement(),
            action: self.slayer.remote_action(),
            upper: self.slayer.remote_upper(),
            posture: self.slayer.remote_posture(),
            flags: RemoteMoveFlags {
                grounded: self.stands_on_floor(),
                dodging: self.slayer.dodge_clears_flag(),
            },
            stamina_segments: self.stamina.segments(),
            movement_accuracy: self.slayer.remote_movement_accuracy(),
        }
    }
}

#[derive(Component)]
struct Player {
    connection: ConnectionRef,
    character: Uuid,
    name: String,
    /// The saved look, sent with the own spawn card.
    look: Option<PlayerLook>,
    /// The backstory of the archetype pick; it goes on with a handoff.
    backstory: Option<String>,
    /// The worn and carried items, sent with the own spawn card and after each change.
    gear: Option<Gear>,
    /// The items at the last gear change, to count the 7048 of the next one.
    item_changes: storage_search::ItemChanges,
    number: u64,
    bundles_sent: u64,
    /// The ticks that built its bundle: the steps of [`Self::remote_plan`] and of the mob card
    /// refresh, which the bundles sent between ticks ([`remote_now`]) do not move on.
    bundled_ticks: u64,
    last_time_synch_ms: u64,
    /// The client's time component and the day phase it has ([`day_night`]): from its time
    /// request (4248) at a login; from its number at a handoff, whose client asks no more and
    /// gets the phase at the next tick. `None` until then.
    day_phase: Option<(nw_messages::FacetHeader, Option<u32>)>,
    interest: Interest<u64>,
    /// The client's entity slots.
    slots: Slots,
    /// Whether the own spawn card went out from this sim.
    own_card_sent: bool,
    /// Earliest time the own spawn card may go out.
    own_card_due_ms: u64,
    /// The envelopes of the own spawn card bundle, kept so the same bundle can go out again
    /// until the client spawns ([`OWN_CARD_RESEND_MS`]); `None` before the card and after
    /// the spawn.
    own_card_bundle: Option<Vec<Vec<u8>>>,
    /// It came by a login ([`Arrival::login`]).
    login: bool,
    /// When the own spawn card bundle last went out.
    own_card_sent_ms: u64,
    /// When other entities may go out after the time-sync spawn ([`OTHER_ENTITY_SETTLE_MS`]).
    /// `None` until the client has spawned; `Some(0)` when this player was already in the
    /// world (a same-level handoff).
    others_due_ms: Option<u64>,
    /// The client-context id of the player's current level; every bundle carries it.
    client_context: u8,
    /// What the client and this server still say to each other in this level.
    flow: LevelFlow,
    /// When the player leaves the tutorial, once its client asked to (502).
    leave_at_ms: Option<u64>,
    /// When the empty phasing of the leave went out; the handoff waits for it.
    phasing_left_ms: Option<u64>,
    /// Whether the server moved the player: its next own state moves it ([`OwnTeleport`]).
    moved: bool,
    /// Its body as the server moves it from its client's keys ([`Self::move_from_input`]).
    tracked: TrackedBody,
    /// The counter of the newest input record its body moved by.
    input_counter: Option<u16>,
    /// The server time its input records may still move its body by ([`InputTime`]).
    input_time: InputTime,
    /// Its body moved since the server last gave its client the body's place ([`StopSync`]).
    stop_sync: StopSync,
    /// The client's time of that record on the sim's clock ([`input_clock_after`]).
    input_clock_ms: Option<u64>,
    /// The number of its ALC states from that counter ([`StateNumber`]).
    state_number: Option<StateNumber>,
    /// The ALC fields frozen when its state moved on to its number at the tick
    /// ([`SimWorld::step_state`]): the tick's state and its copy at the half tick ([`remote_now`])
    /// carry the same snapshot to viewers, so a newer input arriving in between never tears
    /// `sequence_s`, `posture`, `flags`, `facing`, `view`, `stamina`, or `place` away from
    /// `state_number`.
    state_snapshot: Option<StateSnapshot>,
    /// The view angles of its newest input: where other players see it look.
    view: Option<LookDir>,
    /// Where other players see it face: the camera yaw, a game pad's run direction, or the way
    /// its attack lunges ([`facing::Facing::after`]).
    facing: facing::Facing,
    /// The camera point of its newest input.
    camera: Option<Position>,
    /// The newest aim point its input carried (row 3), and when it came: where the client aims
    /// a targeted spell ([`abilities`]).
    aim: Option<(Position, u64)>,
    /// The view angles the newest own state carried back to its client.
    view_sent: Option<LookDir>,
    /// Its slayer state: the action its client started, then the server's follow-up, or its
    /// movement ([`slayer`]).
    slayer: slayer::SlayerTrack,
    /// Which other players it got in which bundle step ([`replica::RemotePlan`]).
    remote_plan: replica::RemotePlan,
    /// Its input throttle bit: what its own states sent and its client reported
    /// ([`input_throttle`]).
    throttle: input_throttle::OwnThrottle,
    /// The floor bit its own states sent ([`own_floor`]).
    own_floor: own_floor::OwnFloorBit,
    /// The client still auto-pins a new quest (2709). A mask of all zeros turns it off.
    auto_pin: bool,
    /// The chat mute and the jail that staff put on its account ([`staff`]).
    holds: nw_bus::StaffHolds,
    /// The player's PvP flag is on (after its countdown: [`faction`]); combat counts it.
    pvp_flagged: bool,
    /// Its faction holds the fort of the territory it is in: its character experience gains get
    /// [`nw_db::FORT_EXPERIENCE_BONUS_PERCENT`] more ([`control_points`]).
    fort_experience_bonus: bool,
    /// The share its territory standing experience points add to its character experience
    /// gains in the territory it is in ([`quest_objects`]).
    territory_experience_share: f64,
    /// Its affliction meters ([`afflictions`]).
    afflictions: afflictions::AfflictionMeters,
    /// The PvP flag on its way on ([`faction`]).
    pvp_wait: faction::PvpFlagWait,
    /// Its free-for-all flag ([`faction::FfaWatch`]).
    ffa: faction::FfaWatch,
    /// The own places its client has ([`own_group`]).
    own_places: OwnPlaces,
    /// The own state of the tick at this sim time (ms), which the half tick sends again
    /// unchanged ([`SimWorld::states_now`]).
    own_copy: Option<(u64, BundleGroup)>,
    /// The ground and water under its body after its newest moves ([`SimWorld::footing_of`]).
    footing: Footing,
    /// The footing its client has: the spawn state's, then what the own states carried.
    footing_sent: Footing,
    /// Where the player faces after the server's move, when the move says so.
    move_facing: Option<f32>,
    /// The server moves the player now: its own states carry the place.
    push: Option<Push>,
    /// The next state of a server move still to send.
    teleport_step: Option<TeleportStep>,
    /// Server time of the first refused move in the current row; `None` after a good move.
    /// A row of [`REFUSED_RESYNC_MS`] sets `moved`, so the client returns to the last good
    /// position it could not otherwise see.
    refused_since_ms: Option<u64>,
    /// The last accepted position on or above the terrain: where a move-back goes. An accepted
    /// body estimate can be under the terrain within the ground tolerance, and a move-back there
    /// put the player under the world (live 2026-09-18: 12 move-backs to 1.8 m under the beach).
    last_grounded: Option<Position>,
    /// Until this server time the client camera is the inventory's: open, or still gliding
    /// back. Its records still move the body by their keys; its view, facing and camera point
    /// are not the player's.
    camera_held_until_ms: Option<u64>,
    /// Its inventory is open (`lookingThroughLoadout` of its 3935 state), as its client said in
    /// its newest 3970.
    looking_through_loadout: bool,
    /// The change of [`Player::looking_through_loadout`] is not sent yet
    /// ([`put_looking_through_loadout`]).
    loadout_change_due: bool,
    /// Its team in its game mode, the `lastTeamIndex` of its last game mode participant state
    /// ([`game_mode_entity`]): other players see it too.
    last_team: Option<u8>,
    /// Server time of the first own state, the start of the own clock.
    own_spawned_ms: Option<u64>,
    /// Moves of the player by the server so far.
    teleports: u8,
    /// Sim changes of the player since its first own state.
    migrations: u8,
    /// The quest tracker of its tutorial or active quest.
    quest: Option<QuestTracker>,
    /// The objectives it finished.
    done_quests: Vec<String>,
    /// The end of the cooldown of each finished repeatable objective whose schedule is a reset
    /// point, Unix ms ([`quest_cooldowns`]).
    quest_cooldowns: Vec<(String, u64)>,
    /// Whether its quests changed since they were last taken for a save.
    quests_unsaved: bool,
    /// The version of the newest quest tracker lists its client got from the sim before: this
    /// sim's lists go on above it.
    tracker_floor: u64,
    /// Its experience points, and whether they changed since the last bundle.
    experience: u32,
    experience_changed: bool,
    /// Its rested experience pool.
    rested: rested::RestedPool,
    /// Its town board state of each territory ([`community_goals`]).
    community_goals: Vec<nw_bus::CarriedCommunityGoal>,
    /// Its coins, and whether they changed since the last bundle.
    coins: u64,
    coins_changed: bool,
    /// The changes of its coins since the wallet watch looked ([`Player::set_coins`]).
    coin_changes: Vec<wallet::CoinChange>,
    /// Its progression as last taken for a save, or as loaded at its join; `None` after a
    /// handoff (the sender may not have saved it), so the next save round saves it.
    progression_saved: Option<PlayerProgression>,
    /// Its weapon masteries and weapon points.
    masteries: progression::Masteries,
    /// Its attribute points.
    attributes: points::Attributes,
    /// Its meta achievements.
    meta: meta_achievements::MetaState,
    /// The title it shows (2474), and whether its client was not told of it yet.
    title: Option<u32>,
    title_changed: bool,
    /// The pronoun type it chose (4751), and whether its client was not told of it yet.
    pronoun: u8,
    pronoun_changed: bool,
    /// The chat message type it types in (2507; [`nw_messages::NOT_CHATTING`] when it does
    /// not type), until when (sim ms) it shows, and whether its client was not told of it yet.
    chatting: u32,
    chatting_until_ms: u64,
    chatting_changed: bool,
    /// The barber change of its look that its client was not sent yet, and the change flag its
    /// look has now ([`barber`]; Inferred: a new sim starts it again from the first body's).
    look_change: Option<nw_messages::PlayerAppearanceState>,
    look_flag: u8,
    /// Its still time for the AFK rule ([`afk`]).
    afk: afk::AfkWatch,
    /// The level its client was last sent; `None` before the first card.
    level_sent: Option<u32>,
    /// Whether its account has the game master rank: the sim takes its client's GM messages.
    game_master: bool,
    /// Whether its account is in probation: its client blocks global and trade chat.
    account_in_probation: bool,
    /// Its account.
    account: Uuid,
    /// The store entitlements its account holds (the store mounts it got).
    entitlements: BTreeSet<String>,
    /// Its account's store currency and consumables.
    balances: AccountBalances,
    /// Whether what its account holds changed since its client got the entitlement state.
    entitlements_changed: bool,
    /// The crafting station it uses and the interaction it opened it with, until that
    /// interaction ends.
    station: Option<String>,
    /// The interaction that opened [`Player::station`].
    station_interaction: Option<u64>,
    /// Its recipe cooldown counts ([`nw_content::recipe_cooldowns`]).
    recipe_cooldowns: RecipeCooldownCounts,
    /// Its faction ([`faction`]).
    faction: nw_bus::PlayerFaction,
    /// The quick course it rides ([`quick_course`]).
    course: quick_course::PlayerCourse,
    /// The last open-world interaction its client asked for ([`LastInteraction`]).
    last_interaction: Option<LastInteraction>,
    /// The open-world interaction it runs and the interact tags of its object, from its start
    /// to the client's end of it (`TaskInteract`).
    open_interaction: Option<(u64, Vec<String>)>,
    /// The mission board it opened last ([`missions::OpenBoard`]).
    open_board: Option<missions::OpenBoard>,
    /// The version of its objective interactor's mission list.
    board_version: u64,
    /// The missions its faction's board offers it ([`faction_board`]).
    faction_offers: Option<faction_board::BoardOffers>,
    /// The kind of the interaction its newest input asks for (`InteractionRequest.kind`, the
    /// client's `InteractionUIActions`; `None`: none): its lists read it
    /// (`IsRequestingInteraction`, [`cage`]). The interaction ends at the first input without
    /// one ([`SimWorld::interaction_over`]).
    interaction: Option<u8>,
    /// The zones, areas and points of interest its body is in, the newest entry last
    /// ([`SimWorld::tick_territories`]), for go-to and exit tasks.
    territories: Vec<u16>,
    /// The zone (`IsTerritory`) of the newest area it entered or left, for a camp's place: the
    /// points of interest it passes lie in the zone it is in (Inferred).
    last_zone: Option<u32>,
    /// Its hits on the level's quest objects.
    strikes: quest_objects::Strikes,
    /// The level's quest objects whose detection sphere it is in and whose game event it set off
    /// on the way in (an index of [`crate::player_content::QuestObjects`]).
    detected: HashSet<usize>,
    /// Its running consumable cooldowns, and whether they changed since the last bundle.
    cooldowns: Vec<ConsumableCooldown>,
    cooldowns_changed: bool,
    /// The last purchase of each shop offer with a cooldown, by `ConversionID` (the 2932
    /// `gencds`), and whether one came since the last bundle.
    shop_purchases: Vec<nw_bus::PlayerShopPurchase>,
    shop_purchases_changed: bool,
    /// The next daily reset its client got (2932 `nextDailyCooldown`), Unix ns; `None` before
    /// its first card.
    next_daily_sent_ns: Option<u64>,
    /// The repeating vitals changes of the consumables it used.
    item_effects: item_calls::ItemEffects,
    /// Its status effects ([`status_effects`]).
    status_effects: status_effects::StatusEffects,
    /// When its passive abilities fire again ([`passives`]).
    passives: passives::PassiveReady,
    /// The fall its body is in ([`fall_damage`]).
    fall: fall_damage::FallTrack,
    /// The health its client last got (a card or a vitals change).
    health_sent: Option<u32>,
    /// Its client got its death's door block and not yet the end of it.
    deaths_door_sent: bool,
    /// The max health its client was last sent; `None` before the first card.
    health_max_sent: Option<u32>,
    /// The server time of its last spawn or respawn (ms since 2000-01-01).
    life_ms: u64,
    /// Its stamina.
    stamina: Stamina,
    /// Its weapon abilities: the key presses, the running ability actions, the cooldowns and the
    /// mana ([`abilities`]).
    abilities: abilities::AbilityRun,
    /// The basic attack its client plays, for the dodge's cancel windows
    /// ([`attack::PlayingAttack`]).
    attack_playing: Option<attack::PlayingAttack>,
    /// Its mounts: the chosen one, their dyes and names, the summon, the ride and its stamina
    /// ([`mount`]).
    mount: mount::PlayerMount,
    /// Its fishing: the pole, the cast and the replicated steps ([`fishing`]).
    fishing: fishing::PlayerFishing,
    /// Its side of the musical performances: the one it plays in, the one it watches, its
    /// lockout and what its client got of each ([`music`]).
    music: music::PlayerMusicState,
    /// How often each event notification was shown to it ([`notifications`]).
    notifications: notifications::ShownNotifications,
    /// Its season pass ([`seasons`]).
    season: seasons::SeasonPass,
    /// Its combat status timer.
    combat: CombatTimer,
    /// The version of its replicated lists that this server sends besides the gear.
    list_version: u64,
    /// Own-group members to append to the next bundle (the interactor target of a take, the
    /// gather states of the chest).
    extra_members: Vec<BundleMember>,
    /// Its last game events on this sim and what its client has not had of them
    /// ([`game_event_log`]).
    game_events: game_event_log::GameEventLog,
    /// Its replicated social states and group entity from the social service
    /// ([`social_states`]).
    social: social_states::PlayerSocial,
    /// The counters of its own gather state ([`GatherCounters`]).
    gathers: GatherCounters,
    /// The impacts of its gather swings ([`gathering::GatherImpacts`]).
    gather_impacts: gathering::GatherImpacts,
    /// The capsule sizes that fit where its body stood in its last cage step
    /// ([`cage::note_capsule_fits`]).
    capsule_fits: nw_sim_core::cage_body::ControllerFits,
    /// Its turns of each cyclic gatherable whose gatherable shows in many states (a puzzle
    /// stone), by lowercase variant id: the state it sees is the turns modulo its states, from 0
    /// (retail `99c_msq_03_ancientbridge`: the first turn of a stone was its state 0, the third
    /// its state 2).
    cyclic_turns: HashMap<String, u32>,
    /// The version of each gather node its client has, by slot key.
    node_versions: HashMap<u64, u32>,
    /// The version of each encounter root its client has ([`encounter_roots`]).
    encounter_root_versions: HashMap<u64, u32>,
    /// The version of each encounter start object its client has ([`encounter_roots`]).
    encounter_object_versions: HashMap<u64, u32>,
    /// The version of each loot bag its client has, by slot key.
    bag_versions: HashMap<u64, u32>,
    /// Its loot tracker's bags.
    loot: loot_bag::PlayerLoot,
    /// Its last open-world gather that ended: its client's cancel of it comes after the end.
    ended_gather: Option<InteractionRequest>,
    /// The interaction of its gather whose start set its name tag to
    /// [`nw_messages::player_components::NAME_TAG_GATHERING`]; the client's end of that
    /// interaction (2473) sets it back ([`gathering`]).
    name_tag_gather: Option<u64>,
    /// Its name tag was set since its login: from then on its cards carry the name tag
    /// ([`Player::name_tag`]).
    name_tag_set: bool,
    /// The tutorial's static level entities it sees.
    statics: StaticViews,
    /// The tutorial's asset entities it sees.
    assets: AssetViews,
    /// The solids of the asset entities it sees ([`crate::asset_solids`]): its ground stands on
    /// them over the level's.
    solids: Option<Arc<CollisionIndex>>,
    /// Its travel state: what a save keeps and the travel that runs.
    travel: travel::TravelState,
    /// Its expeditions, raids and trials ([`instances`]).
    arena: instances::ArenaPlayer,
    /// What its client has of the wars, and the war board it uses ([`wars`]).
    war: wars::WarView,
    /// Its matchmaking queue ([`queue`]).
    queue: queue::QueuePlayer,
    /// The weekly mutations its client has ([`mutations`]).
    mutation_view: mutations::ScheduleView,
    /// The claims version its client has; `None` while it has not the slot-2 world entity
    /// ([`land_claims`]).
    claims_sent: Option<u64>,
    /// The world map list version its client has ([`world_map`]).
    map_sent: Option<u64>,
    /// The governor's desk it has open ([`governance`]).
    desk: governance::PlayerDesk,
    frozen: bool,
    /// The quest events that wait while it is frozen for its handoff ([`quest_credit`]).
    held_credits: Vec<nw_bus::QuestCreditEvent>,
    /// The quest events it got here since it came without a login (a handoff), until its first
    /// input here: a cancel of that handoff sends them back ([`quest_credit`]); `None` after a
    /// login.
    taken_credits: Option<Vec<nw_bus::QuestCreditEvent>>,
    handoffs: u64,
    no_handoff_before_ms: u64,
}

impl Player {
    /// Its experience, coins, achievement bits, loot limit counts and loot tracker entries.
    fn progression(&self) -> PlayerProgression {
        PlayerProgression {
            experience: self.experience,
            coins: self.coins,
            achievements: self.flow.achievement_bits(),
            loot_limits: self.loot.limit_counts(),
            loot_tracker: self.loot.carried(),
            masteries: self.masteries.carried(),
            attributes: self.attributes.carried(),
            weapon_points: self.masteries.carried_points(),
            territory_points: self.masteries.carried_territory_points(),
            travel: self.travel.carried(),
            mounts: self.mount.carried(),
            ability_slots: self.masteries.carried_slots(),
            meta_counters: self.meta.carried_counters(),
            meta_completed: self.meta.carried_completed(),
            title: self.title,
            pronoun: self.pronoun,
            arena: self.arena.carried(),
            music: self.music.carried(),
            notifications: self.notifications.carried(),
            recipe_cooldowns: self
                .recipe_cooldowns
                .counts()
                .into_iter()
                .map(|count| nw_bus::RecipeCooldownCount {
                    recipe_id: count.recipe,
                    count: count.count,
                    ends_ns: count.ends_ns,
                })
                .collect(),
            faction: self.faction,
            status_effects: self
                .status_effects
                .kept(|status_id| self.item_effects.repeat_of(status_id)),
            consumable_cooldowns: self
                .cooldowns
                .iter()
                .map(|cooldown| nw_bus::PlayerConsumableCooldown {
                    group: cooldown.group,
                    consumable: cooldown.consumable,
                    end_us: cooldown.end_us,
                    started_by: cooldown.started_by,
                })
                .collect(),
            shop_purchases: self.shop_purchases.clone(),
            vitals: self.health_sent.map(|health| nw_bus::VitalsAtSave {
                health,
                mana_milli: to_milli(self.abilities.mana.current),
                stamina_milli: to_milli(self.stamina.current()),
            }),
            ability_cooldowns: self.abilities.carried_cooldowns(),
            pvp_wanted: self.pvp_flagged || self.pvp_wait.is_pending(),
            cyclic_turns: self
                .cyclic_turns
                .iter()
                .map(|(stone, turns)| (stone.clone(), *turns))
                .collect(),
            fishing_bait: self.fishing.bait().map(str::to_owned),
            season: self.season.carried(),
            rested_experience: self.rested.experience(),
            // A handoff counts no time away.
            away_ns: 0,
            held_weapon_option: self.gear.as_ref().map(Gear::active),
            community_goals: self.community_goals.clone(),
        }
    }

    /// Its progression when it changed since it was last taken for a save or loaded; `None`
    /// when it did not.
    fn take_unsaved_progression(&mut self) -> Option<PlayerProgression> {
        let progression = self.progression();
        if self.progression_saved.as_ref() == Some(&progression) {
            return None;
        }
        self.progression_saved = Some(progression.clone());
        Some(progression)
    }

    /// The versions of the newest own lists its client has, for the next sim.
    fn list_versions(&self) -> ListVersions {
        ListVersions {
            lists: self.list_version,
            board: self.board_version,
            items: self.gear.as_ref().map_or(0, Gear::version),
            mount: self.mount.list_version(),
            fishing: self.fishing.list_version(),
            ..self.travel.list_versions()
        }
    }

    /// The version of the newest quest tracker lists its client has: its tracker's, or what the
    /// sim before sent.
    fn tracker_shown(&self) -> u64 {
        self.quest
            .as_ref()
            .map_or(0, QuestTracker::version)
            .max(self.tracker_floor)
    }
}

/// What a client already has of the replication stream: it goes on across a handoff.
struct Replication {
    bundles_sent: u64,
    slots: Slots,
}

#[derive(Component, Clone, Copy)]
struct Body {
    motion: Motion,
}

/// The cells as this sim sees them.
struct Cells {
    owners: CellOwners<u16>,
    sims: Vec<SimSlot>,
    me: u16,
}

struct ReceivedGhosts {
    received_ms: u64,
    entities: Vec<ReceivedGhost>,
}

/// One entity of another sim.
#[derive(Clone, Copy)]
struct ReceivedGhost {
    entity: u64,
    position: Position,
    /// A mob's state; `None` for a player.
    mob: Option<MobGhost>,
    /// A player's state, for the players who see it.
    player: Option<PlayerGhost>,
}

/// The players of one sim.
pub struct SimWorld {
    world: World,
    by_connection: HashMap<ConnectionRef, Entity>,
    settings: WorldSettings,
    ids: WorldIds,
    ground: Arc<dyn Ground + Send + Sync>,
    /// The mobs' ground: the solids of their `AI` filter and the navigation marks (the players'
    /// ground until [`Self::set_mob_ground`]).
    mob_ground: Arc<dyn Ground + Send + Sync>,
    /// The floor the players walked on: where a server push may go.
    walked_floor: walked_floor::WalkedFloor,
    /// What the viewers were last sent of each player ([`replica`]).
    replica_memory: HashMap<u64, replica::ReplicaMemory>,
    /// Every player as the players who see it got it at the last tick: the half tick sends their
    /// states again ([`remote_now`]).
    tick_replicas: HashMap<u64, Replica>,
    /// Where the mobs stood in the last moments: where a swing may find them.
    mob_trails: mob_trail::MobTrails,
    me: SimSlot,
    cells: Option<Cells>,
    /// The last cell table this sim applied. The director sends its table again every second (on
    /// its heartbeat timer), and applying one walks every spawn of the level: 30 to 38 ms for
    /// the open world's 115,965 spawns, a late tick each second (run 13: 505 in 9 minutes).
    applied_table: Option<CellTable>,
    /// Tutorial sims only: each start beach with the open-world sim that owns its start
    /// ([`StartBeach::start`]), where the exit hands players.
    exit_targets: Vec<(StartBeach, SimSlot)>,
    ghosts: HashMap<BusId, ReceivedGhosts>,
    ghost_targets: BTreeSet<BusId>,
    /// Whether this sim has the instance role ([`WorldSettings::instance_role`]).
    instance_sim: bool,
    /// The instance this instance sim runs.
    instance_run: Option<instances::InstanceRun>,
    /// The company treasury coin moves done here, by move id, with their answer and sim ms
    /// ([`social_bus`]): a repeat of a move gets its answer and moves nothing.
    coin_moves: HashMap<Uuid, (nw_bus::CoinReply, u64)>,
    /// The territory claims and the companies that own them ([`land_claims`]).
    territories: land_claims::Territories,
    /// The fort and tower captures of this sim's players ([`control_points`]).
    faction_control: control_points::FactionControl,
    /// The land claim entity of each territory ([`claim_entities`]).
    claim_entities: claim_entities::ClaimEntities,
    /// The settlements' crafting and refining stations it shows ([`town_stations`]).
    town_stations: town_stations::TownStationsShown,
    /// The world clock anchor reads and sets ([`day_night`]).
    world_clock: day_night::WorldClock,
    /// The territory wars as this sim last read them ([`wars`]).
    wars: wars::Wars,
    /// The invasion this instance sim runs ([`invasions`]).
    invasion: Option<invasions::InvasionRun>,
    /// The raid war moves ([`raids`]).
    raids: raids::SimRaids,
    /// The inputs for the social service of this sim's own systems
    /// ([`SimWorld::take_social_inputs`]).
    social_inputs: Vec<nw_bus::SocialInput>,
    /// The encounters of the running instance's level script.
    dungeon_run: Option<dungeon_script::DungeonRun>,
    /// The gates of the running instance ([`gates`]).
    dungeon_gates: Option<gates::LevelGates>,
    /// The encounters of the open world, on the sim of its level.
    world_events: Option<dungeon_script::DungeonRun>,
    /// The world map points of every sim ([`world_map`]).
    world_map: world_map::WorldMap,
    /// The schedules a game master opened on this sim, by lower case id: until when, Unix ms
    /// ([`schedule_gate`]).
    schedule_openings: std::collections::HashMap<String, u64>,
    /// The seasonal spawn groups this sim runs ([`seasonal_spawns`]).
    seasonal: seasonal_spawns::SeasonalRuns,
    /// Which kinds of spawn count as each enemy of a quest plan ([`quest_walk`]).
    enemy_spawns: quest_walk::EnemySpawns,
    /// Which loot tables give each item a quest plan asked about ([`quest_walk`]).
    item_tables: quest_walk::ItemTables,
    /// The root groups of the open world's encounters ([`encounter_roots`]).
    encounter_roots: encounter_roots::EncounterRoots,
    /// The start objects of the open world's encounters ([`encounter_roots`]).
    encounter_objects: encounter_roots::EncounterObjects,
    /// The runs of the level's dungeon entrances ([`dungeon_entrances`]).
    entrance_runs: dungeon_entrances::EntranceRuns,
    /// The expedition requests for the director since the last tick.
    instance_requests: Vec<(ConnectionRef, nw_bus::InstanceRequest)>,
    /// The level of each instance game mode, by its CRC: an instance names its own frame.
    instance_levels: HashMap<(u32, String), LevelSpec>,
    /// The framed level of each war fort's instance, by territory ([`war_fight`]).
    war_levels: HashMap<u16, LevelSpec>,
    /// This world's hold on the raw ids of its players, its shown mobs and the ghosts it adopted
    /// (GDE id note, "Dynamic entities").
    raw_ids: IdHolder,
    /// The ghosts whose owner's ids this world holds.
    ghost_ids: HashSet<u64>,
    mobs: Mobs,
    mob_changes: MobChanges,
    combat: CombatSettings,
    /// The player script runner over the tables of `combat`
    /// ([`nw_content::combat::CombatData::player_cage`]): each input record of each player runs
    /// through it, and it gives the players' slayer layers.
    cage_runner: Arc<CageRunner>,
    /// The starter kits and achievement bits.
    content: Arc<PlayerContent>,
    /// The achievement bits players start with and the tutorial flow sets.
    achievement_rules: AchievementRules,
    /// Tutorial sims only: the tutorial of each player, by entity number.
    tutorials: HashMap<u64, Tutorial>,
    /// Open-world sims: the running quests of each player, by entity number.
    quests: HashMap<u64, Vec<ActiveQuest>>,
    /// Each player's progress in each puzzle its quests wait on, by player and slayer script
    /// ([`puzzles`]).
    puzzle_runs: HashMap<(u64, &'static str), puzzles::PuzzleRun>,
    /// The time of the last tick, for the quest runs that a save takes between ticks.
    last_now_ms: u64,
    /// The input throttle window of this sim's players ([`input_throttle`]).
    throttle_window: input_throttle::ThrottleWindow,
    /// The players' hits on each mob that credit them for its kill.
    kill_credits: kill_rewards::KillCredits,
    /// The kills of this sim's mobs that credit players of other sims, each with its sim, for
    /// the server to send.
    kill_credits_out: Vec<(BusId, nw_bus::KillCredit)>,
    /// The quest credits for players of other sims ([`quest_credit`]).
    credit_routes: quest_credit::CreditRoutes,
    /// The scripts of the level and their runs.
    scripts: scripts::Scripts,
    /// The events of the level and the running ones.
    events: events::Events,
    /// The state numbers, clock and animation of each shown mob.
    mob_timelines: MobTimelines,
    /// The newest state of each shown mob, for its copies on the next beats.
    mob_copies: mob_copies::MobCopies,
    /// The animations of each creature slice.
    creature_animations: HashMap<[u8; ASSET_ID_LEN], Animations>,
    /// The health each shown mob had in the last bundle step.
    mob_health_shown: HashMap<u64, u32>,
    /// The boss phase of each boss mob that left phase 0.
    boss_phases: HashMap<u64, u32>,
    /// The boss phase each shown boss mob last sent.
    boss_phases_shown: HashMap<u64, u32>,
    /// How each mob's last card showed its invulnerability ([`crate::mobs::Mobs::set_invulnerable`]).
    invulnerable_shown: HashMap<u64, Option<crate::mobs::Invulnerable>>,
    /// The scripted bosses of the story trials ([`boss_scripts`]).
    boss_fights: boss_scripts::BossFights,
    /// The health floors of the mobs that have one ([`health_floors`]).
    health_floors: health_floors::HealthFloors,
    /// The intros and the linked Goliaths of the expedition bosses ([`linked_bosses`]).
    linked_bosses: linked_bosses::LinkedBosses,
    /// The remote effects each shown mob's clients have, with the map's version.
    mob_effects_shown: HashMap<u64, (u64, Vec<(u16, nw_messages::RemoteEffect)>)>,
    /// The last player each shown mob picked as its target, by entity number.
    look_targets: HashMap<u64, u64>,
    /// The open world's gather nodes that left their default state.
    nodes: Nodes,
    /// The level's crafting stations.
    stations: crafting::Stations,
    /// The trade skill runs of the players ([`trade_plan`]).
    trade_runs: trade_plan::TradeRuns,
    /// The loot bags of killed mobs.
    bags: loot_bag::LootBags,
    /// The musical performances of this sim's players.
    performances: music::Performances,
    /// The gathers that run.
    open_gathers: Vec<OpenGather>,
    /// The work left of the stopped gathers that keep it.
    kept_gathers: KeptGathers,
    /// The crafts that run.
    crafts: Vec<crafting::PendingCraft>,
    /// The dead mobs that were skinned, and those whose corpse state the bundles sent.
    skinned: HashMap<u64, u64>,
    skinned_shown: HashSet<u64>,
    /// The block state each mob's clients were last sent.
    blocks_shown: HashMap<u64, bool>,
    /// The mobs and CAGE actions already logged as having no client number ([`tree_pose`]).
    unnumbered_actions: HashSet<(u64, u32)>,
    /// The guard segments each mob's states last carried (ALC child 44).
    guard_segments_shown: HashMap<u64, u8>,
    dice: Dice,
    deaths: Vec<Departure>,
    /// Hit, death and facet messages since the last [`SimWorld::take_messages`].
    combat_messages: Vec<Outgoing>,
    /// The players the AFK rule removes, until the server loop takes them ([`afk`]).
    afk_removals: Vec<u64>,
    /// Messages that go out after the bundles of this tick: an answer that must reach the client
    /// after the states it names (the craft progress after its items, crafting module).
    after_bundles: Vec<Outgoing>,
    /// Quick slot items pressed: the player number, the quick slot and when the use works.
    drinks: Vec<(u64, u32, u64)>,
    /// Mob swings that have not hit yet: the time they hit, the server time they started, and
    /// the swing.
    swings: Vec<PendingMobSwing>,
    /// Mob swings whose damage window is open and that did not reach their target yet
    /// ([`SimWorld::mob_hits`]).
    open_swings: Vec<attack::OpenMobSwing>,
    /// Per mob, its last swing and the damage keys of it that hit each target: a target takes
    /// one hit per key of a swing ([`crate::mob_ai::SwingHit`]).
    swing_hits: HashMap<u64, swing_hits::SwingHits>,
    /// Player swings that have not hit yet.
    player_swings: Vec<PlayerSwing>,
    /// The projectiles of ranged and magic attacks on their way to their mob.
    projectile_flights: Vec<projectile::ProjectileFlight>,
    /// The status effects of friendly ability projectiles on their way to their player.
    effect_flights: Vec<abilities::EffectFlight>,
    /// The spell areas of player abilities, open or still to open.
    spell_areas: Vec<spell_areas::SpellArea>,
    /// The players in the status effect areas of the level and of the open spell areas.
    effect_area_runs: effect_areas::EffectAreaRuns,
    /// The hits of the mobs' spell areas on players this tick.
    spell_area_mob_hits: Vec<AttackOutcome>,
    /// The spell entities in the world: their slot key and when each one goes.
    spell_entities: Vec<(u64, u64)>,
    /// Landed Musket bear traps (`trap_bear_dmg.dynamicslice`) armed on the ground.
    placed_traps: Vec<spell_areas::PlacedTrap>,
    /// The projectile entities of the shots that fly or stick ([`shot_entity`]).
    live_shots: Vec<shot_entity::LiveShot>,
    /// The duels of this sim's players ([`duel`]).
    duels: duel::Duels,
    /// The arena match of this instance sim ([`arena_match`]).
    arena_matches: arena_match::ArenaMatches,
    /// The company names and crests read from the world database ([`company_looks`]).
    company_looks: company_looks::CompanyLooks,
    /// The matchmaking queue calls for the director since the last tick ([`queue`]).
    queue_calls: Vec<nw_bus::QueueCall>,
    /// The projectiles mobs fired, on their way to where they aimed.
    mob_shots: Vec<mob_shot::MobShot>,
    /// Swings that a tutorial script started, for the next tick.
    scripted_swings: Vec<MobAttackIntent>,
    /// What the players did that leaderboard stats count, since the last
    /// [`SimWorld::take_stat_events`].
    stat_events: Vec<StatEvent>,
    /// The flag scores of the players and the world audit rows not written yet
    /// ([`SimWorld::take_audit_rows`]).
    anti_cheat: anti_cheat::AntiCheat,
    /// The tick ring and the watchers of `!stats`.
    live_stats: live_stats::LiveStats,
    /// The trading post calls, deliveries and player trades of this sim's players.
    economy: economy::Economy,
    /// The status effects of the mobs that have any, by entity number.
    mob_effects: HashMap<u64, status_effects::StatusEffects>,
    /// When the abilities of each mob's status effects fire again ([`passives`]), by entity
    /// number of the mobs that hold effects.
    mob_passives: HashMap<u64, passives::PassiveReady>,
    /// The server time of the last tick (ms since 2000-01-01).
    server_ms: u64,
}

/// A quest a player runs.
#[derive(Debug)]
struct ActiveQuest {
    def: QuestDef,
    run: ObjectiveRun,
    /// A mission's take.
    take: Option<MissionTake>,
}

/// The player script runner of the server over the tables of `data`
/// ([`nw_content::combat::CombatData::player_cage`]).
fn player_runner(data: &nw_content::combat::CombatData) -> CageRunner {
    CageRunner::new(
        Arc::clone(data.player_cage()),
        data.player_sequences().slayer_shared().unwrap_or_default(),
        Arc::clone(data.fragment_states()),
    )
}

/// The journal record of quest `def`, taken as `take` when it is a mission.
fn record_of(def: &QuestDef, take: Option<MissionTake>) -> JournalRecord {
    JournalRecord {
        mission: def.mission.unwrap_or_default(),
        take,
        main_story: def.limit_group
            == Some(nw_content::objective_limits::ObjectiveLimitGroup::MainStory),
        ..JournalRecord::of(&def.wire_objective)
    }
}

/// Why a quest did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QuestRefusal {
    /// The player is not on this sim.
    #[error("the player is not here")]
    NoPlayer,
    /// The content has no such objective, or its root task is missing.
    #[error("no such quest")]
    NoQuest,
    /// The player runs this quest already, or the tutorial.
    #[error("the player already runs this quest or the tutorial")]
    Active,
    /// The journal holds as many quests of its kind as the kind's limit.
    #[error("the journal holds the most quests of this kind")]
    Full,
    /// The player finished it and it is not repeatable.
    #[error("the player finished this quest")]
    Done,
    /// It is repeatable and its cooldown runs: it ends at the next reset of its schedule
    /// ([`quest_cooldowns`]).
    #[error("the quest's cooldown runs")]
    Cooldown,
    /// The player is not of its `RequiredFaction`, or is of the faction it excludes.
    #[error("the player's faction may not take this quest")]
    Faction,
    /// Its `ScheduleId` names a schedule that is closed now (a season event's).
    #[error("the schedule of this quest is closed")]
    ScheduleClosed,
    /// A reset of a quest the player neither runs nor finished.
    #[error("the player has not taken this quest")]
    NotTaken,
}

/// A new player before it is in the world.
struct Arrival {
    connection: ConnectionRef,
    character: Uuid,
    name: String,
    look: Option<PlayerLook>,
    backstory: Option<String>,
    number: u64,
    position: Position,
    health: Health,
    /// Whether the player is already in the world (spawn protection off). A fresh login is
    /// `false`; a handed-off player is `true`. See [`attack::Vitals`].
    spawned: bool,
    /// Earliest time the own spawn card may go out ([`OWN_CARD_DELAY_MS`]).
    own_card_due_ms: u64,
    /// A login, not a handoff: only a login resends its own card ([`OWN_CARD_RESEND_MS`]) and
    /// waits [`OTHER_ENTITY_SETTLE_MS`] after the spawn (retail newchar 2026-09-18: at the beach
    /// level change the card went once and the other entities 2 ms after it).
    login: bool,
    /// The client-context id of the player's current level.
    client_context: u8,
    /// The flow of the level it arrives in.
    flow: LevelFlow,
    /// The items another sim sent; `None` gives the login kit.
    items: Option<Vec<CarriedItem>>,
    /// Its storage chests and saved loadouts.
    inventory: PlayerInventory,
    /// The main-hand option slot it held drawn on the other sim.
    drawn_weapon: Option<u32>,
    /// The main-hand option slot it had selected on the other sim.
    active_weapon: Option<u32>,
    /// Its saved or carried progression.
    progression: PlayerProgression,
    /// Whether its items, quests and progression are what the database holds or a save of this
    /// sim waits with (a join). A handoff's may not be saved yet: the sender saves nothing at a
    /// handoff, so this sim saves them at its next save round.
    saved: bool,
    /// The versions of the newest 911 and 3681 lists its client has (0 for none).
    mastery_versions: (u64, u64),
    /// The version of the newest 129 lists its client has (0 for none).
    attribute_version: u64,
    /// The versions of the newest house and home point lists its client has (0 for none).
    list_versions: ListVersions,
    /// The sequence of the next fishing step its client expects (0 for a join).
    fishing_sequence: u16,
    /// Whether its account has the game master rank.
    game_master: bool,
    /// Whether a game master turned its god mode on (only a handoff carries it).
    god_mode: bool,
    /// Whether its account is in probation.
    account_in_probation: bool,
    /// Its account.
    account: Uuid,
    /// The store entitlements its account holds.
    entitlements: BTreeSet<String>,
    /// Its account's store currency and consumables.
    balances: AccountBalances,
    /// Its saved or carried quests.
    quests: PlayerQuests,
    /// Its PvP flag: off at a login, carried by a handoff.
    pvp_flagged: bool,
    /// What is left of its PvP flag countdown (ms), carried by a handoff.
    pvp_flag_left_ms: Option<u64>,
    /// Whether its client auto-pins a new quest: on at a login, carried by a handoff.
    auto_pin: bool,
    /// Its account's staff holds.
    holds: nw_bus::StaffHolds,
}

impl SimWorld {
    /// An empty world of the sim `me` on the ground of `ground`, with the mobs of `combat`.
    pub fn new(
        settings: WorldSettings,
        ids: WorldIds,
        ground: Arc<dyn Ground + Send + Sync>,
        me: SimSlot,
        combat: CombatSettings,
        content: Arc<PlayerContent>,
    ) -> Self {
        let mut stations = crafting::Stations::build(
            &content.stations,
            &content.structure_costs,
            &content.town_props,
        );
        let claim_entities = claim_entities::ClaimEntities::place(
            &mut stations,
            &content.claim_plots,
            &content.structure_costs,
        );
        stations.add_level(dungeon_entrances::stations(&content.entrance_entities));
        level_doors::add_to(&mut stations, &content.level_doors);
        let mut mobs = Mobs::new(Arc::clone(&combat.spawns), &combat);
        mobs.set_structure_boxes(&content.structure_boxes);
        mobs.set_spawn_looks(Arc::clone(&content.spawn_looks));
        mobs.set_bodies(Arc::new(
            content.mob_looks.bodies(&content.creature_animations),
        ));
        level_boards::add_to(&mut stations, &content.war_boards, &content.town_boards);
        // Only an instance sim names the levels of the game modes.
        let (instance_levels, war_levels) = if settings.instance_role {
            (
                instances::instance_levels(&content.instances),
                war_fight::war_levels(&content.war_forts),
            )
        } else {
            (HashMap::new(), HashMap::new())
        };
        Self {
            achievement_rules: AchievementRules::of(
                &content.achievements,
                &content.archetype_unlocks,
            ),
            tutorials: HashMap::new(),
            quests: HashMap::new(),
            puzzle_runs: HashMap::new(),
            last_now_ms: 0,
            throttle_window: input_throttle::ThrottleWindow::default(),
            kill_credits: kill_rewards::KillCredits::default(),
            kill_credits_out: Vec::new(),
            credit_routes: quest_credit::CreditRoutes::default(),
            scripts: scripts::Scripts::default(),
            events: events::Events::default(),
            mob_timelines: MobTimelines::default(),
            mob_copies: mob_copies::MobCopies::default(),
            creature_animations: animations_of(&content.creature_animations),
            mob_health_shown: HashMap::new(),
            boss_phases: HashMap::new(),
            boss_phases_shown: HashMap::new(),
            invulnerable_shown: HashMap::new(),
            boss_fights: boss_scripts::BossFights::default(),
            health_floors: health_floors::HealthFloors::default(),
            linked_bosses: linked_bosses::LinkedBosses::default(),
            mob_effects_shown: HashMap::new(),
            look_targets: HashMap::new(),
            nodes: Nodes::default(),
            stations,
            trade_runs: trade_plan::TradeRuns::default(),
            claim_entities,
            town_stations: town_stations::TownStationsShown::default(),
            bags: loot_bag::LootBags::default(),
            performances: music::Performances::default(),
            open_gathers: Vec::new(),
            kept_gathers: KeptGathers::default(),
            crafts: Vec::new(),
            skinned: HashMap::new(),
            skinned_shown: HashSet::new(),
            blocks_shown: HashMap::new(),
            unnumbered_actions: HashSet::new(),
            guard_segments_shown: HashMap::new(),
            content,
            mobs,
            raw_ids: IdHolder::new(),
            ghost_ids: HashSet::new(),
            mob_changes: MobChanges::default(),
            dice: Dice::new(combat.seed),
            deaths: Vec::new(),
            walked_floor: walked_floor::WalkedFloor::default(),
            replica_memory: HashMap::new(),
            tick_replicas: HashMap::new(),
            mob_trails: mob_trail::MobTrails::default(),
            combat_messages: Vec::new(),
            afk_removals: Vec::new(),
            after_bundles: Vec::new(),
            drinks: Vec::new(),
            swings: Vec::new(),
            open_swings: Vec::new(),
            swing_hits: HashMap::new(),
            player_swings: Vec::new(),
            projectile_flights: Vec::new(),
            effect_flights: Vec::new(),
            spell_areas: Vec::new(),
            effect_area_runs: effect_areas::EffectAreaRuns::default(),
            spell_area_mob_hits: Vec::new(),
            spell_entities: Vec::new(),
            placed_traps: Vec::new(),
            live_shots: Vec::new(),
            duels: duel::Duels::default(),
            arena_matches: arena_match::ArenaMatches::default(),
            company_looks: company_looks::CompanyLooks::default(),
            queue_calls: Vec::new(),
            mob_shots: Vec::new(),
            scripted_swings: Vec::new(),
            stat_events: Vec::new(),
            anti_cheat: anti_cheat::AntiCheat::default(),
            live_stats: live_stats::LiveStats::default(),
            economy: economy::Economy::default(),
            mob_effects: HashMap::new(),
            mob_passives: HashMap::new(),
            server_ms: 0,
            instance_sim: settings.instance_role,
            instance_run: None,
            coin_moves: HashMap::new(),
            territories: land_claims::Territories::default(),
            faction_control: control_points::FactionControl::default(),
            world_clock: day_night::WorldClock::default(),
            wars: wars::Wars::of_world(ids.calendar_block.value),
            invasion: None,
            raids: raids::SimRaids::default(),
            social_inputs: Vec::new(),
            dungeon_run: None,
            dungeon_gates: None,
            world_events: None,
            world_map: world_map::WorldMap::default(),
            schedule_openings: std::collections::HashMap::new(),
            seasonal: seasonal_spawns::SeasonalRuns::default(),
            enemy_spawns: quest_walk::EnemySpawns::default(),
            item_tables: quest_walk::ItemTables::default(),
            encounter_roots: encounter_roots::EncounterRoots::default(),
            encounter_objects: encounter_roots::EncounterObjects::default(),
            entrance_runs: dungeon_entrances::EntranceRuns::default(),
            instance_requests: Vec::new(),
            instance_levels,
            war_levels,
            cage_runner: Arc::new(player_runner(&combat.data)),
            combat,
            world: World::new(),
            by_connection: HashMap::new(),
            settings,
            ids,
            mob_ground: Arc::clone(&ground),
            ground,
            me,
            cells: None,
            applied_table: None,
            exit_targets: Vec::new(),
            ghosts: HashMap::new(),
            ghost_targets: BTreeSet::new(),
        }
    }

    /// Whether the player of `connection` is here.
    pub fn has(&self, connection: &ConnectionRef) -> bool {
        self.by_connection.contains_key(connection)
    }

    /// The mobs' ground (`run::LoadedLevel::mob_ground`); set before the first cells.
    pub fn set_mob_ground(&mut self, ground: Arc<dyn Ground + Send + Sync>) {
        self.mob_ground = ground;
    }

    /// The mobs' way searches run off the tick, on the tick's threads, over the mobs' ground; set
    /// after [`Self::set_mob_ground`] ([`Mobs::search_paths_off_tick`]).
    ///
    /// # Errors
    ///
    /// The system refused a thread; the searches stay in the tick.
    pub fn search_paths_off_tick(&mut self) -> std::io::Result<()> {
        self.mobs
            .search_paths_off_tick(Arc::clone(&self.mob_ground), self.settings.tick_threads)
    }

    /// The design overrides of the level's spawns (`mob_ai::resolve_ai`); set before the first
    /// cells.
    pub fn set_mob_ai(&mut self, ai: Arc<[Option<SpawnAi>]>) {
        self.mobs.set_ai(ai);
    }

    /// Players in the world.
    pub fn players(&self) -> usize {
        self.by_connection.len()
    }

    /// Adds the player of `admit` and returns its login messages, or `None` for a resumed
    /// player, which has them already. A resume of a player that this sim already has on that
    /// connection with that entity number (it took the player in a handoff that its lost sender
    /// never ended) keeps the player as it is.
    ///
    /// # Errors
    ///
    /// Returns [`WorldError`] when the world is full, the connection or the character is already
    /// in the world, or the position is not finite.
    pub fn admit(
        &mut self,
        admit: &Admit,
        now_ms: u64,
        server_time: u64,
    ) -> Result<Option<Outgoing>, WorldError> {
        let here = self
            .by_connection
            .get(&admit.connection)
            .and_then(|entity| self.world.get::<Player>(*entity))
            .is_some_and(|player| player.number == admit.entity);
        if here && !admit.login {
            return Ok(None);
        }
        let level = self.arrival_level();
        let level_info = if admit.login {
            Some(login_level_info(
                level,
                server_time,
                self.entry_phase(level)?,
            ))
        } else {
            None
        };
        let flow = match &level_info {
            Some(level_info) => LevelFlow::after_level_info(
                admit.entity,
                level_info.clone(),
                now_ms,
                0,
                &self.achievement_rules,
                self.settings.level.private,
                admit.backstory.as_deref(),
                &admit.progression.achievements,
                0,
            ),
            None => LevelFlow::resumed(admit.entity, 0, &admit.progression.achievements, 0),
        };
        let arrival = Arrival {
            connection: admit.connection.clone(),
            character: admit.character,
            name: admit.name.clone(),
            look: admit.look.map(PlayerLook::of_choices),
            backstory: admit.backstory.clone(),
            number: admit.entity,
            // A saved spot can be in the air or under the ground (a save during a jump, or a
            // height from another world file); the player arrives on the ground.
            position: self.settings.limits.onto_ground(
                &*self.ground,
                Position::from(admit.position),
                self.settings.ocean_level_m,
            ),
            // A saved player comes back with the health it had, dead too (retail: a run that
            // ended at health 0 started its next part at 0 and respawned); a new one is full.
            health: {
                let max = self
                    .player_max_health(admit.progression.experience, &admit.progression.attributes);
                admit
                    .progression
                    .vitals
                    .map_or(Health::full(max), |vitals| Health::at(vitals.health, max))
            },
            // A fresh login gets spawn protection until its client spawns; a resume was already
            // in the world.
            spawned: !admit.login,
            own_card_due_ms: if admit.login {
                now_ms.saturating_add(OWN_CARD_DELAY_MS)
            } else {
                now_ms
            },
            login: admit.login,
            client_context: LOGIN_CLIENT_CONTEXT,
            flow,
            items: admit.items.clone(),
            inventory: admit.inventory.clone(),
            drawn_weapon: None,
            active_weapon: gear::relog_option(
                admit.progression.held_weapon_option,
                admit.progression.away_ns,
            ),
            progression: admit.progression.clone(),
            saved: true,
            mastery_versions: (0, 0),
            attribute_version: 0,
            list_versions: ListVersions::default(),
            fishing_sequence: 0,
            game_master: admit.game_master,
            god_mode: false,
            account_in_probation: admit.account_in_probation,
            account: admit.account,
            entitlements: admit.entitlements.iter().cloned().collect(),
            balances: admit.balances.clone(),
            quests: admit.quests.clone(),
            pvp_flagged: false,
            pvp_flag_left_ms: None,
            auto_pin: true,
            holds: admit.holds,
        };
        self.check(&arrival)?;
        let login = if let Some(level_info) = &level_info {
            let mut envelopes = login_messages(
                &self.ids,
                SessionIds::random()?,
                admit.entity,
                server_time,
                level_info,
            )?;
            // Retail syncs the notification counts in the login burst, before the level info.
            if let Some(sync) =
                notifications::ShownNotifications::of(&admit.progression.notifications)
                    .login_sync(admit.entity)
            {
                let level_info_at = envelopes.len().saturating_sub(1);
                envelopes.insert(level_info_at, sync.envelope()?);
            }
            if admit.login {
                // Retail leaves the game-mode queue 24 ms after the level info (4970, value 1).
                envelopes.push(
                    ServerMessage::LeftGameModeQueue(nw_messages::LeftGameModeQueueMsg::tutorial(
                        admit.entity,
                    ))
                    .envelope()?,
                );
            }
            Some(Outgoing {
                connection: admit.connection.clone(),
                channel: MESSAGE_CHANNEL,
                reliable: true,
                envelopes,
            })
        } else {
            None
        };
        let motion = Motion::new(arrival.position, now_ms, &self.settings.limits);
        // A fresh login must start its bundle sequence above the client's mark; a resume keeps the
        // sequence it already carried.
        let first_sequence = if admit.login {
            admit.bundles_sent.max(FIRST_LOGIN_BUNDLE_SEQUENCE)
        } else {
            admit.bundles_sent
        };
        let replication = Replication {
            bundles_sent: first_sequence,
            slots: Slots::new(),
        };
        self.spawn(arrival, motion, replication, now_ms, admit.handoffs, now_ms);
        self.arena_arrived(admit.entity);
        self.transmog_arrived(admit.entity, admit.login);
        if admit.login {
            // Retail's login state lists the loot limit counts and the recipe cooldowns.
            self.send_loot_limits(admit.entity, loot_bag::LimitsSent::Spawn);
            self.send_recipe_cooldowns(admit.entity, loot_bag::LimitsSent::Spawn);
        }
        if admit.login && self.is_tutorial() {
            self.start_tutorial(admit.entity, now_ms);
        } else {
            for (objective, run) in &admit.quests.active {
                self.resume_quest(admit.entity, objective, run, now_ms);
            }
        }
        Ok(login)
    }

    /// Takes the player of `offer` from another sim, with the same entity number, bundle
    /// sequence and movement budget. A player that enters this level from another one (the end
    /// of the tutorial) gets the level change messages, which this returns, the next
    /// client-context id, and a new spawn as at a login; it lands on the ground.
    ///
    /// # Errors
    ///
    /// Returns [`WorldError`] as [`SimWorld::admit`] does.
    pub fn take(
        &mut self,
        offer: &HandoffOffer,
        now_ms: u64,
        server_time: u64,
    ) -> Result<Option<Outgoing>, WorldError> {
        // The player keeps the id the giver's client knows it by.
        if let Err(refusal) = nw_messages::adopt_raw_id(self.raw_ids, offer.entity, offer.gde_ref) {
            tracing::warn!(player = offer.entity, %refusal, "handoff id not adopted");
        }
        let enters = offer.enter_level;
        let position = Position::from(offer.position);
        let client_context = if enters {
            offer.client_context.saturating_add(1)
        } else {
            offer.client_context
        };
        let level_info = if enters {
            Some(self.entry_level_info(offer, client_context, server_time)?)
        } else {
            None
        };
        let flow = match &level_info {
            Some(level_info) => LevelFlow::after_level_info(
                offer.entity,
                level_info.clone(),
                now_ms,
                offer.phasing_sequence,
                &self.achievement_rules,
                self.settings.level.private,
                offer.backstory.as_deref(),
                &offer.progression.achievements,
                offer.achievement_version,
            ),
            None => LevelFlow::resumed(
                offer.entity,
                offer.phasing_sequence,
                &offer.progression.achievements,
                offer.achievement_version,
            ),
        };
        let arrival = Arrival {
            connection: offer.connection.clone(),
            character: offer.character,
            name: offer.name.clone(),
            look: offer.look.map(PlayerLook::of_choices),
            backstory: offer.backstory.clone(),
            number: offer.entity,
            position: if enters {
                self.settings.limits.onto_ground(
                    &*self.ground,
                    position,
                    self.settings.ocean_level_m,
                )
            } else {
                position
            },
            health: Health::at(
                offer.health,
                self.player_max_health(offer.progression.experience, &offer.progression.attributes),
            ),
            // A handed-off player was already in the world; one that enters a new level spawns
            // again once its client has loaded it.
            spawned: !enters,
            own_card_due_ms: if enters {
                now_ms.saturating_add(OWN_CARD_DELAY_MS)
            } else {
                now_ms
            },
            login: false,
            client_context,
            flow,
            items: offer.items.clone(),
            inventory: offer.inventory.clone(),
            drawn_weapon: offer.drawn_weapon,
            active_weapon: offer.active_weapon,
            progression: offer.progression.clone(),
            saved: false,
            mastery_versions: offer.mastery_versions,
            attribute_version: offer.attribute_version,
            list_versions: offer.list_versions,
            fishing_sequence: offer.fishing_sequence,
            game_master: offer.game_master,
            god_mode: offer.god_mode,
            account_in_probation: offer.account_in_probation,
            account: offer.account,
            entitlements: offer.entitlements.iter().cloned().collect(),
            balances: offer.balances.clone(),
            quests: offer.quests.clone(),
            pvp_flagged: offer.pvp_flagged,
            pvp_flag_left_ms: offer.pvp_flag_left_ms,
            auto_pin: offer.auto_pin,
            holds: offer.holds,
        };
        self.check(&arrival)?;
        let level_change = if let Some(level_info) = &level_info {
            let envelopes = level_change_messages(offer.entity, level_info)?;
            Some(Outgoing {
                connection: offer.connection.clone(),
                channel: MESSAGE_CHANNEL,
                reliable: true,
                envelopes,
            })
        } else {
            None
        };
        let arrival_position = arrival.position;
        let state = MotionState {
            position: arrival_position,
            // A player that enters this level arrives now, as at a login: its saves here are
            // newer than every save the level it left made of it. With the age of its last move
            // there, a player that left the tutorial and logged out before a move was saved at
            // the tutorial's time, the database kept the tutorial's place, and the next login
            // started in the tutorial with no progression (bot run 2026-11-21: a bot's faction
            // went back to 0 at each login).
            move_age_ms: if enters {
                ARRIVAL_MOVE_AGE_MS
            } else {
                offer.move_age_ms
            },
            budget_m: offer.budget_m,
        };
        let motion = Motion::import(state, now_ms, &self.settings.limits);
        let retry_at = now_ms.saturating_add(self.settings.handoff_retry_ms);
        // A new level starts with no entity slots on the client.
        let slots = if enters {
            Slots::new()
        } else {
            Slots::restored(
                offer.slots.iter().copied().collect(),
                offer.pending_stops.clone(),
            )
        };
        let replication = Replication {
            // A new client-context starts its bundle sequence as a login does.
            // Carrying the tutorial's sequence (live 6077) onto context 2 failed
            // StateReplication at InGame (Game.log 2026-09-24).
            bundles_sent: if enters {
                FIRST_LOGIN_BUNDLE_SEQUENCE
            } else {
                offer.bundles_sent
            },
            slots,
        };
        self.spawn(
            arrival,
            motion,
            replication,
            now_ms.saturating_sub(offer.time_synch_age_ms),
            offer.handoffs,
            retry_at,
        );
        if !enters && let Some(motion) = &offer.motion {
            self.go_on_after_handoff(offer.entity, motion, arrival_position, now_ms);
        }
        self.arena_arrived(offer.entity);
        self.transmog_arrived(offer.entity, false);
        if enters {
            // A new level's spawn state lists them as a login's does (Inferred).
            self.send_loot_limits(offer.entity, loot_bag::LimitsSent::Spawn);
            self.send_recipe_cooldowns(offer.entity, loot_bag::LimitsSent::Spawn);
        }
        // From the tutorial only: an instance move keeps the quests (its offer has a stay).
        if enters
            && !self.is_tutorial()
            && !self.instance_sim
            && offer.progression.arena.stay.is_none()
        {
            // Retail: the first open-world state lists the tutorial as completed.
            if let Some(entity) = self.player_by_number(offer.entity)
                && let Some(mut player) = self.world.get_mut::<Player>(entity)
            {
                player.done_quests.push(TUTORIAL_OBJECTIVE.to_owned());
            }
            // The beach the tutorial's exit put the player on gives its quest.
            let objective = StartBeach::nearest(arrival_position).objective();
            if let Err(refusal) = self.start_quest(offer.entity, objective, now_ms) {
                tracing::debug!(player = offer.entity, ?refusal, "no open-world quest");
            }
        } else {
            for (objective, run) in &offer.quests.active {
                self.resume_quest(offer.entity, objective, run, now_ms);
            }
        }
        // A player that comes into a running instance enters its game mode (`TaskGameMode`).
        if let Some(mode) = self
            .instance_run
            .as_ref()
            .map(|run| run.game_mode().to_owned())
        {
            self.quest_event(offer.entity, Event::GameModeEntered(&mode), now_ms);
            self.update_quest_tracker(offer.entity);
        }
        Ok(level_change)
    }

    /// Player `number`, handed over at `at`, goes on as `motion` left it at the sim before: its
    /// input after that sim's newest record, its script runner with the actions it ran, its
    /// mount ridden at once with its stamina and dash, and its body with its speed and facing.
    /// Live 2026-12-11 (sim log and client trace, each mounted crossing): a taker that started
    /// all four afresh read the giver's last two records again, played `MountMountUp` (wire
    /// 2374) again from them and held the mount still for 0.7 s.
    fn go_on_after_handoff(
        &mut self,
        number: u64,
        motion: &HandoffMotion,
        at: Position,
        now_ms: u64,
    ) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.input_counter = motion.counter;
            player
                .slayer
                .go_on_from(motion.runner.clone(), motion.counter);
            player.mount.go_on_from(motion.mount);
            if let Some(own) = motion.own {
                player.own_spawned_ms = Some(own.spawn_ms);
                player.state_number = own
                    .number
                    .map(|(number, since_ms)| StateNumber { number, since_ms });
                player.teleports = own.teleports;
                player.migrations = own.migrations.wrapping_add(1);
                player.view = own.view.map(|[yaw, pitch]| LookDir { yaw, pitch });
            }
        }
        self.ride_on_after_handoff(entity, now_ms);
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.tracked.go_on_as(motion.body, at);
        }
    }

    /// Notes that the client of `connection` is in the game: it sent its first time sync
    /// request after the own spawn card. That request comes in the same moment the client
    /// logs `player spawn succeeds, in game` (live 2026-09-10 and 2026-09-18; retail beach
    /// capture 2026-09-27: the request, then the bundle stream starts). So that message ends
    /// the hold on the replication stream and the spawn protection. Other messages do not:
    /// after a level change the client sends its teardown calls (4143, 3970 and more) while
    /// it unloads the old level, and mob cards sent then show a name plate without a model
    /// (live 2026-09-18). Movement input does not count either: on a fresh connection the
    /// client sends it before the new level has loaded (live 2026-09-22, the beach switch:
    /// the card flood it let loose reached a client with no level context, which dropped the
    /// bundles and failed the first bundle it read after the load). Before the card the
    /// request means nothing, and a player who already spawned is not changed.
    pub fn heard_from(&mut self, connection: &ConnectionRef) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        let server_ms = self.server_ms;
        if !self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.own_card_sent)
        {
            return;
        }
        let was_spawned = self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| vitals.spawned);
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.spawned = true;
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            if !was_spawned && player.login {
                player.others_due_ms = Some(OTHER_ENTITY_SETTLE_PENDING);
            }
            if !was_spawned && let Some(quest) = player.quest.as_mut() {
                quest.in_game();
            }
            // The season states go with the next tick ([`SimWorld::tick_seasons`]): retail sends
            // both in one bundle once the client is in game, and they start its quest pins.
            if !was_spawned {
                // Whether the account is in probation, which blocks global and trade chat:
                // retail sent `accountInProbation` 1.9 to 9.4 s after every captured spawn,
                // apart from the own card.
                let in_probation = player.account_in_probation;
                nw_messages::put_account_in_probation(&mut player.extra_members, in_probation);
                // The session's start on both clocks, which sets the client's wall clock
                // (retail has the pair in the own card; Inferred: a change sets it the same).
                nw_messages::put_session_start(
                    &mut player.extra_members,
                    nw_messages::SessionStart {
                        wall_clock_ns: unix_ns(server_ms),
                        time_point_ns: server_ms.saturating_mul(nw_messages::NS_PER_MS),
                    },
                );
            }
            player.own_card_bundle = None;
        }
    }

    /// Moves the player of `connection` to `next`, received at `now_ms`, when the movement checks
    /// (M4 spec section 7.2 with sections 15 and 16) allow it.
    ///
    /// # Errors
    ///
    /// Returns [`MoveError`] when there is no such player, it is frozen, or a check refuses the
    /// move; then the player keeps its last good position. When moves stay refused for
    /// [`REFUSED_RESYNC_MS`] the player is moved back to its last good position on or above the
    /// terrain.
    pub fn move_to(
        &mut self,
        connection: &ConnectionRef,
        next: Position,
        now_ms: u64,
    ) -> Result<GroundCheck, MoveError> {
        let entity = *self
            .by_connection
            .get(connection)
            .ok_or(MoveError::NotInWorld)?;
        if self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.frozen)
        {
            return Err(MoveError::Frozen);
        }
        if self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.push.is_some())
        {
            return Err(MoveError::Pushed);
        }
        // A move does not end the spawn protection: on a fresh connection the client sends
        // movement before it has loaded the level (live 2026-09-22, the beach switch), so
        // only the time sync request after the own card marks the spawn
        // ([`Self::heard_from`], see [`attack::Vitals`]).
        if self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| vitals.health.is_dead())
        {
            return Err(MoveError::Dead);
        }
        let limits = self.move_limits_of(entity);
        let (result, last_good, jump) = {
            let mut body = self
                .world
                .get_mut::<Body>(entity)
                .ok_or(MoveError::NotInWorld)?;
            let jump = body.motion.jump(next, now_ms);
            (
                body.motion
                    .try_move(&limits, &*self.ground, &self.settings.bounds, next, now_ms),
                body.motion.position(),
                jump,
            )
        };
        let grounded = self
            .ground
            .height_at(next.x, next.y)
            .is_none_or(|height| next.z >= height - GROUNDED_SLACK_M);
        if let Err(refusal) = result {
            let suspect =
                if refusal == MoveRefusal::TooFast && anti_cheat::is_teleport(&limits, jump) {
                    anti_cheat::Suspect::Teleport
                } else {
                    anti_cheat::Suspect::Move(refusal)
                };
            self.note_suspect(
                entity,
                suspect,
                || serde_json::json!({ "x": next.x, "y": next.y, "z": next.z }),
                now_ms,
            );
        }
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return result.map_err(MoveError::Refused);
        };
        match result {
            Err(refusal) => {
                let since = player.refused_since_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(*since) < REFUSED_RESYNC_MS {
                    return Err(MoveError::Refused(refusal));
                }
                player.refused_since_ms = None;
                let back = player.last_grounded.unwrap_or(last_good);
                tracing::debug!(
                    player = player.number,
                    x = back.x,
                    y = back.y,
                    z = back.z,
                    "moves refused too long: player moved back"
                );
                self.place_player(entity, back, None, Placement::Stand, now_ms);
                Err(MoveError::Refused(refusal))
            }
            Ok(check) => {
                player.refused_since_ms = None;
                if grounded {
                    player.last_grounded = Some(next);
                }
                Ok(check)
            }
        }
    }

    /// Reads one input message of the player of `connection`, received at `now_ms`: the travel
    /// keys, the mount keys (a dash or a ride changes the speeds the move takes), the move
    /// ([`Self::move_from_input`]), the interaction, the swings at quest objects, the fishing
    /// pole, and the attacks once per rising edge of the attack bits (M6-B spec section 6) unless
    /// a fishing pole or a song holds the attack key. Each record holds the fields it leaves out
    /// as the record before it in the input ([`ClientInputMsg::filled_records`]): an older record
    /// that is new to the server (a lost input before) reads the newer one's flags, view and
    /// camera, as the client's own record held them.
    pub fn client_input(
        &mut self,
        connection: &ConnectionRef,
        input: &ClientInputMsg,
        now_ms: u64,
    ) -> InputOutcome {
        let mut parts = PartClock::new();
        let filled = input.filled_records();
        let records = filled.as_slice();
        // The records of the input read its interaction request as they run the lists.
        let request = input.interaction();
        let ended = self.ask_interaction(connection, request.as_ref().map(|request| request.kind));
        parts.input(InputPart::Interaction);
        self.travel_input(connection, records);
        parts.input(InputPart::Travel);
        self.mount_input(connection, records, now_ms);
        parts.input(InputPart::Mount);
        let moved = self.move_from_input(connection, records, now_ms);
        parts.input(InputPart::Move);
        match request {
            Some(request) => {
                self.note_summoning_choice(connection, input.interaction_action());
                self.interact(connection, request, &input.interaction_name(), now_ms);
            }
            None if ended => self.interaction_over(connection, now_ms),
            None => {}
        }
        parts.input(InputPart::Interaction);
        self.swing_at_quest_objects(connection, records, now_ms);
        parts.input(InputPart::QuestSwings);
        // With the fishing pole out the attack key casts and reels, and while performing it
        // plays notes: no swing.
        self.fishing_input(connection, records, now_ms);
        parts.input(InputPart::Fishing);
        let attacks =
            if self.fishing_holds_attack(connection) || self.music_holds_attack(connection) {
                Vec::new()
            } else {
                self.attack_input(connection, records, now_ms)
            };
        parts.input(InputPart::Attack);
        InputOutcome { moved, attacks }
    }

    /// Moves the player of `connection` by the new records of its input `records` (newest first,
    /// as the client sends them), received at `now_ms`: the server moves the body by each
    /// record's keys, its actions' motion and the level's physics ([`nw_sim_core::TrackedBody`];
    /// the record's camera gives only the look direction, [`crate::camera`]), then checks the
    /// place ([`Self::move_to`]). A record not newer than the
    /// last one read is an old copy. While the inventory camera holds the client's camera, the
    /// records move nothing (retail held the player still). A record with no view angles moves
    /// nothing: the server never takes a body's place from the client. Only a test build moves a
    /// body to the camera point of a point-only input. The places the
    /// bodies stand on are walked floors (where a push may go).
    /// Gives the result and the place checked; `None` when no record was new or there is no such
    /// player.
    pub fn move_from_input(
        &mut self,
        connection: &ConnectionRef,
        records: &[InputRecord],
        now_ms: u64,
    ) -> Option<(Result<GroundCheck, MoveError>, Position)> {
        let entity = *self.by_connection.get(connection)?;
        let server_at = self.world.get::<Body>(entity)?.motion.position();
        let views = crate::camera::record_views(records);
        let combat = Arc::clone(&self.combat.data);
        let bodies_started = Instant::now();
        let characters = self.character_bodies_near(server_at);
        input_part(InputPart::Bodies, bodies_started);
        // The player script runner's world facts ([`cage::step`]).
        let war = self.war_kind_of(entity);
        // A field borrow: the facts hold the open gather while the player is changed below.
        let open_gathers = &self.open_gathers;
        let encumbrance = self.encumbrance_share(entity);
        let health = self
            .world
            .get::<Vitals>(entity)
            .zip(self.world.get::<Player>(entity))
            .map(|(vitals, player)| cage::CageHealth {
                share: f64::from(vitals.health.current()) / f64::from(vitals.health.max().max(1)),
                dead: vitals.dead_since_ms.is_some(),
                deaths_door: vitals.deaths_door_since_ms.is_some(),
                reaction_count: vitals.reaction_count.count(),
                grit: vitals.grit.value_at(now_ms),
                mount: player.mount.cage_facts(&self.content.mounts, now_ms),
                belong: nw_sim_core::cage_body::Belonging {
                    group: player.social.group().is_some(),
                    pvp_war: war == Some(false),
                    invasion: war == Some(true),
                    arena: player.arena.in_arena(),
                    game_mode_crc: self
                        .arena_matches
                        .game_mode_of(player.number)
                        .or_else(|| {
                            self.duels
                                .dueling(player.number)
                                .then_some(duel::DUEL_GAME_MODE)
                        })
                        .map(nw_formats::objectstream::lowercase_crc32),
                },
                trading: self.trading(player.number),
                road_share: f64::from(self.ground.road_share(server_at.x, server_at.y)),
                gather: gathering::cage_gather(open_gathers, player.number),
                encumbrance,
            })
            .unwrap_or_default();
        // The key whose input holds the block or aim pace ([`crate::camera::RightClick::of`]).
        let right_click = crate::camera::RightClick::of(self.hand_stance(entity));
        let mut player = self.world.get_mut::<Player>(entity)?;
        let with_solids = player
            .solids
            .clone()
            .map(|solids| LevelGround::new(&*self.ground, solids));
        let level: &dyn Ground = match &with_solids {
            Some(ground) => ground,
            None => &*self.ground,
        };
        // The mobs' capsules stop the body as the client's ([`Self::character_bodies_near`]).
        let ground = AmongCharacters {
            ground: level,
            characters: &characters,
            player_height_m: player.tracked.capsule_shape().height_m(),
        };
        let held = player
            .camera_held_until_ms
            .is_some_and(|until| now_ms < until);
        // The weapon in the hand and whether it is out ([`HandWeapon`]): the runner's tags and
        // the body read them.
        let mut weapon = player
            .gear
            .as_ref()
            .and_then(|gear| HandWeapon::of(&combat, gear));
        let mut swaps = 0_usize;
        if let Some(load) = player
            .gear
            .as_ref()
            .and_then(|gear| self.content.equip_load(gear.worn_in(&EQUIP_LOAD_SLOTS)))
        {
            player.tracked.set_equip_load(load);
        }
        // A held `NoSprint` effect (130 status effect rows) turns the sprint into a run, and so
        // do the running fragments' moves markers ([`HandWeapon`] below, per record).
        let effect_no_sprint = player
            .status_effects
            .control(&self.content.status_effects)
            .no_sprint;
        // A held jump pad effect (a pad's level area, a capture the flag pad) scales the next
        // jump, as the client's jump state scales its root motion ([`nw_sim_core::JumpScale`]).
        let jump_pad = player
            .status_effects
            .jump_modifier(&self.content.status_effects)
            .map(nw_sim_core::JumpScale::of);
        player.tracked.set_jump_pad(jump_pad);
        if player.tracked.position() != server_at {
            // The server kept the player at its last good place (a refused move; a placement
            // puts the tracked body there too). A body in the air goes on in its jump or fall
            // from there: stood on a floor, it ended its fall in each refused record, and the
            // client took `Fall` and the landing over again and again (fall helper 2026-12-12:
            // a run off a ledge flipped `Fall` and `Sprint_Start` in each record; retail falls
            // never flip, seqmine `attackseq3`).
            if player.tracked.is_lifted() {
                let carried = player.tracked.carried();
                player.tracked.go_on_as(carried, server_at);
            } else {
                player.tracked.stand_at(server_at);
            }
        }
        let mut next = None;
        let mut walked = Vec::new();
        let mut came_to_rest = None;
        let mut read_any = false;
        // The records of the player's first input on this sim are its history ([`InputTime`]).
        let first_input = player.input_time.at_ms.is_none();
        // The newest record past the server's time: its counter and frame time.
        let mut clock_ahead = None;
        for (record, seen) in records.iter().zip(views).rev() {
            // A drawn weapon with the pad's strafe camera on strafes the stick as the keys
            // strafe (Inferred from the setting, `g_PlayerSetting_StrafeCamera_Alternate`;
            // the body faces the camera with a drawn weapon, `nw_sim_core::Character::set_faces_camera`);
            // with the setting off, the unchanged client's, the stick runs where it points.
            let stick_strafes = weapon.is_some_and(|weapon| weapon.drawn)
                && self.cage_runner.setting_on(
                    player.slayer.settings(),
                    nw_sim_core::cage_runner::GAMEPAD_STRAFE_SETTING,
                );
            let Some(mut input) =
                crate::camera::track_input(record, seen, stick_strafes, right_click)
            else {
                // Test builds only: a point-only input (`ClientInputMsg::position`) puts the body
                // at its camera point in one step (a test's handoff, border crossing or resume).
                #[cfg(any(test, feature = "test-util"))]
                if let Some(camera) = seen.camera {
                    read_any = true;
                    if !held {
                        player.tracked.stand_at(camera);
                        walked.push(camera);
                        next = Some(camera);
                    }
                }
                continue;
            };
            let counter = record.u16_after_mask;
            if player
                .input_counter
                .is_some_and(|last| !attack::counter_is_newer(counter, last))
            {
                continue;
            }
            player.input_counter = Some(counter);
            // The frame time a record names is the client's word: it is cut to the longest
            // frame of the input, and a record whose frame is past the server time that passed
            // is written down. The record still moves the body: the movement comes first, and
            // the checks that act on this line follow it (the project owner's order).
            input.character.dt_s = input.character.dt_s.clamp(0.0, MAX_INPUT_FRAME_S);
            if !player
                .input_time
                .spend(input.character.dt_s, now_ms, INPUT_TIME_KEPT_S)
            {
                tracing::info!(
                    player = player.number,
                    counter,
                    frame_s = input.character.dt_s,
                    "input record past the server's time"
                );
                if !first_input {
                    clock_ahead = Some((counter, input.character.dt_s));
                }
            }
            player.input_clock_ms = Some(input_clock_after(
                player.input_clock_ms,
                input.character.dt_s,
                now_ms,
            ));
            read_any = true;
            // The attack key draws a sheathed weapon from its own record on too
            // ([`Gear::draw_to_attack`]), every weapon alike. Observed (client trace 2026-12-03
            // 01:09:37 UTC, a sheathed flail with a shield): the client played the press start
            // and the light of the flail with its shield (`1318`, `3121`) in the press record;
            // ours sent the ones of no weapon (`3252`, `460`), as the hand was empty until the
            // attack input that followed, and the client took them back 12 times. A bow or a
            // gun draws into its hip shot so too (retail presses with the weapon sheathed and no
            // sheathe playing: the first own state after the press, 30 to 83 ms on, started the
            // hip shot with no unsheathe for 6 of 6 blunderbuss presses, `33/97`, 3 of 3 bow
            // presses, `33/4720`, and 1 of 1 musket press, `33/74`).
            if record.attack_pressed()
                && !held
                && player
                    .gear
                    .as_ref()
                    .is_some_and(|gear| gear.drawn().is_none())
                && let Some(weapon) = weapon.as_mut()
            {
                weapon.drawn = true;
            }
            // The body takes the record before the slayer state reads its posture: a crouch or
            // prone toggle shows in the state of its own record. Observed (client trace
            // 2026-12-02 11:13:21 UTC): the client played the crouch in the toggle's record;
            // ours started it one record later, the client took the state between as "standing"
            // and the two flipped for half a second. The inventory's view moves no body.
            // A dodge press the stamina refuses moves no body ([`stamina::Stamina::may_dodge`]):
            // the client's `Dodge` does not start. Observed (live 2026-12-03 17:21:48 UTC, a flail
            // and shield, records 6214 and 6246): the client stood exhausted at the presses and
            // ours rolled, 1.4 m away from it.
            if input.character.intent.dodge && !player.stamina.may_dodge() {
                input.character.intent.dodge = false;
            }
            // The runner reads the tick's input before the body moves (eliminating the
            // one-record lag between body speed/state and ActionList transitions).
            let body_turn_deg = cage::runner_facing_yaw(&player, record)
                .zip(seen.view)
                .map_or(0.0, |(facing, view)| {
                    (view.yaw - facing).to_degrees().rem_euclid(FULL_TURN_DEG)
                });
            // The weapon keys, the swap weapon key and the sheathe key draw, swap and sheathe
            // through the player's own actions (`playeractions_sheathe.actionlist`), as every
            // other action that moves the hand: the gear takes the hand they leave in their
            // record ([`Gear::take_hands`]). Retail (1,221 ledgers): the own state of the key's
            // record showed the new weapon for 967 of 1,274 first weapon keys, 837 of 1,276
            // second weapon keys and 328 of 508 swap weapon keys pressed out of a hit reaction.
            let actions_started = Instant::now();
            let (plays, hand_move) = cage::step(
                &self.cage_runner,
                (&combat, &self.content),
                &mut player,
                (
                    record,
                    own_state_counter(self.settings.own_state_lead, counter),
                    input.character.dt_s,
                ),
                (
                    body_turn_deg,
                    weapon.is_some_and(|weapon| weapon.drawn),
                    health,
                ),
                level,
                (now_ms, self.server_ms),
            );
            input_part(InputPart::MoveActions, actions_started);
            let checks_started = Instant::now();
            if hand_move != HandMove::Kept {
                weapon = player
                    .gear
                    .as_ref()
                    .and_then(|gear| HandWeapon::of(&combat, gear));
                tracing::debug!(player = player.number, counter, ?hand_move, "hand moved");
            }
            if hand_move == HandMove::Swapped {
                swaps += 1;
            }
            // The sheathe key's record: what the runner ran on the press and where the hand went,
            // so a late sheathe is read against the action list's rules (live 2026-12-12: the
            // weapon went away 2 to 3 s after the key, and the log held no key press).
            if record.sheathe_pressed() {
                tracing::debug!(
                    player = player.number,
                    counter,
                    weapon_drawn = weapon.is_some_and(|w| w.drawn),
                    ?hand_move,
                    running = ?self.cage_runner.running(player.slayer.cage_state()),
                    "sheathe key"
                );
            }
            // One line per record: the layers the runner plays, the actions it runs (an ability
            // step marked: an action with no layer, such as the void blade's `Blade_Active`, shows
            // only here) and weapon state, so a live try's log sets them against the client's
            // own plays, with the camera's turn from the body that the runner's character-relative
            // tests read and the facing entry it gave the body (its action's place and install
            // clock, the activity's place, the turn rate and the aim).
            tracing::debug!(
                player = player.number,
                counter,
                body_turn_deg,
                facing = ?player.tracked.action_facing(),
                weapon_item = player
                    .gear
                    .as_ref()
                    .and_then(gear::Gear::main_weapon)
                    .map(|(item, _)| item),
                weapon_drawn = weapon.is_some_and(|w| w.drawn),
                tags = ?player.slayer.cage_tags(),
                running = ?self.cage_runner.running(player.slayer.cage_state()),
                plays = ?plays
                    .iter()
                    .map(|play| (play.layer, play.state, play.sequence, play.fragment.as_str()))
                    .collect::<Vec<_>>(),
                "runner layers"
            );
            // The unstuck's kneel holds the body (live 2026-12-09 02:14 UTC, patched client
            // trace: the client stood still through the kneel while ours walked it 4 m by the
            // keys, and the corrections pulled the client after it).
            if self
                .cage_runner
                .runs(player.slayer.cage_state(), KNEEL_ACTION)
            {
                input.character.intent = input.character.intent.without_moves();
            }
            // An ability's aim view (Penetrating Shot's aim, Rain of Arrows' targeting) moves the
            // camera to its own boom with no right-click ([`abilities::AbilityRun::aims`]), and
            // walks the body: the game's `Stand_Walk` row (1.65 m/s) holds with the
            // `AimDownSightsAbility` mark as with the walk key.
            let ability_aims = player.abilities.aims();
            input.character.intent.walk |= ability_aims;
            // The body takes the posture the lists' `ToggleCrouch` and `ToggleProne` set, not
            // the key: their gates hold the press (live 2026-12-12: a crouch key pressed with
            // the inventory open crouched the body alone, and it ran at the crouch pace,
            // 2.5 m/s, for minutes while the client stood and ran).
            input.character.intent = input
                .character
                .intent
                .toward_posture(player.tracked.posture(), player.slayer.desired_posture());
            // The body jumps when the lists' jump action runs, not on the key ([`JUMP_ACTIONS`]).
            input.character.intent.jump &= JUMP_ACTIONS
                .iter()
                .any(|action| self.cage_runner.runs(player.slayer.cage_state(), action));
            // A drawn weapon faces the camera: the body strafes, and the automatic step-up
            // climbs only what it moves into facing it ([`nw_sim_core::Character::set_faces_camera`]).
            player
                .tracked
                .set_faces_camera(weapon.is_some_and(|weapon| weapon.drawn));
            // The right-click blocks while the lists' block action runs
            // ([`BLOCK_ACTIONS`]): the body drops to the block pace.
            let blocking = BLOCK_ACTIONS
                .iter()
                .any(|action| self.cage_runner.runs(player.slayer.cage_state(), action));
            player.tracked.set_blocks_not_aims(blocking);
            // The base layer's `Idle` stands a body with no movement key.
            let base_idle = self
                .cage_runner
                .runs(player.slayer.cage_state(), IDLE_ACTION);
            player.tracked.set_base_idle(base_idle);
            // The runner's traversal action (`Vault`, `Mantle`, `StepUp`) climbs the body over the
            // obstacle its `IfTraversal` read, with the clip it plays: the body follows the
            // action, as the client's own does (client trace `test-20261208f` record 61454: the
            // client played `Mantle_Low` where ours ran `Jump`, its `IfTraversal` unanswered).
            let traversal = TRAVERSAL_ACTIONS
                .iter()
                .find(|(action, _)| self.cage_runner.runs(player.slayer.cage_state(), action))
                .map(|&(_, traversal)| traversal);
            let clip = plays
                .iter()
                .find_map(|play| nw_sim_core::TraversalClip::of(&play.fragment))
                .unwrap_or_default();
            player.tracked.set_traversal(traversal, clip);
            // A side sprint turned back slides by the turn clip's root, as the client's does.
            player
                .tracked
                .set_sprint_180_root(self.cage_runner.sprint_180_root());
            // A side reversal slides by the turn clip from the record its 180 starts
            // ([`nw_sim_core::Character::set_sprint_180_turns`]).
            let sprint_180_turns = nw_sim_core::cage_runner::SIDE_SPRINT_180_ACTIONS
                .iter()
                .any(|action| self.cage_runner.runs(player.slayer.cage_state(), action));
            player.tracked.set_sprint_180_turns(sprint_180_turns);
            // The running fragments' `ForceStrafeNav`, `ForceWalk` and ability aim view hold the
            // body in the strafe, with no sprint, as the client's own ([`abilities::AbilityRun`]).
            // An ability's aim view holds the strafe as `ForceStrafeNav` does: the game's
            // `Sprint_Start` needs no `AimDownSights`, its `Stand_Walk` speed row holds with the
            // `AimDownSightsAbility` mark (`playeractions_sprint.actionlist`,
            // `playeractions_nav.actionlist`). Client trace 2026-12-04 01:28:07 to 01:28:10 UTC
            // (Penetrating Shot's aim, records 8200 to 8283): the client moved in
            // `Strafe_Bow_PenetratingAim` (`1103`) where ours sent `Sprint_Start_Bow` (`2085`), and
            // took ours back every third record.
            let force_walk = player.abilities.force_walks();
            let no_sprint =
                effect_no_sprint || player.abilities.strafes() || force_walk || ability_aims;
            player.tracked.set_no_sprint(no_sprint);
            player.tracked.set_force_walk(force_walk);
            input_part(InputPart::MoveChecks, checks_started);
            let body_started = Instant::now();
            // Every record moves the body, the inventory open or not. Observed (local live
            // 2026-12-10 15:26:29.159 to 15:26:31.199 UTC, client trace counters 15057 to
            // 15117): with the inventory open the client kept its forward key, played `Sprint`
            // and moved; ours stepped no record for 2.05 s and pulled the client back to its
            // place about every 0.27 s.
            crate::tail_trace::input_record();
            let tracked = player
                .tracked
                .record(input, &ground, self.settings.ocean_level_m);
            input_part(InputPart::MoveBody, body_started);
            // The inventory camera swings round to the front of the body: its view is not the
            // player's look. Its look in the next own state turned the player at once, and the
            // client closed the inventory or the loot 40 to 60 ms after it opened (run 17).
            // Retail's first own states after an open kept the rotation; it turned only from
            // 200 ms on, in small steps (newchar 2026-09-18, the open at 1792695864606:
            // `rotation` 46e4, 46de, 46d5, ... 4603 over 450 ms). The hold keeps the view, the
            // facing and the camera.
            if !held {
                player.view = seen.view;
                player.facing = player.facing.after(
                    input.character.intent,
                    input.character.yaw,
                    seen.view.map(|view| view.yaw),
                    player.tracked.attack_yaw(),
                );
                player.camera = seen.camera;
            }
            if let Some(aim) = record.row_3_position {
                let at = Position {
                    x: aim.x,
                    y: aim.y,
                    z: aim.z(),
                };
                player.aim = Some((at, now_ms));
            }
            let intent = input.character.intent;
            // One line per record: the client's keys and actions against the server's body
            // (live 2026-11-17: other players saw each other at the wrong place and with the
            // wrong animations), the record's camera and view (the aim's ray), and the
            // record's input words, so a test can replay a live run's inputs as they came (live
            // 2026-11-19: the bow abilities' replay had to rebuild most input bits from the
            // other fields), its mask and its scaled stick bytes (live 2026-11-22: a game pad
            // player's records read no stick and no move keys while the player walked), and the
            // record's frame time and the weapon in hand, so a replay of the player's script
            // runner knows them (design note `2026-12-01-server-led-movement-rules.md`, section 35),
            // and its record flags (the runner's game pad and camera lock tests read them).
            // The camera and the view are the record's own: a log without the view in aimed
            // records holds no aim (2026-12-03: 906 aimed records of a live play with a bow).
            // The server body's velocity and its ground gap to the record's camera go next to
            // its place: the record holds no place of the client's own body (its fields), so a
            // rubber band is read against the client trace's body at the same counter (live
            // 2026-12-12: three rollbacks whose size the log could not tell).
            let body_velocity = player.tracked.velocity();
            tracing::debug!(
                player = player.number,
                counter,
                frame_s = input.character.dt_s,
                weapon_item = player
                    .gear
                    .as_ref()
                    .and_then(Gear::main_weapon)
                    .map(|(item, _)| item),
                weapon_drawn = weapon.is_some_and(|weapon| weapon.drawn),
                weapon_shield = player.gear.as_ref().is_some_and(Gear::held_shield),
                forward = intent.forward,
                right = intent.right,
                stick = ?intent.stick,
                jump = intent.jump,
                dodge = intent.dodge,
                block = intent.block,
                attack = ?record.attack_key(),
                action = ?record.slayer_input(),
                body = ?tracked.position,
                body_velocity = ?body_velocity,
                body_speed_mps = body_velocity[0].hypot(body_velocity[1]),
                camera = ?seen.camera,
                camera_gap_m = seen
                    .camera
                    .map(|camera| camera.horizontal_distance(tracked.position)),
                view_yaw = seen.view.map(|view| view.yaw),
                view_pitch = seen.view.map(|view| view.pitch),
                inputs = ?record.slots.values,
                mask = record.mask,
                flags = record.bit_0,
                stick_bytes = ?record.slots.bytes,
                "input record"
            );
            // The server's place wins. A client whose own states are not numbered with its input
            // counter never takes the server's place by itself, so the server gives it the
            // body's place each time the body comes to rest after a move. The rule reads the
            // server's own body only, no client data.
            if tracked.on_floor && player.stop_sync.came_to_rest(tracked.position) {
                came_to_rest = Some(tracked.position);
            }
            // The body stands where the server put it: its floor is a walked one.
            if tracked.on_floor {
                walked.push(tracked.position);
            }
            next = Some(tracked.position);
        }
        if let Some((counter, frame_s)) = clock_ahead {
            self.note_suspect(
                entity,
                anti_cheat::Suspect::ClockAhead,
                || serde_json::json!({ "counter": counter, "frame_s": frame_s }),
                now_ms,
            );
        }
        // A swap from one drawn weapon to another fires the player's `OnWeaponSwap` passives.
        for _ in 0..swaps {
            self.run_own_passives(
                entity,
                (
                    nw_content::passive_abilities::Trigger::WeaponSwap,
                    passives::EventCause::default(),
                ),
                now_ms,
            );
        }
        // The inventory camera's point-only records move no body; a record with keys moved it.
        if held && read_any && next.is_none() {
            return Some((Ok(GroundCheck::Checked), server_at));
        }
        let next = next?;
        for at in walked {
            self.walked_floor.walked(at);
        }
        if let Some(to) =
            came_to_rest.filter(|_| self.settings.own_state_lead != OWN_STATE_LEAD_RETAIL)
        {
            self.place_player(entity, to, None, Placement::Stand, now_ms);
        }
        self.sheathe_in_deep_water(entity, next, now_ms);
        // Retail sends the lock id on row 3 of the newest input while the lock is held, including
        // movement records that are not an attack.
        if let Some(target) = records.first().and_then(InputRecord::lock_target)
            && let Some(mut vitals) = self.world.get_mut::<Vitals>(entity)
        {
            vitals.set_lock_target(Some(target));
        }
        let place_started = Instant::now();
        let result = self.move_to(connection, next, now_ms);
        if let Some(footing) = self.footing_of(entity)
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            player.footing = footing;
        }
        input_part(InputPart::MovePlace, place_started);
        Some((result, next))
    }

    /// The ground and water under player `entity`'s body where the server has it, over its
    /// ground with the solids shown to it ([`Footing`]): what its next own state tells its
    /// client when it changed.
    fn footing_of(&self, entity: Entity) -> Option<Footing> {
        self.over_player_ground(entity, |ground, at, sea_level_m| {
            Footing::of(ground, at, sea_level_m)
        })
    }

    /// Whether player `entity` is in deep water: its body's feet are at the swim height of the
    /// water there or under it, the rule of its body's swim
    /// ([`nw_sim_core::character::swim_floor_at`]).
    fn in_deep_water(&self, entity: Entity) -> bool {
        self.over_player_ground(entity, |ground, at, sea_level_m| {
            nw_sim_core::character::swim_floor_at(ground, at.x, at.y, sea_level_m)
                .is_some_and(|swim_floor| at.z <= swim_floor)
        })
        .unwrap_or(false)
    }

    /// `look` at player `entity`'s body where the server has it, over its ground with the
    /// solids shown to it, with the sea level.
    fn over_player_ground<T>(
        &self,
        entity: Entity,
        look: impl FnOnce(&dyn Ground, Position, f32) -> T,
    ) -> Option<T> {
        let at = self.world.get::<Body>(entity)?.motion.position();
        let solids = self.world.get::<Player>(entity)?.solids.clone();
        let sea_level_m = self.settings.ocean_level_m;
        Some(match solids {
            Some(solids) => look(&LevelGround::new(&*self.ground, solids), at, sea_level_m),
            None => look(&*self.ground, at, sea_level_m),
        })
    }

    /// The server puts player `entity` at `to` at `now_ms`, facing `facing` when given: its
    /// next own state moves its client there ([`OwnTeleport`]), a push on it ends, and its body
    /// lands as `placement` says. The last grounded place is the new one when it stands there,
    /// none when it drops: a later move back never goes to where it stood before (live
    /// 2026-11-07: refused moves after a fast travel put the player back at the shrine it left).
    /// Each placement is a pull of the client: one debug line names it, its gap and the code
    /// that asked for it.
    #[track_caller]
    fn place_player(
        &mut self,
        entity: Entity,
        to: Position,
        facing: Option<f32>,
        placement: Placement,
        now_ms: u64,
    ) {
        if let Some(player) = self.world.get::<Player>(entity) {
            let from = player.tracked.position();
            tracing::debug!(
                player = player.number,
                from = ?from,
                to = ?to,
                gap_m = from.horizontal_distance(to),
                rise_m = to.z - from.z,
                placement = ?placement,
                caller = %std::panic::Location::caller(),
                "server placed player"
            );
        }
        if let Some(mut body) = self.world.get_mut::<Body>(entity) {
            body.motion = Motion::new(to, now_ms, &self.settings.limits);
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.moved = true;
            player.move_facing = facing;
            player.push = None;
            player.refused_since_ms = None;
            match placement {
                Placement::Stand => {
                    player.tracked.stand_at(to);
                    player.last_grounded = Some(to);
                }
                Placement::Drop => {
                    player.tracked.drop_at(to);
                    player.last_grounded = None;
                }
            }
        }
        self.note_placement(entity, now_ms);
        // The social service hears the new place at once, before the client's next voice call:
        // the save round's update comes up to its interval later. Live 2026-12-08: after a
        // recall the 405 listed the channels of the place before it, the service refused their
        // joins near the new place, and the client showed its voice channel failure.
        let sim = self.me.id.clone();
        if let Some(view) = self.social_player_of(entity, &sim) {
            self.social_inputs.push(nw_bus::SocialInput::Updated(view));
        }
    }

    /// Removes a player.
    pub fn leave(&mut self, connection: &ConnectionRef) -> Option<Departure> {
        let entity = *self.by_connection.get(connection)?;
        if let Some(player) = self.world.get::<Player>(entity) {
            let at = player.tracked.position();
            tracing::info!(
                target: PLAY_TARGET,
                player = player.number,
                x = at.x,
                y = at.y,
                z = at.z,
                "left"
            );
        }
        // A leave of a running arena match bars the queue: the saved departure holds it.
        self.arena_left_sim(entity);
        // An expedition keeps the player's place offline until it comes again.
        self.expedition_went_offline(entity);
        self.keep_held_credits(entity);
        let departure = self.departure(entity);
        self.remove_player(connection, entity);
        departure
    }

    /// Takes the player `entity` of `connection` out of this world, with its tutorial.
    fn remove_player(&mut self, connection: &ConnectionRef, entity: Entity) {
        self.by_connection.remove(connection);
        if let Some(number) = self.world.get::<Player>(entity).map(|player| player.number) {
            nw_messages::release_raw_id(self.raw_ids, number);
            self.quests.remove(&number);
            self.economy_left(number);
            if let Some(tutorial) = self.tutorials.remove(&number) {
                tutorial.end(&mut self.mobs);
            }
        }
        self.queue_left_sim(entity);
        self.arena_left_sim(entity);
        self.expedition_left_sim(entity);
        self.despawn_camp(entity);
        self.despawn_houses(entity);
        self.world.despawn(entity);
    }

    /// Removes every player of a gateway.
    pub fn leave_gateway(&mut self, gateway: &BusId) -> Vec<Departure> {
        let connections: Vec<ConnectionRef> = self
            .by_connection
            .keys()
            .filter(|connection| connection.gateway == *gateway)
            .cloned()
            .collect();
        self.leave_all(&connections)
    }

    /// Removes a player that this sim took by the handoff `handoffs` that the sender `giver`
    /// then cancelled. The sender kept the player, so nothing is saved here; the quest events
    /// the player got here go back to it ([`quest_credit`]). A player of another attempt stays.
    /// Returns whether it was removed.
    pub fn cancel(&mut self, connection: &ConnectionRef, handoffs: u64, giver: &BusId) -> bool {
        let Some(&entity) = self.by_connection.get(connection) else {
            return false;
        };
        let attempt = self
            .world
            .get::<Player>(entity)
            .filter(|player| player.handoffs == handoffs)
            .map(|player| player.number);
        if let Some(number) = attempt {
            self.return_taken_credits(number, giver);
            self.remove_player(connection, entity);
        }
        attempt.is_some()
    }

    /// The answer to the handoff of the player of `connection` at `now_ms`: `taker` is the sim
    /// that took it, `None` when the target refused or did not answer. The quest events the
    /// player held while frozen go with it ([`quest_credit`]).
    pub fn handoff_done(
        &mut self,
        connection: &ConnectionRef,
        taker: Option<&BusId>,
        now_ms: u64,
    ) -> HandoffEnd {
        let Some(&entity) = self.by_connection.get(connection) else {
            return HandoffEnd::Gone;
        };
        let Some(number) = self.world.get::<Player>(entity).map(|player| player.number) else {
            return HandoffEnd::Gone;
        };
        if taker.is_some() {
            self.release_held_credits(number, taker, now_ms);
            self.remove_player(connection, entity);
            return HandoffEnd::Moved;
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.frozen = false;
            player.no_handoff_before_ms = now_ms.saturating_add(self.settings.handoff_retry_ms);
        }
        self.release_held_credits(number, None, now_ms);
        HandoffEnd::Kept
    }

    /// Takes a new cell table. When it does not name this sim with its generation, the sim owns
    /// no cell and every player leaves (M5 spec section 3.6); their departures are returned.
    ///
    /// # Errors
    ///
    /// Returns [`TableError::WrongSize`] for a table that does not fit the level; the last table
    /// stays.
    pub fn set_table(&mut self, table: &CellTable) -> Result<Vec<Departure>, TableError> {
        if self.applied_table.as_ref() == Some(table) {
            return Ok(Vec::new());
        }
        let departures = self.apply_table(table)?;
        self.applied_table = Some(table.clone());
        Ok(departures)
    }

    /// Applies the new cell table `table` ([`SimWorld::set_table`]).
    fn apply_table(&mut self, table: &CellTable) -> Result<Vec<Departure>, TableError> {
        if self.instance_sim {
            // An instance sim owns its instance's spawns (its whole level, or the frame of an
            // instance on a part of the open world); from the table it needs only the
            // open-world sims its exits hand players to (looked up at each exit).
            self.spawn_instance_mobs(false);
            return Ok(Vec::new());
        }
        if self.is_tutorial() {
            // A tutorial sim owns its whole private level and is in no open-world table; from the
            // table it needs only the sim its exit hands players to.
            self.mob_changes.add(self.mobs.set_cells(|_| true));
            self.recheck_timed_spawns();
            self.exit_targets = StartBeach::ALL
                .into_iter()
                .filter_map(|beach| Some((beach, owner_in(table, beach.start())?)))
                .collect();
            return Ok(Vec::new());
        }
        let bounds = self.settings.bounds;
        let grid = CellGrid::new(bounds.max_x, bounds.max_y, table.cell_size_m)
            .ok()
            .filter(|grid| grid.columns() == table.columns && grid.rows() == table.rows)
            .ok_or(TableError::WrongSize)?;
        let owners =
            CellOwners::from_cells(grid, table.owners.clone()).ok_or(TableError::WrongSize)?;
        let me = table
            .sims
            .iter()
            .position(|slot| *slot == self.me)
            .and_then(|index| u16::try_from(index).ok());
        let Some(me) = me else {
            self.cells = None;
            self.mob_changes.add(self.mobs.set_cells(|_| false));
            self.drop_foreign_gm();
            let everyone: Vec<ConnectionRef> = self.by_connection.keys().cloned().collect();
            return Ok(self.leave_all(&everyone));
        };
        self.mob_changes.add(
            self.mobs
                .set_cells(|position| owners.owner_at(position) == Some(me)),
        );
        self.recheck_timed_spawns();
        self.cells = Some(Cells {
            owners,
            sims: table.sims.clone(),
            me,
        });
        self.drop_foreign_gm();
        Ok(Vec::new())
    }

    /// The ghosts of another sim, received at `now_ms`; positions that are not finite are left
    /// out.
    pub fn set_ghosts(&mut self, from: &BusId, entities: Vec<Ghost>, now_ms: u64) {
        if *from == self.me.id {
            return;
        }
        let entities = entities
            .into_iter()
            .filter(|ghost| ghost.position.is_finite())
            .map(|ghost| ReceivedGhost {
                entity: ghost.entity,
                position: Position::from(ghost.position),
                mob: ghost.mob,
                player: ghost.player,
            })
            .collect();
        self.ghosts.insert(
            from.clone(),
            ReceivedGhosts {
                received_ms: now_ms,
                entities,
            },
        );
    }

    /// Holds the owner's raw id of each ghost in `gde_refs` (another sim's
    /// [`nw_bus::Ghosts::gde_refs`]),
    /// so this sim's clients see the entity by the same id. A ghost whose owner gave it a new id
    /// (a respawn) gets a new card in every view.
    pub fn adopt_ghost_ids(&mut self, gde_refs: &[(u64, [u8; nw_messages::RAW_ID_LEN])]) {
        for &(entity, gde_ref) in gde_refs {
            match nw_messages::adopt_raw_id(self.raw_ids, entity, gde_ref) {
                Ok(adopted) => {
                    self.ghost_ids.insert(entity);
                    if adopted == Adopted::Renewed {
                        self.recard(entity);
                    }
                }
                Err(refusal) => tracing::warn!(entity, %refusal, "ghost id not adopted"),
            }
        }
    }

    /// Releases the ids of the ghosts that no other sim sends any more, unless the entity is this
    /// sim's own now (a player it took).
    fn release_ghost_ids(&mut self) {
        let sent: HashSet<u64> = self
            .ghosts
            .values()
            .flat_map(|ghosts| &ghosts.entities)
            .map(|ghost| ghost.entity)
            .collect();
        let gone: Vec<u64> = self
            .ghost_ids
            .iter()
            .copied()
            .filter(|entity| !sent.contains(entity))
            .collect();
        for entity in gone {
            self.ghost_ids.remove(&entity);
            let own = self.mobs.health(entity).is_some()
                || self
                    .world
                    .query::<&Player>()
                    .iter(&self.world)
                    .any(|player| player.number == entity);
            if !own {
                nw_messages::release_raw_id(self.raw_ids, entity);
            }
        }
    }

    /// The ids of the mobs that left end with them; a respawned mob is a new spawn with a new
    /// id, and every client that had its old card stops that slot and gets a new card (GDE id
    /// note, "Dynamic entities": retail gave 654 respawns a new `GdeRef` and card, and never
    /// showed a dead mob's id alive again). A mob that fell asleep starts a new timeline: when a
    /// player comes near again it plays `Spawn` ([`crate::mobs::Mobs::take_slept`]).
    fn end_mob_ids(&mut self) {
        for entity in self.mobs.take_left() {
            nw_messages::release_raw_id(self.raw_ids, entity);
        }
        for entity in self.mobs.take_respawned() {
            nw_messages::renew_raw_id(entity);
            self.recard(entity);
        }
        for entity in self.mobs.take_slept() {
            self.mob_timelines.forget(entity);
        }
    }

    /// Sends each slice trigger a mob ran (3135) to every client that has the mob's card
    /// (Inferred: the captures hold one client each, so whether retail sends it to all of them is
    /// Unknown; oquests triggers note, section 1.3).
    fn send_mob_triggers(&mut self) {
        let triggers = self.mobs.take_triggers();
        if triggers.is_empty() {
            return;
        }
        let viewers: Vec<(ConnectionRef, Vec<u64>)> = self
            .world
            .query::<&Player>()
            .iter(&self.world)
            .map(|player| {
                (
                    player.connection.clone(),
                    player.slots.assigned().keys().copied().collect(),
                )
            })
            .collect();
        for (mob, trigger) in triggers {
            let address = TriggerAddress {
                child: trigger.child,
                component: trigger.component,
            };
            let message =
                ServerMessage::SyncExecuteEntities(SyncExecuteEntitiesMsg::of(address, mob));
            for (connection, shown) in &viewers {
                if shown.contains(&mob) {
                    self.send_reliable(connection.clone(), &message);
                }
            }
        }
    }

    /// Every client that has a card of `entity` stops its slot and gets a new card in a new slot,
    /// with the entity's views shown afresh.
    fn recard(&mut self, entity: u64) {
        let mut query = self.world.query::<&mut Player>();
        for mut player in query.iter_mut(&mut self.world) {
            player.slots.restart(entity);
        }
        self.mob_timelines.forget(entity);
        self.mob_health_shown.remove(&entity);
        self.look_targets.remove(&entity);
        self.boss_phases_shown.remove(&entity);
        self.invulnerable_shown.remove(&entity);
    }

    /// The ghost `entity` and the sim it belongs to.
    fn ghost(&self, entity: u64) -> Option<(&BusId, ReceivedGhost)> {
        self.ghosts.iter().find_map(|(owner, ghosts)| {
            ghosts
                .entities
                .iter()
                .find(|ghost| ghost.entity == entity)
                .map(|ghost| (owner, *ghost))
        })
    }

    /// The admin snapshot: every player of this sim, every awake mob, and mobs by state (admin
    /// tools spec section 5).
    pub fn snapshot(&mut self) -> (Vec<SnapPlayer>, Vec<SnapMob>, [u32; MOB_STATES]) {
        let mut query = self.world.query::<(&Player, &Body, &Vitals)>();
        let players = query
            .iter(&self.world)
            .map(|(player, body, vitals)| {
                let at = body.motion.position();
                SnapPlayer {
                    entity: player.number,
                    name: player.name.clone(),
                    x: at.x,
                    y: at.y,
                    z: at.z,
                    dead: vitals.health.is_dead(),
                    frozen: player.frozen,
                    health: vitals.health.current(),
                    max_health: vitals.health.max(),
                    target_entity: None,
                }
            })
            .collect();
        let (mobs, counts) = self.mobs.snapshot();
        (players, mobs, counts)
    }

    /// Every awake mob of this sim and every mob ghost: entity number, position and state. An
    /// asleep mob has no player within its wake radius, so it is in no player's view or reach.
    pub(super) fn mob_states(&self) -> impl Iterator<Item = (u64, Position, MobGhost)> + '_ {
        self.ghost_mob_states().chain(self.mobs.awake_states())
    }

    /// The mob ghosts of the other sims: entity number, position and state.
    fn ghost_mob_states(&self) -> impl Iterator<Item = (u64, Position, MobGhost)> + '_ {
        self.ghosts
            .values()
            .flat_map(|ghosts| &ghosts.entities)
            .filter_map(|ghost| ghost.mob.map(|state| (ghost.entity, ghost.position, state)))
    }

    /// What the cell tables did to the mobs since the last call.
    pub fn take_mob_changes(&mut self) -> MobChanges {
        std::mem::take(&mut self.mob_changes)
    }

    /// What the players did that leaderboard stats count, since the last call.
    pub fn take_stat_events(&mut self) -> Vec<StatEvent> {
        std::mem::take(&mut self.stat_events)
    }

    /// Brain steps and player wake scans of the mobs since the start.
    pub const fn mob_work(&self) -> (u64, u64) {
        (self.mobs.brain_runs(), self.mobs.wake_scans())
    }

    /// Mobs by state.
    pub fn mob_counts(&self) -> [(MobState, usize); MobState::ALL.len()] {
        self.mobs.counts()
    }

    /// Ghosts of other sims.
    pub fn ghosts(&self) -> usize {
        self.ghosts
            .values()
            .map(|ghosts| ghosts.entities.len())
            .sum()
    }

    /// Every player's character and position, for the periodic save, with the items that
    /// changed since the last save.
    pub fn positions(&mut self) -> Vec<Departure> {
        self.positions_where(|_| true)
    }

    /// The departures of the players of `characters` with what changed since their last save
    /// ([`SimWorld::positions`]).
    pub fn positions_of(&mut self, characters: &[Uuid]) -> Vec<Departure> {
        self.positions_where(|character| characters.contains(&character))
    }

    /// The departures of the players whose character `picked` picks, with what changed since
    /// their last save.
    fn positions_where(&mut self, picked: impl Fn(Uuid) -> bool) -> Vec<Departure> {
        let saves = !self.is_tutorial();
        let quests = &self.quests;
        let now_ms = self.last_now_ms;
        let mut query = self.world.query::<(&mut Player, &Body)>();
        query
            .iter_mut(&mut self.world)
            .filter(|(player, _)| picked(player.character))
            .map(|(mut player, body)| {
                let items = player
                    .gear
                    .as_mut()
                    .filter(|_| saves)
                    .and_then(Gear::take_unsaved);
                let changed = saves && std::mem::take(&mut player.quests_unsaved);
                let saved_quests = changed.then(|| quests_of(quests, now_ms, &player));
                let progression = saves.then(|| player.take_unsaved_progression()).flatten();
                departure_of(&player, body, items, saved_quests, progression)
            })
            .collect()
    }

    /// Every player's departure with all its items, for the saves at shutdown.
    pub fn departures(&self) -> Vec<Departure> {
        self.by_connection
            .values()
            .filter_map(|entity| self.departure(*entity))
            .collect()
    }

    /// One tick: handoffs to start, ghost lists for other sims, a bundle for every player that
    /// is not frozen, and a `TimeSynchMsg` when one is due.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when a message cannot be encoded.
    pub fn tick(&mut self, now_ms: u64, server_time: u64) -> Result<TickOutput, MessageError> {
        self.last_now_ms = now_ms;
        let ghosts_started = Instant::now();
        let ttl = self.settings.ghost_ttl_ms;
        self.ghosts
            .retain(|_, ghosts| now_ms.saturating_sub(ghosts.received_ms) <= ttl);
        self.release_ghost_ids();
        self.answer_slow_activations(now_ms);
        let handoffs = self.start_handoffs(now_ms);
        let ghosts = self.ghosts_out();
        let ghost_seconds = ghosts_started.elapsed().as_secs_f64();
        let mobs_started = Instant::now();
        self.hold_timed_spawns(server_time);
        let mut swings = self.tick_mobs(now_ms);
        self.end_mob_ids();
        self.send_mob_triggers();
        swings.append(&mut self.scripted_swings);
        let intents = self.swings_landing(swings, now_ms, server_time);
        let mut mob_hits = self.mob_hits(intents, now_ms);
        mob_hits.extend(self.mob_shots_due(now_ms));
        mob_hits.extend(self.tick_gimmick_spawns(now_ms));
        let mob_seconds = mobs_started.elapsed().as_secs_f64();
        let gameplay_started = Instant::now();
        let mut groups = PartClock::new();
        let places: Vec<(u64, Position)> =
            self.mob_states().map(|(mob, at, _)| (mob, at)).collect();
        self.mob_trails.record(now_ms, places.into_iter());
        groups.play(PlayGroup::Trails);
        let mut player_attacks = self.player_swings_due(now_ms);
        groups.play(PlayGroup::Swings);
        self.tick_tutorials(now_ms);
        self.tick_territories(now_ms);
        self.tick_quests(now_ms);
        self.detect_quest_objects(now_ms);
        self.tick_events(now_ms);
        groups.play(PlayGroup::Quests);
        self.tick_boss_fights(now_ms);
        self.tick_linked_bosses(now_ms);
        self.tick_boss_phases();
        groups.play(PlayGroup::Bosses);
        self.tick_dungeon_script(now_ms);
        self.solve_puzzles_due(now_ms);
        self.tick_scripts(now_ms);
        groups.play(PlayGroup::Dungeon);
        self.drink_due(now_ms, server_time);
        self.tick_item_effects(server_time);
        self.tick_stamina(now_ms);
        self.server_ms = server_time;
        self.hold_jailed(now_ms);
        self.tick_day_phase();
        groups.play(PlayGroup::Effects);
        self.tick_pvp_flags(now_ms);
        self.tick_duels();
        self.tick_arena();
        self.tick_catacombs();
        self.tick_expedition_mode();
        self.tick_effect_areas();
        self.tick_afflictions();
        self.tick_war_fight();
        self.tick_control_points();
        self.tick_town_stations();
        self.tick_seasonal_spawns(now_ms);
        self.tick_invasion();
        player_attacks.extend(self.tick_turrets(now_ms));
        self.tick_queue();
        groups.play(PlayGroup::Modes);
        self.tick_afk(now_ms);
        self.tick_chatting(now_ms);
        self.tick_max_health();
        self.tick_status_effects(now_ms);
        self.tick_deaths_door(now_ms);
        self.tick_falls(now_ms);
        self.tick_mounts(now_ms);
        self.tick_quick_courses(now_ms);
        self.tick_hands(now_ms, server_time);
        self.tick_pushes(now_ms);
        groups.play(PlayGroup::Players);
        self.gathers_due(now_ms);
        self.bury_corpses(now_ms);
        self.bags.tick(now_ms);
        self.loot_rights_due(server_time);
        self.quest_cooldowns_due();
        self.crafts_due(now_ms);
        self.tick_fishing(now_ms);
        self.tick_music(now_ms);
        groups.play(PlayGroup::Gathering);
        player_attacks.extend(self.tick_abilities(now_ms));
        mob_hits.extend(self.take_spell_area_mob_hits());
        groups.play(PlayGroup::Abilities);
        self.tick_meta_achievements();
        self.tick_seasons();
        self.tick_travel(now_ms);
        self.tick_phasing();
        groups.play(PlayGroup::Misc);
        let gameplay_seconds = gameplay_started.elapsed().as_secs_f64();
        let bundles_started = Instant::now();
        let mut messages = self.take_messages();
        let bundled = self.bundles(now_ms, server_time)?;
        messages.extend(bundled.outgoing);
        messages.append(&mut self.after_bundles);
        let parts = TickParts {
            ghosts: ghost_seconds,
            mobs: mob_seconds,
            gameplay: gameplay_seconds,
            cards: bundled.cards_seconds,
            bundles: bundles_started.elapsed().as_secs_f64() - bundled.cards_seconds,
        };
        Ok(TickOutput {
            messages,
            handoffs,
            ghosts,
            mob_hits,
            player_attacks,
            deaths: std::mem::take(&mut self.deaths),
            script_log: self.take_script_log(),
            parts,
            bundle_members: bundled.members,
        })
    }

    /// Runs the mobs with the living players of this sim and the player ghosts of others; each
    /// mob reads the status effects held on it, and those its tree put on it join them.
    fn tick_mobs(&mut self, now_ms: u64) -> Vec<MobAttackIntent> {
        let mut seen: Vec<Seen> = Vec::new();
        let mut query = self.world.query::<(&Player, &Body, &Vitals)>();
        for (player, body, vitals) in query.iter(&self.world) {
            // A downed player stays a target: a mob's hit finishes it (retail `NH-MSQ-5.1`).
            if vitals.health.is_dead() && !vitals.downed() {
                continue;
            }
            seen.push(Seen {
                entity: player.number,
                position: body.motion.position(),
            });
        }
        let ghosts = self.ghosts.values().flat_map(|ghosts| &ghosts.entities);
        // A ghost player that died is no one's target either.
        for ghost in ghosts.filter(|ghost| {
            ghost.mob.is_none() && ghost.player.as_ref().is_none_or(|player| player.health > 0)
        }) {
            seen.push(Seen {
                entity: ghost.entity,
                position: ghost.position,
            });
        }
        self.share_mob_effects();
        let intents = self
            .mobs
            .tick(&seen, now_ms, &*self.mob_ground, self.settings.tick_threads);
        self.add_tree_statuses();
        self.cast_mob_spells(now_ms);
        intents
    }

    /// Starts the tutorial of player `number` at `now_ms`; without the quest in the content
    /// there is none, and the tutorial ends at its exit.
    fn start_tutorial(&mut self, number: u64, now_ms: u64) {
        let Some(quest) = self.content.tutorial_quest.clone() else {
            return;
        };
        let (mut tutorial, orders) = Tutorial::start(
            number,
            quest,
            &self.content.tutorial_level,
            &mut self.mobs,
            now_ms,
        );
        // The expansion is in the player's first achievement state.
        if let Some(bit) = self.achievement_rules.expansion() {
            tutorial.achievement(bit, now_ms);
        }
        if let Some(old) = self.tutorials.insert(number, tutorial) {
            old.end(&mut self.mobs);
        }
        self.carry_out(number, orders, now_ms);
    }

    /// Runs the tutorials with their players' positions.
    fn tick_tutorials(&mut self, now_ms: u64) {
        let numbers: Vec<u64> = self.tutorials.keys().copied().collect();
        for number in numbers {
            let position = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Body>(entity))
                .map(|body| body.motion.position());
            let alive = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Vitals>(entity))
                .is_some_and(|vitals| !vitals.health.is_dead());
            let (Some(position), Some(tutorial)) = (position, self.tutorials.get_mut(&number))
            else {
                continue;
            };
            tutorial.player_alive(alive);
            let mut orders =
                tutorial.tick(&mut self.mobs, &self.content.kill_types, position, now_ms);
            // Items the player already holds meet the item tasks that start later.
            let carried = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Player>(entity))
                .and_then(|player| player.gear.as_ref().map(Gear::carried))
                .unwrap_or_default();
            if let Some(tutorial) = self.tutorials.get_mut(&number) {
                orders.extend(tutorial.sync_held(&held_items(&carried), &mut self.mobs, now_ms));
            }
            self.carry_out(number, orders, now_ms);
            self.update_quest_tracker(number);
        }
    }

    /// The running quests of player `number`.
    fn quests_of_player(&self, number: u64) -> &[ActiveQuest] {
        self.quests.get(&number).map_or(&[][..], Vec::as_slice)
    }

    /// The journal of player `entity`'s client, made when it has none yet: its lists go on above
    /// the ones the client has, after the objectives the player finished.
    fn journal_of(player: &mut Player) -> &mut QuestTracker {
        let number = player.number;
        let shown = player.tracker_shown();
        let pin = player.auto_pin;
        let done: Vec<&str> = player.done_quests.iter().map(String::as_str).collect();
        let fresh = QuestTracker::new(number)
            .after(&done)
            .above(shown)
            .with_auto_pin(pin);
        player.quest.get_or_insert(fresh)
    }

    /// Gives the journal of player `number` its tutorial's or its quests' task lists; a quest
    /// that finished is completed, unless it waits for its turn-in at its NPC (retail: the
    /// client asks to complete it, 794, when the player talks to the NPC).
    fn update_quest_tracker(&mut self, number: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let lists: Vec<(String, Vec<TaskProgress>, bool)> =
            if let Some(tutorial) = self.tutorials.get(&number) {
                vec![(
                    TUTORIAL_OBJECTIVE.to_owned(),
                    tutorial.progress(),
                    tutorial.finished(),
                )]
            } else {
                self.quests_of_player(number)
                    .iter()
                    .map(|quest| {
                        let waits = quest.def.turn_in.is_some();
                        (
                            quest.def.id.clone(),
                            quest.run.progress(),
                            quest.run.finished() && !waits,
                        )
                    })
                    .collect()
            };
        if lists.is_empty() {
            return;
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            let journal = Self::journal_of(&mut player);
            for (objective, tasks, finished) in &lists {
                journal.update(objective, tasks.clone(), *finished);
            }
        }
        if self.tutorials.contains_key(&number) {
            return;
        }
        for (objective, _, finished) in &lists {
            if *finished {
                self.complete_quest(number, objective);
            }
        }
    }

    /// Player `number` accepts quest `objective` at an NPC (3772): it starts when the journal
    /// holds fewer quests of its kind than the kind's limit (`javelin.objectives-max-*`, the
    /// client checks the same limit before it asks). A quest the game starts by itself, as the
    /// next step of a chain, goes through [`SimWorld::start_quest`] and is never refused by a
    /// limit, so a full journal cannot break a chain.
    pub(crate) fn accept_quest(
        &mut self,
        number: u64,
        objective: &str,
        take: Option<MissionTake>,
        now_ms: u64,
    ) -> Result<(), QuestRefusal> {
        let def = self
            .content
            .quests
            .quest(objective)
            .ok_or(QuestRefusal::NoQuest)?;
        let faction = self
            .player_by_number(number)
            .and_then(|entity| self.world.get::<Player>(entity))
            .map_or(nw_content::factions::NO_FACTION, |player| {
                player.faction.faction
            });
        if !nw_content::factions::faction_requirement_met(def.required_faction.as_deref(), faction)
        {
            return Err(QuestRefusal::Faction);
        }
        if let Some(schedule) = def.schedule.as_deref()
            && !self.schedule_admits(schedule, self.unix_now_ms())
        {
            return Err(QuestRefusal::ScheduleClosed);
        }
        if let Some(group) = def.limit_group {
            let limit = self.content.gameplay.objective_limits.limit(group);
            let running = self
                .quests_of_player(number)
                .iter()
                .filter(|quest| quest.def.limit_group == Some(group))
                .count();
            if u64::try_from(running).unwrap_or(u64::MAX) >= limit {
                return Err(QuestRefusal::Full);
            }
        }
        self.begin_quest(number, objective, take, now_ms)
    }

    /// Starts the artifact objective of item `item_id` for player `number` when the player
    /// equips it (`OnEquipObjectiveID`; Inferred from the column: every artifact ledger shows
    /// the objectives already held at login), in the artifact quests' journal limit
    /// (`javelin.objectives-max-artifact-quests`). One the player runs or finished stays as it is.
    fn start_artifact_objective(&mut self, number: u64, item_id: &str, now_ms: u64) {
        let Some(objective) = self
            .content
            .artifact_objectives
            .of_item(item_id)
            .map(str::to_owned)
        else {
            return;
        };
        match self.accept_quest(number, &objective, None, now_ms) {
            Ok(()) | Err(QuestRefusal::Active | QuestRefusal::Done) => {}
            Err(refusal) => {
                tracing::debug!(
                    player = number,
                    objective,
                    ?refusal,
                    "no artifact objective"
                );
            }
        }
    }

    /// Starts quest `objective` for player `number`, as [`SimWorld::begin_quest`] without a
    /// mission take.
    pub(crate) fn start_quest(
        &mut self,
        number: u64,
        objective: &str,
        now_ms: u64,
    ) -> Result<(), QuestRefusal> {
        self.begin_quest(number, objective, None, now_ms)
    }

    /// Starts quest or mission `objective` (a mission taken as `take`) for player `number` (admin studio spec section 6.3) next to the
    /// quests the player runs: not while the tutorial runs, not twice at once, and a finished one
    /// only again when it is repeatable.
    fn begin_quest(
        &mut self,
        number: u64,
        objective: &str,
        take: Option<MissionTake>,
        now_ms: u64,
    ) -> Result<(), QuestRefusal> {
        let entity = self
            .player_by_number(number)
            .ok_or(QuestRefusal::NoPlayer)?;
        let def = self
            .content
            .quests
            .quest(objective)
            .ok_or(QuestRefusal::NoQuest)?;
        let running = self
            .quests_of_player(number)
            .iter()
            .any(|quest| quest.def.id.eq_ignore_ascii_case(&def.id));
        if running || self.tutorials.contains_key(&number) {
            return Err(QuestRefusal::Active);
        }
        let done = self
            .world
            .get::<Player>(entity)
            .map(|player| player.done_quests.clone())
            .unwrap_or_default();
        if !def.repeatable && done.iter().any(|id| id.eq_ignore_ascii_case(&def.id)) {
            return Err(QuestRefusal::Done);
        }
        if self.quest_cooling(entity, &def.id) {
            return Err(QuestRefusal::Cooldown);
        }
        let owner = crate::objectives::RunOwner {
            player: number,
            quest: def.id.clone(),
        };
        let (mut run, effects) = ObjectiveRun::start_owned(Arc::clone(&def.tree), now_ms, owner);
        if let Some(run_of_instance) = self.instance_run.as_ref() {
            run.in_game_mode(run_of_instance.game_mode());
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            Self::journal_of(&mut player);
            // A repeated quest leaves the done list while it runs: the database keeps one row
            // per objective, active or done.
            player
                .done_quests
                .retain(|id| !id.eq_ignore_ascii_case(&def.id));
            player.quests_unsaved = true;
        }
        let id = def.id.clone();
        let record = record_of(&def, take);
        self.quests
            .entry(number)
            .or_default()
            .push(ActiveQuest { def, run, take });
        self.quest_effects(number, effects, now_ms);
        let tasks = self
            .quests_of_player(number)
            .iter()
            .find(|quest| quest.def.id == id)
            .map(|quest| quest.run.progress());
        if let Some(tasks) = tasks
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(journal) = player.quest.as_mut()
        {
            journal.accept(&id, record, tasks);
        }
        self.update_quest_tracker(number);
        Ok(())
    }

    /// Goes on with quest `objective`'s run `run` of player `number`, who came from another sim or
    /// logged in again: the first own card on this sim sends it. A run that no longer fits the
    /// quest's tree (a design change) is dropped.
    fn resume_quest(&mut self, number: u64, objective: &str, run: &QuestRun, now_ms: u64) {
        let Some(def) = self.content.quests.quest(objective) else {
            tracing::warn!(
                player = number,
                objective,
                "saved quest is not in the content"
            );
            return;
        };
        let owner = crate::objectives::RunOwner {
            player: number,
            quest: def.id.clone(),
        };
        let Some(mut quest) = ObjectiveRun::resume(Arc::clone(&def.tree), run, now_ms)
            .map(|quest| quest.owned_by(owner))
        else {
            tracing::warn!(
                player = number,
                objective,
                "saved quest run does not fit the quest tree"
            );
            return;
        };
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let effects = quest.start_waiting_starts(now_ms);
        let tasks = quest.progress();
        // A finished quest's end states went out from the other sim; it does not join the
        // journal. One that waits for its turn-in goes on waiting.
        let finished = quest.finished() && def.turn_in.is_none();
        let id = def.id.clone();
        let record = record_of(&def, run.mission);
        self.quests.entry(number).or_default().push(ActiveQuest {
            def,
            run: quest,
            take: run.mission,
        });
        self.quest_effects(number, effects, now_ms);
        if finished {
            self.complete_quest(number, &id);
            return;
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            Self::journal_of(&mut player).resume(&id, record, tasks);
        }
    }

    /// Starts objective `objective` for player `number` for a quest's `TaskObjective`, as a chain
    /// step; one done before (and not repeatable) is done for the task at once.
    fn start_tracked_objective(&mut self, number: u64, objective: &str, now_ms: u64) {
        match self.start_quest(number, objective, now_ms) {
            Ok(()) => {}
            Err(QuestRefusal::Done) => {
                self.quest_event(number, Event::ObjectiveDone(objective), now_ms);
            }
            Err(refusal) => {
                tracing::debug!(player = number, objective, %refusal, "tracked objective not started");
            }
        }
    }

    /// Ends the finished quest `objective` of player `number`: it joins the done list, its
    /// achievement is set, the achievements of its temporary unlocks are cleared, its rewards go
    /// to the player (the coins and experience of its success game event, its items into the bag,
    /// and the event's standing, categorical progression and achievement), and the quests that
    /// track it hear of its end.
    fn complete_quest(&mut self, number: u64, objective: &str) {
        let Some(quests) = self.quests.get_mut(&number) else {
            return;
        };
        let Some(position) = quests
            .iter()
            .position(|quest| quest.def.id.eq_ignore_ascii_case(objective))
        else {
            return;
        };
        let quest = quests.remove(position);
        if quests.is_empty() {
            self.quests.remove(&number);
        }
        let reward = quest
            .def
            .success_event
            .as_deref()
            .and_then(|event| {
                let dice = &mut self.dice;
                self.content
                    .rewards
                    .rolled(event, &mut |below| dice.below(below))
            })
            .unwrap_or_default();
        tracing::info!(
            target: PLAY_TARGET,
            player = number,
            objective = %quest.def.id,
            "quest done"
        );
        self.scripts.push(scripts::ScriptEvent::QuestDone {
            player: number,
            objective: quest.def.id.clone(),
        });
        let cooldown_ends_ms = self.quest_cooldown_end(&quest.def);
        if let Some(entity) = self.player_by_number(number)
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            if !player
                .done_quests
                .iter()
                .any(|id| id.eq_ignore_ascii_case(&quest.def.id))
            {
                player.done_quests.push(quest.def.id.clone());
            }
            if let Some(ends_ms) = cooldown_ends_ms {
                quest_cooldowns::start(&mut player.quest_cooldowns, &quest.def.id, ends_ms);
            }
            player.quests_unsaved = true;
            if let Some(achievement) = &quest.def.achievement {
                player
                    .flow
                    .set_achievement(&self.achievement_rules, achievement);
            }
            for achievement in quest.run.temporary_unlocks() {
                player
                    .flow
                    .clear_achievement(&self.achievement_rules, &achievement);
            }
            quest_objects::grant(
                &mut player,
                (&reward, wallet::CoinReason::Quest),
                &self.content.gameplay,
            );
            // The turn-in takes back the items the quest had the player bring: the count each
            // task asks for, not every stack of the item.
            if let Some(gear) = player.gear.as_mut() {
                for (item, count) in quest.def.tree.returned_items() {
                    remove_quest_item(gear, &item, count, unix_ns(self.server_ms));
                }
            }
        }
        let success_event = quest.def.success_event.clone();
        if let Some(event) = success_event.as_deref() {
            self.grant_event_standing(number, event);
            self.grant_event_progression(number, event, self.last_now_ms);
            if quest.def.mission.is_some() {
                self.gain_mission_influence(number, &quest.def.id, event);
            }
        }
        if let Some(reward) = &quest.def.progression_reward {
            self.give_progression_reward(number, &quest.def.id, reward);
        }
        if quest.def.mission.is_some() {
            self.gain_project_points(number, &quest.def.id);
        }
        let items: Vec<(String, u32)> = quest.def.reward.into_iter().chain(reward.item).collect();
        self.give_loot(number, items, ItemReason::Quest, self.last_now_ms);
        self.quest_event(
            number,
            Event::ObjectiveDone(&quest.def.id),
            self.last_now_ms,
        );
        if let Some(entity) = self.player_by_number(number) {
            let mission = quest.def.mission.is_some();
            self.season_event(entity, seasons::SeasonEvent::QuestDone { mission });
        }
        // Another quest's step can wait for this success event (`09A_S5_SavePrivateer` on
        // `09A_S5_Success`, `Mission_Success_Procurer_T1`).
        if let Some(event) = success_event.as_deref() {
            self.quest_event(number, Event::GameEvent(event), self.last_now_ms);
        }
        // The end of a quest starts its `ObjectiveReward` objective (Observed, retail
        // `12a_side_17_marketboard` and `1625_0701_challengingpharaoh`: the client sent no
        // accept for them; Inferred: this cell started them, the only one that names them).
        if let Some(next) = quest.def.next_objective.as_deref()
            && let Err(refusal) = self.start_quest(number, next, self.last_now_ms)
        {
            tracing::debug!(player = number, objective = next, %refusal, "next objective not started");
        }
    }

    /// Drops the running quest of instance `instance` of player `number` (3836): it leaves the
    /// running quests and the journal without a reward and without joining the done list, so it
    /// can be taken again; its temporary unlocks are cleared as at its end.
    fn abandon_quest(&mut self, number: u64, instance: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let Some(quests) = self.quests.get_mut(&number) else {
            return;
        };
        let Some(position) = quests
            .iter()
            .position(|quest| instance_of(&quest.def.id, number) == instance)
        else {
            tracing::debug!(player = number, instance, "drop of a quest not running");
            return;
        };
        let quest = quests.remove(position);
        if quests.is_empty() {
            self.quests.remove(&number);
        }
        tracing::info!(player = number, objective = %quest.def.id, "quest dropped");
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            for achievement in quest.run.temporary_unlocks() {
                player
                    .flow
                    .clear_achievement(&self.achievement_rules, &achievement);
            }
            if let Some(journal) = player.quest.as_mut() {
                journal.abandon(&quest.def.id);
            }
            player.quests_unsaved = true;
        }
    }

    /// Resets quest `objective` of player `number` (GM `!questreset`): a running quest leaves the
    /// running quests and the journal as at a drop, the quest leaves the done list and its
    /// cooldown ends, and the
    /// achievements of the quest and of its unlock steps are cleared, so the player can take it
    /// again from its first step. The items and rewards it gave stay with the player, and the
    /// achievements its lock steps cleared stay cleared (their state before the quest is not
    /// kept). The client's journal lists a finished quest as done until its next login.
    pub(crate) fn reset_quest(&mut self, number: u64, objective: &str) -> Result<(), QuestRefusal> {
        let entity = self
            .player_by_number(number)
            .ok_or(QuestRefusal::NoPlayer)?;
        let def = self
            .content
            .quests
            .quest(objective)
            .ok_or(QuestRefusal::NoQuest)?;
        let running = self.quests.get_mut(&number).and_then(|quests| {
            let position = quests
                .iter()
                .position(|quest| quest.def.id.eq_ignore_ascii_case(&def.id))?;
            Some(quests.remove(position))
        });
        if self.quests.get(&number).is_some_and(Vec::is_empty) {
            self.quests.remove(&number);
        }
        let mut player = self
            .world
            .get_mut::<Player>(entity)
            .ok_or(QuestRefusal::NoPlayer)?;
        let done_before = player.done_quests.len();
        player
            .done_quests
            .retain(|id| !id.eq_ignore_ascii_case(&def.id));
        player
            .quest_cooldowns
            .retain(|(id, _)| !id.eq_ignore_ascii_case(&def.id));
        let was_done = player.done_quests.len() != done_before;
        if running.is_none() && !was_done {
            return Err(QuestRefusal::NotTaken);
        }
        for achievement in def
            .achievement
            .iter()
            .map(String::as_str)
            .chain(def.tree.unlocks())
        {
            player
                .flow
                .clear_achievement(&self.achievement_rules, achievement);
        }
        if let Some(journal) = player.quest.as_mut() {
            journal.abandon(&def.id);
            journal.forget(&def.id);
        }
        player.quests_unsaved = true;
        tracing::info!(player = number, objective = %def.id, "quest reset");
        self.update_quest_tracker(number);
        Ok(())
    }

    /// Feeds game event `event` to the quests of player `number`.
    fn quest_event(&mut self, number: u64, event: Event<'_>, now_ms: u64) {
        self.quest_event_where(number, None, event, now_ms);
    }

    /// Sets achievement `achievement` of player `number` and feeds it to the player's quests.
    fn earn_achievement(&mut self, number: u64, achievement: &str, now_ms: u64) {
        if let Some(entity) = self.player_by_number(number)
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            player
                .flow
                .set_achievement(&self.achievement_rules, achievement);
        }
        self.quest_event(number, Event::AchievementSet(achievement), now_ms);
    }

    /// Feeds game event `event` to quest `objective` of player `number` only.
    fn quest_event_for(&mut self, number: u64, objective: &str, event: Event<'_>, now_ms: u64) {
        self.quest_event_where(number, Some(objective), event, now_ms);
    }

    /// Feeds game event `event` to quest `objective` of player `number` (`None`: every quest);
    /// the event of a player frozen for its handoff waits for the answer ([`quest_credit`]).
    fn quest_event_where(
        &mut self,
        number: u64,
        objective: Option<&str>,
        event: Event<'_>,
        now_ms: u64,
    ) {
        if !self.quests.contains_key(&number) || self.hold_quest_event(number, objective, event) {
            return;
        }
        let Some(quests) = self.quests.get_mut(&number) else {
            return;
        };
        let effects: Vec<Effect> = quests
            .iter_mut()
            .filter(|quest| objective.is_none_or(|id| quest.def.id.eq_ignore_ascii_case(id)))
            .flat_map(|quest| quest.run.event(event, now_ms))
            .collect();
        self.mark_quests_unsaved(number);
        self.quest_effects(number, effects, now_ms);
    }

    fn mark_quests_unsaved(&mut self, number: u64) {
        if let Some(entity) = self.player_by_number(number)
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            player.quests_unsaved = true;
        }
    }

    /// Carries out the `effects` of player `number`'s quests: achievements are set or cleared (a
    /// set one is an event of every quest of the player again), items given or removed, game
    /// events fired.
    fn quest_effects(&mut self, number: u64, effects: Vec<Effect>, now_ms: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let mut pending = effects;
        while !pending.is_empty() {
            let mut set = Vec::new();
            let mut fired = Vec::new();
            let mut given = Vec::new();
            let mut started = Vec::new();
            if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                for effect in pending.drain(..) {
                    match effect {
                        Effect::Achievement(id) => {
                            player.flow.set_achievement(&self.achievement_rules, &id);
                            set.push(id);
                        }
                        Effect::LockAchievement(id) => {
                            player.flow.clear_achievement(&self.achievement_rules, &id);
                        }
                        Effect::RemoveItem(id, count) => {
                            if let Some(gear) = player.gear.as_mut() {
                                remove_quest_item(gear, &id, count, unix_ns(self.server_ms));
                            }
                        }
                        Effect::GameEvent(id) => fired.push(id),
                        Effect::GiveItem(id, count) => given.push((id, count)),
                        Effect::StartObjective(id) => started.push(id),
                        Effect::Done(_) => {}
                    }
                }
            }
            for event in fired {
                self.fire_game_event(number, &event, now_ms);
            }
            if !given.is_empty() {
                self.give_loot(number, given, ItemReason::Quest, now_ms);
            }
            for objective in started {
                self.start_tracked_objective(number, &objective, now_ms);
            }
            let Some(quests) = self.quests.get_mut(&number) else {
                return;
            };
            for id in set {
                for quest in quests.iter_mut() {
                    pending.extend(quest.run.event(Event::AchievementSet(&id), now_ms));
                }
            }
        }
    }

    /// Drops each running quest whose schedule closed and whose row says that it resets then
    /// (`ShouldResetInProgressQuestOnScheduleEnd`: the winter and spring event quests of
    /// content bundle 25810808), as a drop by its player: no reward, and it can be taken again.
    fn reset_quests_of_closed_schedules(&mut self) {
        let unix_ms = self.unix_now_ms();
        let closed: Vec<(u64, u64)> = self
            .quests
            .iter()
            .flat_map(|(number, quests)| quests.iter().map(move |quest| (*number, quest)))
            .filter(|(_, quest)| {
                quest.def.resets_at_schedule_end
                    && quest
                        .def
                        .schedule
                        .as_deref()
                        .is_some_and(|schedule| !self.schedule_admits(schedule, unix_ms))
            })
            .map(|(number, quest)| (number, instance_of(&quest.def.id, number)))
            .collect();
        for (number, instance) in closed {
            self.abandon_quest(number, instance);
        }
    }

    /// Runs the quests: their timers and the players' places.
    fn tick_quests(&mut self, now_ms: u64) {
        self.reset_quests_of_closed_schedules();
        let numbers: Vec<u64> = self.quests.keys().copied().collect();
        let unix_ms = self.unix_ms();
        for number in numbers {
            let position = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Body>(entity))
                .map(|body| body.motion.position());
            let Some(position) = position else {
                continue;
            };
            let player = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Player>(entity));
            let Some(quests) = self.quests.get_mut(&number) else {
                continue;
            };
            let mut effects = Vec::new();
            for quest in quests.iter_mut() {
                effects.extend(quest.run.tick(now_ms));
                effects.extend(quest.run.event(Event::Moved(position), now_ms));
            }
            // What the player holds, where it is and its achievements meet the tasks, also those
            // that start later.
            if let Some(player) = player {
                let carried = player.gear.as_ref().map(Gear::carried).unwrap_or_default();
                let held = held_items(&carried);
                let mut places = quest_objects::places(&self.content.poi_tags, &player.territories);
                let at = [position.x, position.y, position.z];
                places.extend(
                    self.content
                        .quest_volumes
                        .iter()
                        .filter(|volume| {
                            volume.holds_body(
                                at,
                                nw_sim_core::character::PLAYER_RADIUS_M,
                                nw_sim_core::character::PLAYER_CAPSULE_LINE_M,
                            )
                        })
                        .map(|volume| volume.tag.as_str()),
                );
                // A trigger area of the running instance's script is a place by its name
                // (`0726_0101_d_01a_AreaTrigger` waits for `AreaEntryGate`, a trigger area of the
                // DungeonShatterMtn00 script; no POI or quest volume of the level carries it).
                if let Some(run) = &self.dungeon_run {
                    places.extend(
                        run.script()
                            .trigger_areas
                            .iter()
                            .filter(|area| area.volume.contains(at))
                            .map(|area| area.name.as_str()),
                    );
                }
                let rules = &self.achievement_rules;
                let achieved = |id: &str| player.flow.has_achievement(rules, id);
                let content = &self.content;
                let level = |progression: Option<&str>, points: bool| match progression {
                    None => Some(
                        content
                            .progression
                            .level_of(player.experience)
                            .saturating_add(1),
                    ),
                    Some(id) => {
                        // Any categorical progression: a faction's (`9804_M_0001_RankUp` names
                        // `Marauder`), not only a mastery or a tradeskill.
                        let mastery = content.progression.categorical(id)?;
                        let experience = player.masteries.experience(mastery);
                        Some(if points {
                            mastery.checked_points(experience)
                        } else {
                            u32::from(mastery.rank_of(experience).0)
                        })
                    }
                };
                let territories = player_territories(content, &player.territories);
                let of_family = |item: &str, family: &str| item_of_family(content, item, family);
                let facts = Facts {
                    held: &held,
                    places: Some(&places),
                    achieved: Some(&achieved),
                    level: Some(&level),
                    territories: Some(&territories),
                    of_family: Some(&of_family),
                    house_score: Some(
                        player
                            .travel
                            .best_decoration_score(&content.travel, unix_ms),
                    ),
                };
                for quest in quests.iter_mut() {
                    effects.extend(quest.run.sync(&facts, now_ms));
                }
            }
            if !effects.is_empty() {
                self.mark_quests_unsaved(number);
            }
            self.quest_effects(number, effects, now_ms);
            self.update_quest_tracker(number);
        }
    }

    /// Carries out the tutorial `orders` for player `number` at `now_ms`; an item it gets goes
    /// back to its tutorial as an event, whose orders are carried out too.
    /// Carries out `order` of the tutorial of player `number` (`entity`) at `now_ms` when it is a
    /// mob order: a move fragment, a scripted swing at the player, or a server move of the player
    /// from the mob. Whether it was one.
    fn mob_order(&mut self, entity: Entity, number: u64, order: &Order, now_ms: u64) -> bool {
        // A dead player is no one's target: no scripted swing, shove or pull reaches its body
        // (live 2026-09-18: Thorpe's grab pulled a body 1.25 s after its death screen).
        let alive = self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| !vitals.health.is_dead());
        let body_at = self
            .world
            .get::<Body>(entity)
            .filter(|_| alive)
            .map(|body| body.motion.position());
        match *order {
            Order::PlayMove {
                mob,
                fragment,
                length_ms,
            } => self.mob_timelines.play(mob, fragment, length_ms),
            Order::Swing { mob, mob_move } => {
                if let Some(target_at) = body_at {
                    self.scripted_swings.push(MobAttackIntent {
                        mob,
                        target: number,
                        target_at,
                        mob_move: Some(mob_move),
                        strike: None,
                    });
                }
            }
            Order::Shove {
                mob,
                shove,
                length_ms,
            } => {
                let mob_at = self.mobs.get(mob).map(|mob| mob.position);
                if let (Some(from), Some(mob_at)) = (body_at, mob_at)
                    && let Some(to) = shoved_to(from, mob_at, shove)
                    && let to = self.push_reach(entity, from, to)
                    && to != from
                    && let Some(mut player) = self.world.get_mut::<Player>(entity)
                {
                    if matches!(shove, Shove::To(_)) {
                        player.slayer.pulled();
                    }
                    player.push = Some(Push {
                        from,
                        to,
                        start_ms: now_ms,
                        end_ms: now_ms.saturating_add(length_ms),
                        arrived: false,
                    });
                }
            }
            _ => return false,
        }
        true
    }

    /// Sends each open-world player the phasing of the sectors around it when they changed.
    fn tick_phasing(&mut self) {
        let content = Arc::clone(&self.content);
        let mut query = self.world.query::<(&mut Player, &Body)>();
        for (mut player, body) in query.iter_mut(&mut self.world) {
            let at = body.motion.position();
            if let Some(update) = player.flow.phasing_at(at.x, at.y, &content.phasing_areas) {
                let connection = player.connection.clone();
                send_now(&mut self.combat_messages, &connection, &[update]);
            }
        }
    }

    /// Moves the players that the server moves at `now_ms` along their pushes; a push that got
    /// to its end stops at the next tick, after the own state that sent its end. The end goes as
    /// a server move too, which a moving client takes (live 2026-09-18: a running player
    /// followed 1 of 5 grab pulls; retail also set slayer-state children whose meaning is
    /// Unknown).
    fn tick_pushes(&mut self, now_ms: u64) {
        let limits = &self.settings.limits;
        let mut query = self.world.query::<(&mut Player, &mut Body)>();
        for (mut player, mut body) in query.iter_mut(&mut self.world) {
            let Some(push) = player.push else {
                continue;
            };
            if push.arrived {
                player.push = None;
                continue;
            }
            let length_ms = push.end_ms.saturating_sub(push.start_ms).max(1);
            #[allow(clippy::cast_precision_loss, reason = "a push lasts under a second")]
            let share = (now_ms.saturating_sub(push.start_ms) as f32 / length_ms as f32).min(1.0);
            let along = |from: f32, to: f32| from + (to - from) * share;
            let at = Position {
                x: along(push.from.x, push.to.x),
                y: along(push.from.y, push.to.y),
                z: along(push.from.z, push.to.z),
            };
            body.motion = Motion::new(at, now_ms, limits);
            let arrived = share >= 1.0;
            if arrived {
                player.moved = true;
                player.move_facing = None;
            }
            player.push = Some(Push { arrived, ..push });
        }
    }

    fn carry_out(&mut self, number: u64, orders: Vec<Order>, now_ms: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let mut pending = orders;
        while !pending.is_empty() {
            let mut gained = Vec::new();
            let mut set_bits = Vec::new();
            for order in pending.drain(..) {
                if self.mob_order(entity, number, &order, now_ms) {
                    continue;
                }
                if let Order::MoveTo(position, facing) = order {
                    self.place_player(entity, position, Some(facing), Placement::Drop, now_ms);
                    continue;
                }
                let Some(mut player) = self.world.get_mut::<Player>(entity) else {
                    return;
                };
                match order {
                    Order::Achievement(id) => {
                        player.flow.set_achievement(&self.achievement_rules, &id);
                        set_bits.extend(self.achievement_rules.bit(&id));
                    }
                    Order::Asset(asset, step) => {
                        tracing::debug!(player = number, asset, ?step, "level asset");
                        match step {
                            Step::Show => {
                                player.assets.show(asset, asset_gde_ref(number, asset));
                            }
                            Step::Cast(cast) => {
                                let gde_ref = spell_gde_ref(number, asset, cast.number);
                                player.assets.cast(asset, gde_ref, cast);
                            }
                            Step::Change(change) => player.assets.change(asset, change),
                            Step::Hide => player.assets.hide(asset),
                        }
                        player.solids = self.content.asset_solids.shown(player.assets.indices());
                    }
                    Order::RemoveItem(id, count) => {
                        if let Some(gear) = player.gear.as_mut() {
                            remove_quest_item(gear, &id, count, unix_ns(self.server_ms));
                        }
                    }
                    Order::RefillPotions(id, quantity) => {
                        let player = &mut *player;
                        if let (Some(item), Some(gear)) =
                            (self.content.kits.item(&id), player.gear.as_mut())
                        {
                            gear.renew(
                                item,
                                (quantity, QUICK_SLOT_1),
                                unix_ns(self.server_ms),
                                ItemReason::Quest,
                            );
                        }
                        player.cooldowns.clear();
                        player.cooldowns_changed = true;
                    }
                    Order::GiveItem(id, quantity) => {
                        let item = self.content.kits.item(&id);
                        let given = item.zip(player.gear.as_mut()).is_some_and(|(item, gear)| {
                            gear.add(item, quantity, ItemReason::Quest)
                        });
                        if given {
                            gained.push((id, quantity));
                        } else {
                            tracing::warn!(player = number, item = %id, "tutorial item not given");
                        }
                    }
                    Order::ShowIsland => {
                        let statics = &self.content.tutorial_level.statics;
                        player.statics.show_island(statics);
                        // Retail sends the bag's container contents ~300 ms after its card;
                        // the client refuses a take-all on an empty container.
                        let items = player
                            .backstory
                            .as_deref()
                            .map(|backstory| self.content.kits.bag(backstory))
                            .unwrap_or_default();
                        let loot = bag_loot(player.character, items);
                        player.statics.queue(statics, &BAG_PREFIX, loot);
                    }
                    Order::StaticChange(prefix, change) => {
                        player.statics.change(
                            &self.content.tutorial_level.statics,
                            &prefix,
                            change,
                        );
                    }
                    Order::HideStatic(prefix) => {
                        player
                            .statics
                            .hide(&self.content.tutorial_level.statics, &prefix);
                    }
                    Order::AcceptGather(request) => {
                        let accept = gather_answer(
                            number,
                            request,
                            INTERACTION_ACCEPTED,
                            CHEST_DISPLAY_NAME,
                        );
                        send_now(&mut self.combat_messages, &player.connection, &[accept]);
                        let started =
                            chest_gather_started(request.target_entity, &mut player.gathers);
                        player.extra_members.extend(started);
                    }
                    Order::EndGather(request) => {
                        let end = gather_end(number, request);
                        send_now(&mut self.combat_messages, &player.connection, &end);
                        let ended = chest_gather_ended(request.target_entity, &mut player.gathers);
                        player.extra_members.push(ended);
                        // The looted chest goes in the loot tracker, so the client offers it no
                        // more; without it the client opened it again with no answer and its
                        // player stayed in the open animation (live 2026-09-29).
                        player.list_version += 1;
                        let version = player.list_version;
                        let tracked = player.loot.track_opened(
                            request.target,
                            encounter::CHEST_AT,
                            self.server_ms,
                            self.server_ms.saturating_add(encounter::CHEST_LOCKOUT_MS),
                            version,
                        );
                        player.extra_members.push(tracked);
                    }
                    Order::Targeted { mob, tutorial_ai } => {
                        let messages = targeted(number, mob, tutorial_ai);
                        send_now(&mut self.combat_messages, &player.connection, &messages);
                    }
                    Order::BossPhase { mob, phase } => {
                        self.boss_phases.insert(mob, phase);
                    }
                    Order::Died { mob, collision } => {
                        let messages = died(number, mob, collision);
                        send_now(&mut self.combat_messages, &player.connection, &messages);
                    }
                    Order::LockAchievement(id) => {
                        player.flow.clear_achievement(&self.achievement_rules, &id);
                    }
                    Order::KillExperience(level) => {
                        let base = self.content.kill_experience.of(level).unwrap_or_default();
                        quest_objects::gain_experience(
                            &mut player,
                            base,
                            &self.content.gameplay.xp,
                        );
                    }
                    Order::Blow => {
                        let blow = ServerMessage::MeleeHit(MeleeHitMsg::on(number, false));
                        send_now(&mut self.combat_messages, &player.connection, &[blow]);
                    }
                    Order::MoveTo(..)
                    | Order::PlayMove { .. }
                    | Order::Swing { .. }
                    | Order::Shove { .. } => {}
                }
            }
            let Some(tutorial) = self.tutorials.get_mut(&number) else {
                break;
            };
            for bit in set_bits {
                tutorial.achievement(bit, now_ms);
            }
            for (id, quantity) in &gained {
                pending.extend(tutorial.event(
                    Event::ItemGained {
                        item: id,
                        quantity: *quantity,
                    },
                    &mut self.mobs,
                    now_ms,
                ));
            }
        }
    }

    /// The player of `connection` starts interaction `request`: a crafting station, a revive and
    /// a trigger put its drawn weapon away for good ([`Gear::put_away`]). Loot bags, gathers with
    /// a tool and the exit of a dungeon keep it. Retail, 437 ledgers, the own put-away within 100
    /// ms of the start with a weapon drawn: revive 90 of 92 (32 to 85 ms; no draw came back at
    /// the end sooner than 350 ms, the player's own), trigger 20 of 24, dungeon exit 0 of 29,
    /// loot bag 1 of 1,151, tool gathers 0 of 827. A talk and a lore note put it away through
    /// the player's own actions in the record that asks for them ([`Gear::take_hands`]): list
    /// `playeractions_interact`, action `CommittedInteraction` (its `IsRequestingInteraction`
    /// ids hold `OpenConversation` and `OpenRead`), activity group `Instant Sheathe-All +
    /// AutoUnsheathe Logic v2.2`, whose `SheatheWeapon` sheathes `ACTIVE_MAIN_HAND_WEAPON` as the
    /// action starts. A gather by hand does the same: list `playeractions_gather`, action
    /// `Gather`, whose `Sheathe` of `ACTIVE_MAIN_HAND_WEAPON` holds for a `Handpicking`,
    /// `Handcrafting` or `Welling` gatherable, and whose `AutoUnsheathe` tag draws it again at
    /// the end. A put-away of the server's own at the request, before the player's action,
    /// made the client drop the gather (Observed, live 2026-12-07 18:05:52 UTC, the outpost
    /// crate's 2,541 ms gather: the client asked in 4 records with the weapon drawn; live
    /// 2026-12-03 17:33:07 UTC: its cancel 130 ms after the start, 14 presses), and the gather
    /// of the same crate with the weapon away before the press ran to its loot (2026-12-03
    /// 18:56:17 UTC).
    fn stow_for_interaction(&mut self, connection: &ConnectionRef, request: &InteractionRequest) {
        if matches!(
            request.kind,
            CRAFTING_STATION_KIND | REVIVE_PLAYER_KIND | TRIGGER_KIND
        ) {
            self.put_weapon_away(connection);
        }
    }

    /// The newest input of `connection` asks for an interaction of kind `kind` (`None`: for
    /// none). Gives whether an interaction it asked for before ended with it.
    fn ask_interaction(&mut self, connection: &ConnectionRef, kind: Option<u8>) -> bool {
        self.by_connection
            .get(connection)
            .copied()
            .and_then(|entity| self.world.get_mut::<Player>(entity))
            .is_some_and(|mut player| {
                let before = std::mem::replace(&mut player.interaction, kind);
                before.is_some() && kind.is_none()
            })
    }

    /// The inputs of the player of `connection` stopped asking for its interaction at `now_ms`.
    /// The interaction ends there: a later request of it is a new press after the pause of
    /// [`LastInteraction::repeats`], and its gather stops ([`SimWorld::cancel_gather`]): the
    /// client asks in each input while its gather runs (Observed: the outpost crate asked to
    /// 38 ms after its loot, live 2026-12-03 18:56:20 UTC; a boar's skinning to 128 ms after,
    /// live 2026-12-07 18:05:18 UTC). Observed (live 2026-12-07 18:05:52 to 18:05:55 UTC): the
    /// client stopped asking for the crate after 4 records with no cancel, and its next presses
    /// of the same interaction, taken as repeats, had no answer and showed nothing.
    pub fn interaction_over(&mut self, connection: &ConnectionRef, now_ms: u64) {
        let Some(entity) = self.by_connection.get(connection).copied() else {
            return;
        };
        let asked = self.world.get_mut::<Player>(entity).and_then(|mut player| {
            player.interaction = None;
            let last = player.last_interaction.as_mut()?;
            last.cancelled = true;
            Some(last.asked.1)
        });
        if let Some(interaction) = asked
            && self.gather_runs(entity, interaction)
        {
            self.cancel_gather(entity, interaction, now_ms);
        }
    }

    /// The server puts the drawn weapon of the player of `connection` away now
    /// ([`Gear::put_away`]).
    fn put_weapon_away(&mut self, connection: &ConnectionRef) {
        let time_ns = unix_ns(self.server_ms);
        if let Some(entity) = self.by_connection.get(connection).copied()
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
            && gear.put_away(time_ns)
        {
            tracing::debug!(player = player.number, "weapon put away");
        }
    }

    /// The client of player `entity` ended interaction `interaction` at `now_ms`: each interact
    /// tag of its object counts for the player's `TaskInteract` tasks (retail: the vault step
    /// was done 49 ms after the storage interaction ended).
    fn interaction_ended(&mut self, entity: Entity, interaction: u64, now_ms: u64) {
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if let Some(last) = player.last_interaction.as_mut()
            && last.asked.1 == interaction
        {
            last.cancelled = true;
        }
        let number = player.number;
        let Some((open, tags)) = player.open_interaction.take() else {
            return;
        };
        if open != interaction {
            player.open_interaction = Some((open, tags));
            return;
        }
        for tag in &tags {
            tracing::debug!(player = number, tag, "interact tag");
            self.quest_event(number, Event::Interacted(tag), now_ms);
        }
        self.update_quest_tracker(number);
    }

    /// Whether this sim runs the tutorial.
    fn is_tutorial(&self) -> bool {
        self.settings.level == TUTORIAL_LEVEL
    }

    /// The client of `connection` starts interaction `request` with the object it names `name`
    /// at `now_ms` (the use of a static entity, from its input): its tutorial answers a use of
    /// the chest; in the open world it is a talk to an NPC, the use of a crafting station, the
    /// read of a lore note or a gather, by its kind, answered once per interaction. The play log
    /// gets one line per press, not one per input that repeats it (game VM 2026-12-13 to
    /// 2026-12-17: 7,189 lines, one per input while a player held an interaction).
    pub fn interact(
        &mut self,
        connection: &ConnectionRef,
        request: InteractionRequest,
        name: &[u8],
        now_ms: u64,
    ) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let number = player.number;
        let asked = (request.kind, request.interaction);
        let repeat = player
            .last_interaction
            .as_ref()
            .is_some_and(|last| last.repeats(asked, now_ms));
        let cancelled = repeat
            && player
                .last_interaction
                .as_ref()
                .is_some_and(|last| last.cancelled);
        player.last_interaction = Some(LastInteraction {
            asked,
            at_ms: now_ms,
            cancelled,
        });
        if !repeat {
            tracing::info!(
                target: PLAY_TARGET,
                player = number,
                kind = request.kind,
                interaction = request.interaction,
                name = %String::from_utf8_lossy(name),
                object = ?request.target,
                "interaction request"
            );
        }
        self.stow_for_interaction(connection, &request);
        if let Some(tutorial) = self.tutorials.get_mut(&number) {
            let orders = tutorial.interact(request, now_ms);
            self.carry_out(number, orders, now_ms);
            return;
        }
        if repeat {
            return;
        }
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let tags = self
            .content
            .interact_tags
            .of_interaction(request.target_entity, request.gatherable);
        player.open_interaction = (!tags.is_empty()).then(|| (request.interaction, tags.to_vec()));
        self.mount_interaction(entity, now_ms);
        match request.kind {
            TALK_KIND => self.talk(entity, number, request, name, now_ms),
            TOWN_BOARD_KIND => self.open_board(entity, number, request, name, now_ms),
            WAR_BOARD_KIND => self.open_war_board(entity, number, request, name),
            governance::GOVERNOR_DESK_KIND | town_projects::PLANNING_BOARD_KIND => {
                self.open_governor_desk(entity, number, request, name);
            }
            CRAFTING_STATION_KIND => self.open_station(entity, number, request),
            LORE_KIND | ADD_TO_JOURNAL_KIND => {
                self.read_lore(entity, number, request, name, now_ms);
            }
            GATHER_KIND => {
                if !self.outpost_rush_portal_gather(entity, number, request, now_ms) {
                    self.gather_open_world(entity, number, request, name, now_ms);
                }
            }
            WATER_GATHER_KIND => self.gather_water(number, request, now_ms),
            LOOT_KIND => self.take_loot_bag(entity, number, request, now_ms),
            REVIVE_PLAYER_KIND => self.revive_player(entity, number, request, name),
            item_calls::OPEN_STORAGE_KIND => {
                if !self.open_outpost_rush_shed(entity, number, request, name) {
                    self.open_storage(entity, number, request, name);
                }
            }
            economy::TRADING_POST_KIND => {
                self.open_trading_post(entity, number, request, name);
            }
            // Retail `99B_MSQ_02_meetgalahad`: the journal's video interaction is taken at
            // once (3743 status 1); its interact tags count at the client's end after the
            // video ([`Self::interaction_ended`]). Retail `sitting_and_lying_down`: a chair's
            // interaction animation is taken with the same 3743 status 1 (kind 64).
            PLAY_CINEMATIC_VIDEO_KIND | PLAY_INTERACTION_ANIMATION_KIND => {
                let accepted = gather_answer(number, request, INTERACTION_ACCEPTED, name);
                self.send_to(entity, &[accepted]);
            }
            kind => {
                if !self.outpost_rush_interaction(entity, number, request, name)
                    && !self.outpost_rush_summoning(entity, number, request, name)
                    && !self.travel_interaction(entity, number, request, name, now_ms)
                    && !self.turret_interaction(entity, number, request, name, now_ms)
                    && !self.instance_interaction(entity, number, request, name)
                    && !self.capture_the_flag_interaction(entity, number, request, name)
                    && !self.open_mount_screen(entity, number, request, name)
                {
                    tracing::debug!(player = number, kind, "interaction of an unknown kind");
                }
            }
        }
    }

    /// Answers a lookup call of `connection`'s player (streamer groups, waiting meta achievement
    /// rewards, lobby counts) with the messages that go out at once, retail answered 25 to 60 ms
    /// after the call; the contracts lookup goes to the trading post.
    pub fn lookup(&mut self, connection: &ConnectionRef, request: &LookupRequest) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        // The waiting meta achievement rewards are the player's (meta achievements module).
        let answer = match *request {
            LookupRequest::PendingMetaAchievements { header } => {
                self.pending_meta_achievements(entity, header)
            }
            // The trading post's orders are in the world database (economy module).
            LookupRequest::Contracts {
                header,
                ref query,
                lookup,
            } => {
                self.lookup_contracts(entity, header, query, lookup);
                None
            }
            _ => request.answer(),
        };
        if let Some(answer) = answer {
            send_now(&mut self.combat_messages, connection, &[answer]);
        }
    }

    /// Answers a facet call of the client of `connection` at `now_ms` (tutorial-intro note,
    /// section 4), and gives it to the player's tutorial: videos, cutscenes, the quick-time
    /// lesson, UI screens, the beach bag and equips (live-tutorial note). In the tutorial, a
    /// request to leave (502) shows the loading screen and hands the player to the open world at
    /// the next tick, as the exit does.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when an answer cannot be encoded.
    pub fn facet_message(
        &mut self,
        connection: &ConnectionRef,
        message: ClientFacetMsg,
        now_ms: u64,
    ) -> Result<(), MessageError> {
        let Some(&entity) = self.by_connection.get(connection) else {
            return Ok(());
        };
        let Some(number) = self.world.get::<Player>(entity).map(|player| player.number) else {
            return Ok(());
        };
        match &message {
            ClientFacetMsg::CancelInteraction { interaction, .. } => {
                self.interaction_ended(entity, *interaction, now_ms);
                self.cancel_gather(entity, *interaction, now_ms);
                self.cancel_camp_build(entity, *interaction);
                self.turret_interaction_ended(entity, *interaction);
                self.outpost_rush_shed_closed(entity, Some(*interaction));
                self.leave_station(entity, *interaction);
                self.close_container(entity);
                return Ok(());
            }
            ClientFacetMsg::SetReplicateStorage { storage, .. } => {
                if !self.show_stored_items(entity, storage) {
                    self.show_bag_items(entity, storage);
                }
                return Ok(());
            }
            ClientFacetMsg::TakeAllItems { .. }
                if self.take_generator_supply(entity, None, now_ms) =>
            {
                return Ok(());
            }
            ClientFacetMsg::TakeAllItems { container, .. }
                if self.take_cursed_drop(entity, number, container, now_ms) =>
            {
                return Ok(());
            }
            ClientFacetMsg::TakeAllItems { .. }
                if !self.tutorials.contains_key(&number)
                    && self.take_all_open(entity, number, now_ms) =>
            {
                return Ok(());
            }
            ClientFacetMsg::AcceptObjective { objective, .. } => {
                self.accept_objective(entity, number, *objective, now_ms);
                return Ok(());
            }
            ClientFacetMsg::CompleteObjective { objective, .. } => {
                self.turn_in(entity, number, *objective);
                return Ok(());
            }
            ClientFacetMsg::SetCraftingDetails {
                header,
                recipe,
                quantity,
                fee,
                gear_score,
                perk_items,
                ingredients,
                ..
            } => {
                let choice = crafting::CraftChoice {
                    gear_score: u32::from(*gear_score),
                    perk_items: perk_items.clone(),
                    header: Some(*header),
                };
                self.craft(
                    entity,
                    number,
                    *recipe,
                    *quantity,
                    *fee,
                    ingredients,
                    &choice,
                    now_ms,
                );
                return Ok(());
            }
            ClientFacetMsg::CancelCrafting { header } => {
                self.craft_cancelled(entity, number, *header);
                return Ok(());
            }
            ClientFacetMsg::InitiateSalvage {
                bag_slot,
                instance,
                quantity,
                ..
            } => {
                let target = salvage::SalvageTarget {
                    bag_slot: *bag_slot,
                    instance: Some(*instance),
                    quantity: Some(*quantity),
                };
                self.salvage(entity, number, &[target], now_ms);
                return Ok(());
            }
            ClientFacetMsg::SalvageItems { bag_slots, .. } => {
                let targets: Vec<salvage::SalvageTarget> = bag_slots
                    .iter()
                    .map(|bag_slot| salvage::SalvageTarget {
                        bag_slot: *bag_slot,
                        instance: None,
                        quantity: None,
                    })
                    .collect();
                self.salvage(entity, number, &targets, now_ms);
                return Ok(());
            }
            ClientFacetMsg::SalvageByClass {
                class, rarities, ..
            } => {
                self.salvage_by_class(entity, number, *class, *rarities, now_ms);
                return Ok(());
            }
            // The client's area calls (2297, 6416 and the fallbacks 6733, 6734) change nothing:
            // the server sets the player's areas from its body place and charts, discovers and
            // visits from there ([`Self::tick_territories`]). Observed: a charted area gives no
            // entry call at all, and retail counted area-bound kills with no entry call.
            ClientFacetMsg::TerritoryEntered { territory, .. }
            | ClientFacetMsg::TerritoryExited { territory, .. }
            | ClientFacetMsg::EnteredTerritoryFallback { territory, .. }
            | ClientFacetMsg::ExitedTerritoryFallback { territory, .. } => {
                tracing::debug!(player = number, territory, "client area call");
                return Ok(());
            }
            ClientFacetMsg::TogglePvpFlag { .. } => {
                self.toggle_pvp_flag(entity, now_ms);
                return Ok(());
            }
            ClientFacetMsg::SetFaction { faction, .. } => {
                self.set_faction(entity, number, *faction, now_ms);
                return Ok(());
            }
            // A cutscene and the load of a new level put the weapon away; the flow answers them.
            ClientFacetMsg::RequestCutscene { .. } | ClientFacetMsg::AckLevelInfo { .. } => {
                self.put_weapon_away(connection);
            }
            ClientFacetMsg::SetObjectiveAutoPin { flags, .. } => {
                if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                    let pin = flags.iter().any(|flag| *flag != 0);
                    player.auto_pin = pin;
                    if let Some(quest) = player.quest.as_mut() {
                        quest.set_auto_pin(pin);
                    }
                }
                return Ok(());
            }
            ClientFacetMsg::SetInputsThrottled { throttled, .. } => {
                if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                    player.throttle.reported(*throttled);
                }
                return Ok(());
            }
            ClientFacetMsg::WhisperStarted { .. } => {}
            // The pins are the client's own: it sends a clear and the new list in the same
            // millisecond at the spawn and at each new quest (retail newchar 2026-09-18: `00`,
            // `00`, `01` and the instance at 9291 ms and at 450543 ms). An untrack at the clear
            // emptied the tracked list, and the tutorial lost its markers (runs 16 and 17).
            ClientFacetMsg::UpdateTrackedObjectives { .. } => return Ok(()),
            ClientFacetMsg::AbandonObjective { instance, .. } => {
                self.abandon_quest(number, *instance);
                return Ok(());
            }
            ClientFacetMsg::LookingThroughLoadout { looking, .. } => {
                // The weapon goes away and comes back through the inventory's own actions (its
                // `Sheathe`, then its `AutoUnsheathe` after the exit), as on the client: a draw
                // of the server's at the close came while the `Inventory` action still played,
                // whose state activity then unset the drawn hand's paper doll tags for good
                // (live 2026-12-12: every block after it played the bare one-handed rows).
                if *looking {
                    self.mount_inventory_opened(entity, now_ms);
                }
                if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                    // The server answers the open and the close with the new
                    // `lookingThroughLoadout`; a repeated close changes nothing (retail newchar
                    // 2026-09-18: one 3935 per change, none for the closes that follow). The
                    // inventory's slayer slot comes from the lists, which read the records'
                    // `Player_LoadoutOpen` input and `IfIsLoadoutOpen` ([`cage`]).
                    let changed = std::mem::replace(&mut player.looking_through_loadout, *looking)
                        != *looking;
                    if changed {
                        player.loadout_change_due = true;
                    }
                    // The camera glides back once, from the close: the client repeats the close
                    // for 1.8 s, and a glide started again at each repeat held the view of the
                    // open for 2.5 s (live 2026-12-13 01:01:12 UTC: the lists read a 205 degree
                    // turn from the old facing and stopped the run with the keys held).
                    if *looking {
                        player.camera_held_until_ms = Some(u64::MAX);
                    } else if changed {
                        player.camera_held_until_ms =
                            Some(now_ms.saturating_add(LOADOUT_CAMERA_SETTLE_MS));
                    }
                }
                return Ok(());
            }
            _ => {}
        }
        let tutorial = self.is_tutorial();
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return Ok(());
        };
        let ended_cutscene = player.flow.cutscene();
        let shown_level = self.content.progression.shown_level_of(player.experience);
        let mut equip_fail = None;
        let equipped = match message {
            ClientFacetMsg::EquipItem {
                header,
                bag_slot,
                equip_slot,
                quantity,
                instance,
                ..
            } => player.gear.as_mut().and_then(|gear| {
                let replaced = gear.worn_item(equip_slot).map(str::to_owned);
                gear::slot_unlocked(equip_slot, shown_level)
                    .and_then(|()| {
                        gear.equip(bag_slot, equip_slot, quantity, instance, |item_id| {
                            self.content.is_item_disabled(item_id)
                        })
                    })
                    .inspect(|item_id| {
                        // The item put on, the one taken off, and what its bag slot holds now.
                        tracing::debug!(
                            item_id,
                            bag_slot,
                            equip_slot,
                            ?replaced,
                            bag_slot_now = ?gear.bag_item(bag_slot).map(|(now, _)| now),
                            "equip done"
                        );
                    })
                    .inspect_err(|refusal| {
                        tracing::debug!(?refusal, bag_slot, equip_slot, "equip refused");
                        // Retail answers a failed equip with its slot (3626).
                        equip_fail = Some(ServerMessage::EquipItemFail(
                            nw_messages::EquipItemFailMsg { header, equip_slot },
                        ));
                    })
                    .ok()
            }),
            ClientFacetMsg::SwapItems {
                slot_a,
                slot_b,
                instance_a,
                instance_b,
                ..
            } => {
                if let Some(gear) = player.gear.as_mut()
                    && let Err(refusal) = gear::slot_unlocked(slot_a, shown_level)
                        .and_then(|()| gear::slot_unlocked(slot_b, shown_level))
                        .and_then(|()| gear.swap(slot_a, slot_b, instance_a, instance_b))
                {
                    tracing::debug!(?refusal, slot_a, slot_b, "swap refused");
                }
                None
            }
            ClientFacetMsg::UnequipItem { slot, bag_slot, .. } => {
                if let Some(gear) = player.gear.as_mut() {
                    let item_id = gear.worn_item(slot).map(str::to_owned);
                    match gear.unequip(slot, bag_slot) {
                        Ok(into) => {
                            tracing::debug!(?item_id, slot, bag_slot, into, "unequip done");
                        }
                        Err(refusal) => {
                            tracing::debug!(?refusal, slot, bag_slot, "unequip refused");
                        }
                    }
                }
                None
            }
            ClientFacetMsg::RequestUnlockMilestoneModal { modal_id, .. } => {
                if let Some(conditional) = self.content.milestone_modals.get(&modal_id) {
                    player
                        .flow
                        .set_achievement(&self.achievement_rules, conditional);
                }
                None
            }
            _ => None,
        };
        let backstory = player.backstory.clone();
        let answers = match message {
            ClientFacetMsg::ReturnToMainWorld { .. }
                if tutorial && player.leave_at_ms.is_none() =>
            {
                player.leave_at_ms = Some(now_ms.saturating_add(LEAVE_DELAY_MS));
                player.flow.leave()
            }
            ClientFacetMsg::TimeSyncRequest { header } => {
                Self::time_request_answers(&self.ids, &mut player, header, self.server_ms)
            }
            _ => {
                let client_context = player.client_context;
                player.flow.answer(&message, client_context)
            }
        };
        send_now(&mut self.combat_messages, connection, &answers);
        if let Some(fail) = equip_fail {
            send_now(&mut self.combat_messages, connection, &[fail]);
        }
        if !self.tutorials.contains_key(&number) {
            let event = match message {
                ClientFacetMsg::CinematicStarted { cinematic, .. } => {
                    Some(Event::CinematicStarted(cinematic))
                }
                ClientFacetMsg::CinematicEnded { cinematic, .. } => {
                    Some(Event::CinematicEnded(cinematic))
                }
                ClientFacetMsg::CutsceneEnded { .. } => ended_cutscene.map(Event::CutsceneEnded),
                ClientFacetMsg::UiScreenOpened { screen, .. } => {
                    Some(Event::UiScreenOpened(screen))
                }
                ClientFacetMsg::EquipItem { .. } => equipped.as_deref().map(Event::Equipped),
                _ => None,
            };
            // An artifact's objective starts before the equip counts for its equip step.
            if let Some(item_id) = equipped.as_deref() {
                self.start_artifact_objective(number, item_id, now_ms);
            }
            if let Some(event) = event {
                self.quest_event(number, event, now_ms);
            }
            return Ok(());
        }
        let Some(run) = self.tutorials.get_mut(&number) else {
            return Ok(());
        };
        run.client_message(&message, now_ms);
        let mobs = &mut self.mobs;
        let orders = match message {
            ClientFacetMsg::QteCompleted { .. } => run.lesson_done(mobs, now_ms),
            ClientFacetMsg::CinematicStarted { cinematic, .. } => {
                run.event(Event::CinematicStarted(cinematic), mobs, now_ms)
            }
            ClientFacetMsg::CinematicEnded { cinematic, .. } => {
                run.event(Event::CinematicEnded(cinematic), mobs, now_ms)
            }
            ClientFacetMsg::CutsceneEnded { .. } => ended_cutscene
                .map(|cutscene| run.event(Event::CutsceneEnded(cutscene), mobs, now_ms))
                .unwrap_or_default(),
            ClientFacetMsg::UiScreenOpened { screen, .. } => {
                run.event(Event::UiScreenOpened(screen), mobs, now_ms)
            }
            ClientFacetMsg::EquipItem { .. } => equipped
                .map(|item| run.event(Event::Equipped(&item), mobs, now_ms))
                .unwrap_or_default(),
            ClientFacetMsg::TakeAllItems { container, .. } if run.take_bag(&container, now_ms) => {
                let items = backstory
                    .as_deref()
                    .map(|backstory| self.content.kits.bag(backstory))
                    .unwrap_or_default();
                player.statics.queue(
                    &self.content.tutorial_level.statics,
                    &BAG_PREFIX,
                    bag_emptied(items.len()),
                );
                player
                    .extra_members
                    .push(interactor_target(facet_of(&BAG_PREFIX)));
                let mut orders: Vec<Order> = items
                    .iter()
                    .map(|item| Order::GiveItem(item.item_id.clone(), 1))
                    .collect();
                let item_ids: Vec<&str> = items.iter().map(|item| item.item_id.as_str()).collect();
                orders.extend(run.event(Event::ContainerLooted { items: &item_ids }, mobs, now_ms));
                orders
            }
            _ => Vec::new(),
        };
        self.carry_out(number, orders, now_ms);
        Ok(())
    }

    fn start_handoffs(&mut self, now_ms: u64) -> Vec<HandoffStart> {
        // The moves into and out of instances go first; their players are frozen then.
        let mut starts = self.instance_transfers(now_ms);
        if self.is_tutorial() {
            starts.extend(self.tutorial_exits(now_ms));
            return starts;
        }
        let Some(cells) = &self.cells else {
            return starts;
        };
        let margin = self.settings.handoff_margin_m;
        let quests = &self.quests;
        let mut query = self
            .world
            .query::<(&mut Player, &Body, &Vitals, Has<admin::GodMode>)>();
        for (mut player, body, vitals, god_mode) in query.iter_mut(&mut self.world) {
            // A dead player stays until its respawn: the next sim could not revive it.
            if player.frozen
                || now_ms < player.no_handoff_before_ms
                || vitals.health.is_dead()
                || travel::moved_by_server(&player)
            {
                continue;
            }
            let position = body.motion.position();
            let target = cells
                .owners
                .handoff_target(cells.me, position, margin)
                .and_then(|owner| cells.sims.get(usize::from(owner)));
            let Some(target) = target else {
                continue;
            };
            player.frozen = true;
            let carried = quests_of(quests, now_ms, &player);
            starts.push(HandoffStart {
                target: target.clone(),
                offer: handoff_offer(&player, body, vitals, now_ms, None, carried, god_mode),
            });
        }
        starts
    }

    /// The tutorial players at the exit or whose client asked to leave, handed to the open-world
    /// sim that owns the start of their beach with the level change (new-player-start note). The
    /// beach is the config's (`start_beach`), else one of the beaches with a known sim, each
    /// with the same chance (retail's pick: Unknown). Only a player whose client has spawned
    /// leaves; without a known open-world sim everyone stays.
    fn tutorial_exits(&mut self, now_ms: u64) -> Vec<HandoffStart> {
        let beaches: Vec<(StartBeach, SimSlot)> = self
            .exit_targets
            .iter()
            .filter(|(beach, _)| self.settings.start_beach.is_none_or(|only| only == *beach))
            .cloned()
            .collect();
        if beaches.is_empty() {
            return Vec::new();
        }
        let dice = &mut self.dice;
        let tutorials = &self.tutorials;
        let kits = &self.content.kits;
        let time_ns = unix_ns(self.server_ms);
        let mut query = self
            .world
            .query::<(&mut Player, &Body, &Vitals, Has<admin::GodMode>)>();
        let mut starts = Vec::new();
        for (mut player, body, vitals, god_mode) in query.iter_mut(&mut self.world) {
            // With the quest running, the client asks to leave after the last video; without
            // it, the exit area ends the tutorial.
            let at_exit =
                !tutorials.contains_key(&player.number) && at_tutorial_exit(body.motion.position());
            let leaves = player.leave_at_ms.is_some_and(|at| now_ms >= at);
            if player.frozen
                || now_ms < player.no_handoff_before_ms
                || !vitals.spawned
                || vitals.health.is_dead()
                || !(leaves || at_exit)
            {
                continue;
            }
            // The empty phasing goes first and the handoff a while later: sent in the same tick,
            // the open world's level change reached the client before it, and the client dropped
            // it (facets note; retail 6310 at 654271 ms, the level change at 654344 ms).
            if leaves {
                match player.phasing_left_ms {
                    None => {
                        player.phasing_left_ms = Some(now_ms);
                        let left = player.flow.left();
                        send_now(&mut self.combat_messages, &player.connection, &[left]);
                        continue;
                    }
                    Some(left_ms) if now_ms < left_ms.saturating_add(PHASING_BEFORE_HANDOFF_MS) => {
                        continue;
                    }
                    // Retail's client acknowledged the empty phasing 4 ms after it (6745).
                    Some(_) if !player.flow.phasing_acknowledged() => {
                        tracing::warn!(
                            player = player.number,
                            "handoff before the client acknowledged the empty phasing"
                        );
                    }
                    Some(_) => {}
                }
            }
            // Two beaches at most.
            let roll = dice.below(u32::try_from(beaches.len()).unwrap_or(u32::MAX));
            let Some((beach, target)) = usize::try_from(roll)
                .ok()
                .and_then(|at| beaches.get(at))
                .cloned()
            else {
                continue;
            };
            player.frozen = true;
            // The player leaves without the tutorial's sword, with its class's bag gear: a run
            // that skipped the beach bag (a skip of the tutorial) gets it here.
            let bag_taken = tutorials
                .get(&player.number)
                .is_some_and(encounter::Tutorial::bag_taken);
            let backstory = player.backstory.clone();
            let number = player.number;
            if let Some(gear) = player.gear.as_mut() {
                gear.remove(TUTORIAL_SWORD, time_ns, ItemReason::Tutorial);
                if !bag_taken {
                    for item in backstory
                        .as_deref()
                        .map(|backstory| kits.bag(backstory))
                        .unwrap_or_default()
                    {
                        if !gear.add(item, 1, ItemReason::Tutorial) {
                            tracing::warn!(player = number, item = %item.item_id, "bag item not given");
                        }
                    }
                }
            }
            starts.push(HandoffStart {
                target,
                offer: handoff_offer(
                    &player,
                    body,
                    vitals,
                    now_ms,
                    Some(beach.start()),
                    // The quest lists the beach sends go above the tutorial's: the client drops
                    // lower versions (live run 12: beach lists at 2 after the tutorial's 0x26).
                    PlayerQuests {
                        tracker_version: player.tracker_shown(),
                        ..PlayerQuests::default()
                    },
                    god_mode,
                ),
            });
        }
        starts
    }

    /// The clock of player `player`'s ALC states at server time `server_ms`: from its first own
    /// state, or from now before it has one, numbered by its client's input when it numbers it.
    /// The life block of the own card: alive or dead since the own spawn (the server time of
    /// the first own state, else now).
    const fn own_life(vitals: &Vitals, spawned_ms: Option<u64>, server_ms: u64) -> VitalsData {
        let since = match spawned_ms {
            Some(spawned) => spawned,
            None => server_ms,
        };
        if vitals.health.is_dead() {
            VitalsData::player_dead(since)
        } else {
            VitalsData::player_alive(since)
        }
    }

    const fn alc_clock(player: &Player, server_ms: u64) -> OwnClock {
        let spawn_ms = match player.own_spawned_ms {
            Some(spawned) => spawned,
            None => server_ms,
        };
        OwnClock::at(spawn_ms, server_ms, player.state_number)
    }

    /// What other players see of `player` now ([`replica`]).
    fn replica_source(
        player: &Player,
        vitals: &Vitals,
        server_ms: u64,
        progression: &Progression,
        status_effects: &nw_content::status_effects::StatusEffectRules,
    ) -> ReplicaSource {
        let clock = Self::alc_clock(player, server_ms);
        let (items, hands, gear_version) = player.gear.as_ref().map_or_else(
            || (Vec::new(), Hands::default(), 0),
            |gear| {
                let shown = gear.visible_items().iter().map(ShownItem::of).collect();
                (shown, gear.hands(), gear.shown_version())
            },
        );
        let fallback;
        let snap = match &player.state_snapshot {
            Some(snap) => snap,
            None => {
                fallback = player.snapshot_state(Position {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                });
                &fallback
            }
        };
        ReplicaSource {
            character: *player.character.as_bytes(),
            name: GhostName::of(&player.name),
            level: progression.level_of(player.experience),
            sequence: snap.sequence,
            upper_sequence: snap.upper_sequence,
            movement: snap.movement,
            look: player.look,
            health: vitals.health.current(),
            max_health: vitals.health.max(),
            view: snap.view,
            facing: snap.facing,
            number: player.state_number,
            action: snap.action,
            upper: snap.upper,
            posture: snap.posture,
            flags: snap.flags,
            stamina_segments: snap.stamina_segments,
            movement_accuracy: snap.movement_accuracy,
            blocking: vitals.blocking(),
            spawned_ms: clock.spawn_ms,
            gear_version,
            items,
            hands,
            in_combat: player.combat.in_combat(),
            target: vitals.lock_target(),
            looking_through_loadout: player.looking_through_loadout,
            team: player.last_team,
            mount: player.mount.remote(),
            name_tag: player.name_tag(),
            social: player.shown_social(),
            faction: player.public_faction(),
            remote_effects: player.status_effects.remote_entries(status_effects),
        }
    }

    fn ghosts_out(&mut self) -> Vec<(BusId, Vec<Ghost>)> {
        let mut lists: BTreeMap<BusId, Vec<Ghost>> = BTreeMap::new();
        if let Some(cells) = &self.cells {
            let radius = self.settings.interest_radius_m;
            let mut query = self.world.query::<(&Player, &Body, &Vitals)>();
            // A dead player is no ghost: the mobs of other sims forget it too.
            for (player, body, vitals) in query
                .iter(&self.world)
                .filter(|(_, _, vitals)| !vitals.health.is_dead())
            {
                let position = body.motion.position();
                let ghost = Self::replica_source(
                    player,
                    vitals,
                    self.server_ms,
                    &self.content.progression,
                    &self.content.status_effects,
                )
                .ghost();
                for owner in cells.owners.others_within(cells.me, position, radius) {
                    if let Some(sim) = cells.sims.get(usize::from(owner)) {
                        lists.entry(sim.id.clone()).or_default().push(Ghost {
                            entity: player.number,
                            position: Point::from(position),
                            mob: None,
                            player: Some(ghost),
                        });
                    }
                }
            }
            for (entity, position, state) in self.mobs.awake_states() {
                for owner in cells.owners.others_within(cells.me, position, radius) {
                    if let Some(sim) = cells.sims.get(usize::from(owner)) {
                        lists.entry(sim.id.clone()).or_default().push(Ghost {
                            entity,
                            position: Point::from(position),
                            mob: Some(state),
                            player: None,
                        });
                    }
                }
            }
        }
        for target in &self.ghost_targets {
            lists.entry(target.clone()).or_default();
        }
        self.ghost_targets = lists
            .iter()
            .filter(|(_, ghosts)| !ghosts.is_empty())
            .map(|(target, _)| target.clone())
            .collect();
        lists.into_iter().collect()
    }

    /// Moves the player's state on to its client's newest record at `now_ms` (server time
    /// `server_time`), and its slayer state with it: one step for each own state. The body is at
    /// `place` then: every ALC field of this state number is frozen in [`Player::state_snapshot`].
    fn step_state(
        player: &mut Player,
        place: Position,
        (now_ms, server_time): (u64, u64),
        lead: u16,
    ) {
        if let Some(counter) = player.input_counter {
            // The state's time is its record's on the client's clock, as retail stamps it.
            let record_time = player.input_clock_ms.map_or(server_time, |clock| {
                server_time.saturating_sub(now_ms.saturating_sub(clock))
            });
            player.state_number = Some(StateNumber::after(
                player.state_number,
                own_state_counter(lead, counter),
                record_time,
            ));
        }
        let clock = Self::alc_clock(player, server_time);
        player
            .slayer
            .advance(clock.stamp().id, clock.since_spawn_ms);
        player.state_snapshot = Some(player.snapshot_state(place));
    }

    /// A bundle for every player that is not frozen, on `tick_threads` threads for a large world.
    fn bundles(&mut self, now_ms: u64, server_time: u64) -> Result<Bundled, MessageError> {
        let started = Instant::now();
        let mut bodies = self.world.query::<(&Player, &Body)>();
        let mut everyone: Vec<(u64, Position)> = bodies
            .iter(&self.world)
            .map(|(player, body)| (player.number, body.motion.position()))
            .collect();
        let own: HashSet<u64> = everyone.iter().map(|(number, _)| *number).collect();
        let mut cards: HashMap<u64, MobCard> = HashMap::new();
        // The state numbers and the actions move on to this tick: the own state and the players
        // who see it get the same, and the half tick sends that state again ([`remote_now`]).
        let lead = self.settings.own_state_lead;
        for (mut player, body) in self
            .world
            .query::<(&mut Player, &Body)>()
            .iter_mut(&mut self.world)
        {
            Self::step_state(
                &mut player,
                body.motion.position(),
                (now_ms, server_time),
                lead,
            );
        }
        // Every player as the players who see it get it this tick: ours at the place of their
        // state's number ([`Player::state_place`]), then the ghosts' at theirs.
        let mut sources: Vec<(u64, ReplicaSource, Option<Position>)> = self
            .world
            .query::<(&Player, &Vitals)>()
            .iter(&self.world)
            .map(|(player, vitals)| {
                (
                    player.number,
                    Self::replica_source(
                        player,
                        vitals,
                        server_time,
                        &self.content.progression,
                        &self.content.status_effects,
                    ),
                    player.state_place(),
                )
            })
            .collect();
        for ghost in self.ghosts.values().flat_map(|ghosts| &ghosts.entities) {
            if ghost.mob.is_none() && !own.contains(&ghost.entity) {
                everyone.push((ghost.entity, ghost.position));
                if let Some(player) = &ghost.player {
                    sources.push((ghost.entity, ReplicaSource::of_ghost(player), None));
                }
            }
        }
        let mut replicas: HashMap<u64, Replica> = HashMap::with_capacity(sources.len());
        let mut memory = HashMap::with_capacity(sources.len());
        let places: HashMap<u64, Position> = everyone.iter().copied().collect();
        for (number, source, state_place) in sources {
            let Some(position) = state_place.or_else(|| places.get(&number).copied()) else {
                continue;
            };
            let seen = self.replica_memory.get(&number);
            let (replica, now_seen) = Replica::new(source, position, seen, server_time);
            replicas.insert(number, replica);
            memory.insert(number, now_seen);
        }
        self.replica_memory = memory;
        // A dead mob is sent only with a prefab, whose death states play its death; without one
        // it is not sent (M6-B spec section 5.6).
        let content = Arc::clone(&self.content);
        let shown = |state: &MobGhost| {
            state.health > 0 || content.mob_looks.look(state.vitals_id, None).is_some()
        };
        let mobs: Vec<(u64, Position, MobGhost)> = self
            .mob_states()
            .filter(|(_, _, state)| shown(state))
            .collect();
        // A personal mob's timeline starts when its owner's client can see it: the first state
        // then carries the spawn fragment, as on retail (live 2026-09-12: a sailor whose first
        // state came after the spawn fragment ended stayed invisible).
        let spawned: HashSet<u64> = self
            .world
            .query::<(&Player, &Vitals)>()
            .iter(&self.world)
            .filter(|(_, vitals)| vitals.spawned)
            .map(|(player, _)| player.number)
            .collect();
        // Where each player is, for the facing of the mobs that fight it.
        let positions: HashMap<u64, Position> = everyone.iter().copied().collect();
        for (entity, position, state) in mobs {
            everyone.push((entity, position));
            if self.mobs.health(entity).is_some() {
                nw_messages::hold_raw_id(self.raw_ids, entity);
            }
            let owner = self.mobs.owner(entity);
            let mut card = card_of(entity, position, state, owner);
            card.rotation = self
                .mobs
                .hit_box(entity)
                .map(|hit_box| hit_box.spawn_rotation());
            card.server_ms = server_time;
            // Only the tutorial's own mobs: every retail tutorial creature has its look target on
            // component 4; other prefabs use that component for other states.
            if let Some(target) = self.mobs.target(entity).filter(|_| owner.is_some()) {
                card.look_target_changed = self.look_targets.insert(entity, target) != Some(target);
            }
            card.look_target = self.look_targets.get(&entity).copied().map(facet_entity);
            let previous = self.mob_health_shown.insert(entity, state.health);
            card.health_changed = previous != Some(state.health);
            card.first_damage = card.health_changed
                && previous == Some(state.max_health)
                && state.health < state.max_health;
            card.invulnerable = self.mobs.invulnerable(entity);
            card.invulnerable_changed = self
                .invulnerable_shown
                .insert(entity, card.invulnerable)
                .is_some_and(|shown| shown != card.invulnerable);
            if let Some(&phase) = self.boss_phases.get(&entity) {
                let shown = self.boss_phases_shown.insert(entity, phase);
                card.boss_phase = Some(phase);
                card.boss_phase_changed = shown != Some(phase);
            }
            let effects = self
                .mob_effects
                .get(&entity)
                .map(|held| held.remote_entries(&content.status_effects))
                .unwrap_or_default();
            let shown = self.mob_effects_shown.get(&entity);
            if shown.is_some_and(|(_, entries)| *entries != effects)
                || (shown.is_none() && !effects.is_empty())
            {
                let version = shown.map_or(0, |(version, _)| *version) + 1;
                self.mob_effects_shown.insert(entity, (version, effects));
                card.remote_effects_changed = true;
            }
            card.remote_effects = self.mob_effects_shown.get(&entity).cloned();
            card.skinned = self.skinned.contains_key(&entity);
            card.skinned_changed = card.skinned && self.skinned_shown.insert(entity);
            card.blocking = self.mobs.blocking(entity);
            let was_blocking = self.blocks_shown.insert(entity, card.blocking);
            card.blocking_changed = was_blocking.map_or(card.blocking, |was| was != card.blocking);
            card.guard = self.mobs.guard(entity);
            card.affiliations = self
                .outpost_rush_summon_team(entity)
                .map(members::summon_affiliations);
            let unseen = owner.is_some_and(|owner| !spawned.contains(&owner));
            let mut alc_component = None;
            if let Some(look) = content
                .mob_looks
                .look(state.vitals_id, card.asset)
                .filter(|look| look.alc.is_some() && !unseen)
            {
                let target = self
                    .mobs
                    .target(entity)
                    .and_then(|target| positions.get(&target).copied());
                let pose = MobPose {
                    position,
                    fighting: self.mobs.fighting(entity).unwrap_or(false),
                    dead: state.health == 0,
                    target,
                    phase_two: self.mobs.phase_two(entity).is_some(),
                    tree: tree_pose(
                        &self.mobs,
                        &content.creature_animations,
                        (entity, look.asset.id),
                        &mut self.unnumbered_actions,
                    ),
                };
                let frame = self.mob_timelines.advance(
                    entity,
                    server_time,
                    &pose,
                    self.creature_animations.get(&look.asset.id),
                );
                if frame.alert_started {
                    self.mobs.freeze(entity, now_ms + ALERT_STAND_MS);
                }
                if let Some(length_ms) = self.mob_timelines.take_reaction(entity) {
                    self.mobs.react(entity, now_ms, length_ms);
                }
                card.alc = Some(frame);
                alc_component = match look.place {
                    PrefabPlace::Alc(component) => Some(component),
                    PrefabPlace::Position(_) => None,
                };
            }
            // The guard's segments go with the card and with the next state after each change;
            // a change waits for a state.
            card.guard_segments = self.guard_segments(entity);
            card.guard_segments_changed = card.guard_segments.is_some()
                && card.guard_segments != self.guard_segments_shown.get(&entity).copied();
            let stepped = card.alc.as_ref().is_some_and(|frame| frame.step.is_some());
            if let Some(segments) = card.guard_segments.filter(|_| stepped) {
                self.guard_segments_shown.insert(entity, segments);
            }
            if let Some(component) = alc_component {
                card.step_copy = self.mob_copies.at_tick(entity, component, card.new_step());
            }
            cards.insert(entity, card);
        }
        let shown: HashSet<u64> = cards.keys().copied().collect();
        self.mob_timelines.keep_only(&shown);
        self.mob_copies.keep_only(&shown);
        self.mob_health_shown
            .retain(|entity, _| shown.contains(entity));
        self.invulnerable_shown
            .retain(|entity, _| shown.contains(entity));
        self.boss_phases_shown
            .retain(|entity, _| shown.contains(entity));
        self.mob_effects_shown
            .retain(|entity, _| shown.contains(entity));
        self.look_targets.retain(|entity, _| shown.contains(entity));
        let mobs = &self.mobs;
        self.boss_phases
            .retain(|entity, _| mobs.health(*entity).is_some());
        // A corpse leaves the skinned ones when its mob lives again or is gone.
        self.skinned
            .retain(|entity, _| mobs.health(*entity) == Some(0));
        let skinned = &self.skinned;
        self.skinned_shown
            .retain(|entity| skinned.contains_key(entity));
        self.blocks_shown
            .retain(|entity, _| mobs.health(*entity).is_some());
        self.unnumbered_actions
            .retain(|(entity, _)| mobs.health(*entity).is_some());
        self.guard_segments_shown
            .retain(|entity, _| mobs.health(*entity).is_some());
        // The radius is checked at start to be a finite number above 0.
        let Some(mut grid) = SpatialGrid::new(self.settings.interest_radius_m) else {
            return Ok(Bundled::default());
        };
        for (number, position) in &everyone {
            grid.insert(*number, *position);
        }
        let cards_seconds = started.elapsed().as_secs_f64();
        let input_throttled = self.throttle_window.throttled(now_ms);
        let near = Neighbourhood {
            grid: &grid,
            positions: everyone.iter().copied().collect(),
            cards,
            mob_looks: &content.mob_looks,
            level: &content.tutorial_level,
            nodes: &self.nodes,
            encounter_roots: &self.encounter_roots,
            encounter_objects: &self.encounter_objects,
            stations: (!self.is_tutorial()).then_some(&self.stations),
            quest_objects: &content.quest_objects,
            locked_doors: &content.locked_doors,
            view_radius_m: self.settings.interest_radius_m,
            bags: &self.bags,
            performances: &self.performances,
            progression: &content.progression,
            cooldown_abilities: &content.cooldown_abilities,
            store: &content.store,
            entitlement_indexes: &content.entitlement_indexes,
            reset_clock: content.loot_limits.as_ref().map(|rules| rules.clock),
            shops: &content.shops,
            equip_loads: &content.equip_loads,
            mutations: &content.mutations,
            mutation_unix_s: self.unix_s(),
            territories: &self.territories,
            world_map: &self.world_map,
            charting: &content.charting,
            territory_projects: &content.territory_projects,
            wars: &self.wars,
            war_unix_ms: self.unix_ms(),
            replicas,
            world_id: self.settings.world_id,
            now_ms,
            server_time,
            input_throttled,
        };
        let mut query = self.world.query::<(&mut Player, &Body, &Vitals)>();
        let mut players: Vec<(Mut<Player>, &Body, &Vitals)> =
            query.iter_mut(&mut self.world).collect();
        let threads = self
            .settings
            .tick_threads
            .min(players.len() / PLAYERS_PER_BUNDLE_THREAD)
            .max(1);
        let parts = crate::tick_pool::map_parts(&mut players, threads, JoinSite::Bundles, |part| {
            near.bundles_of(part)
        });
        let mut bundled = Bundled {
            cards_seconds,
            ..Bundled::default()
        };
        self.tick_replicas = near.replicas;
        for part in parts {
            let part = part?;
            bundled.outgoing.extend(part.outgoing);
            bundled.members += part.members;
        }
        Ok(bundled)
    }

    /// Refuses a new player that would break a world rule.
    fn check(&mut self, arrival: &Arrival) -> Result<(), WorldError> {
        if self.by_connection.contains_key(&arrival.connection) {
            return Err(WorldError::AlreadyJoined(arrival.connection.clone()));
        }
        if self.player_of(arrival.character).is_some() {
            return Err(WorldError::CharacterInWorld(arrival.character));
        }
        if self.players() >= self.settings.max_players as usize {
            return Err(WorldError::Full);
        }
        let position = arrival.position;
        if WorldPosition::from_metres(position.x, position.y, position.z).is_none() {
            return Err(WorldError::NotFinite);
        }
        if !self.may_enter(arrival.character) {
            return Err(WorldError::NotInInstance(arrival.character));
        }
        Ok(())
    }

    fn spawn(
        &mut self,
        mut arrival: Arrival,
        motion: Motion,
        replication: Replication,
        last_time_synch_ms: u64,
        handoffs: u64,
        no_handoff_before_ms: u64,
    ) {
        nw_messages::hold_raw_id(self.raw_ids, arrival.number);
        let kept_effects = std::mem::take(&mut arrival.progression.status_effects);
        // A player that comes in at health 0 is dead: it respawns as any dead player does.
        let mut vitals = Vitals::new(arrival.health, arrival.spawned);
        if arrival.health.is_dead() {
            vitals.dead_since_ms = Some(self.last_now_ms);
        }
        let mut abilities = abilities::AbilityRun::default();
        if let Some(saved) = arrival.progression.vitals {
            abilities.mana.restore(from_milli(saved.mana_milli));
        }
        abilities.restore_cooldowns(
            &arrival.progression.ability_cooldowns,
            (self.last_now_ms, self.server_ms),
        );
        let arrival_masteries = tradeskill::arrival_masteries(
            &arrival.progression.masteries,
            arrival.backstory.as_deref(),
            &self.content,
        );
        let season = seasons::SeasonPass::arrive(
            &arrival.progression.season,
            &self.content.seasons,
            unix_ns(self.server_ms),
            &mut self.dice,
        );
        let entity = self
            .world
            .spawn((
                Player {
                    connection: arrival.connection.clone(),
                    character: arrival.character,
                    name: arrival.name,
                    look: arrival.look,
                    gear: match &arrival.items {
                        Some(items) => {
                            let mut gear = Gear::carried_in(
                                &self.content.kits,
                                arrival.character,
                                items,
                                arrival.drawn_weapon,
                                arrival.active_weapon,
                            )
                            .above(arrival.list_versions.items);
                            gear.restore_inventory(&self.content.kits, &arrival.inventory);
                            if !arrival.saved {
                                gear.mark_unsaved();
                            }
                            Some(gear)
                        }
                        None => Gear::starter(
                            &self.content.kits,
                            arrival.character,
                            arrival.backstory.as_deref(),
                        )
                        .map(|gear| gear.with_tools(&self.content.kits, &self.content.start_tools)),
                    },
                    item_changes: storage_search::ItemChanges::default(),
                    backstory: arrival.backstory,
                    number: arrival.number,
                    bundles_sent: replication.bundles_sent,
                    bundled_ticks: 0,
                    last_time_synch_ms,
                    day_phase: arrival.spawned.then(|| {
                        (
                            nw_messages::FacetHeader::of(
                                nw_messages::facet::component::TIME,
                                arrival.number,
                            ),
                            None,
                        )
                    }),
                    interest: Interest::new(
                        self.settings.interest_radius_m,
                        self.settings.max_visible_players,
                    ),
                    slots: replication.slots,
                    own_card_sent: false,
                    own_card_due_ms: arrival.own_card_due_ms,
                    own_card_bundle: None,
                    login: arrival.login,
                    own_card_sent_ms: 0,
                    others_due_ms: if arrival.spawned { Some(0) } else { None },
                    client_context: arrival.client_context,
                    flow: arrival.flow,
                    leave_at_ms: None,
                    phasing_left_ms: None,
                    moved: false,
                    move_facing: None,
                    push: None,
                    tracked: TrackedBody::new(motion.position()),
                    input_counter: None,
                    input_time: InputTime::default(),
                    stop_sync: StopSync::default(),
                    input_clock_ms: None,
                    state_number: None,
                    state_snapshot: None,
                    view: None,
                    facing: facing::Facing::default(),
                    camera: None,
                    aim: None,
                    view_sent: None,
                    slayer: slayer::SlayerTrack::default(),
                    remote_plan: replica::RemotePlan::default(),
                    throttle: input_throttle::OwnThrottle::default(),
                    own_floor: own_floor::OwnFloorBit::default(),
                    auto_pin: arrival.auto_pin,
                    holds: arrival.holds,
                    pvp_flagged: arrival.pvp_flagged,
                    fort_experience_bonus: false,
                    territory_experience_share: 0.0,
                    afflictions: afflictions::AfflictionMeters::default(),
                    pvp_wait: faction::PvpFlagWait::wanted(
                        arrival.progression.pvp_wanted && !arrival.pvp_flagged,
                        arrival.pvp_flag_left_ms,
                    ),
                    ffa: faction::FfaWatch::default(),
                    own_places: OwnPlaces::default(),
                    own_copy: None,
                    footing: Footing::SPAWN,
                    footing_sent: Footing::SPAWN,
                    teleport_step: None,
                    refused_since_ms: None,
                    last_grounded: Some(motion.position()),
                    camera_held_until_ms: None,
                    looking_through_loadout: false,
                    loadout_change_due: false,
                    last_team: None,
                    own_spawned_ms: None,
                    teleports: 0,
                    migrations: 0,
                    quest: None,
                    done_quests: arrival.quests.done.clone(),
                    quest_cooldowns: arrival.quests.cooldowns.clone(),
                    quests_unsaved: !arrival.saved,
                    tracker_floor: arrival.quests.tracker_version,
                    experience: arrival.progression.experience,
                    experience_changed: false,
                    rested: rested::RestedPool::at_join(
                        &self.content.progression,
                        arrival.progression.experience,
                        arrival.progression.rested_experience,
                        arrival.progression.away_ns,
                    ),
                    community_goals: arrival.progression.community_goals.clone(),
                    coins: arrival.progression.coins,
                    coins_changed: false,
                    coin_changes: Vec::new(),
                    loot: loot_bag::PlayerLoot::arriving(
                        &arrival.progression.loot_limits,
                        &arrival.progression.loot_tracker,
                    ),
                    progression_saved: arrival.saved.then(|| arrival.progression.clone()),
                    masteries: progression::Masteries::of(
                        &arrival_masteries,
                        &self.content.progression,
                        arrival.mastery_versions,
                    )
                    .with_points(
                        &arrival.progression.weapon_points,
                        &self.content.progression,
                    )
                    .with_territory_points(&arrival.progression.territory_points)
                    .with_slots(
                        &arrival.progression.ability_slots,
                        &self.content.progression,
                    ),
                    attributes: points::Attributes::of(
                        &arrival.progression.attributes,
                        arrival.attribute_version,
                    ),
                    meta: meta_achievements::MetaState::of(
                        &arrival.progression.meta_counters,
                        &arrival.progression.meta_completed,
                    ),
                    title: arrival.progression.title,
                    // The card carries both ([`Player::shown_social`]).
                    title_changed: false,
                    pronoun: arrival.progression.pronoun,
                    pronoun_changed: false,
                    chatting: nw_messages::NOT_CHATTING,
                    chatting_until_ms: 0,
                    chatting_changed: false,
                    look_change: None,
                    look_flag: nw_messages::appearance::LOOK_UNCHANGED,
                    afk: afk::AfkWatch::default(),
                    level_sent: None,
                    game_master: arrival.game_master,
                    account_in_probation: arrival.account_in_probation,
                    account: arrival.account,
                    entitlements: arrival.entitlements.clone(),
                    balances: arrival.balances.clone(),
                    entitlements_changed: false,
                    station: None,
                    station_interaction: None,
                    faction: arrival.progression.faction,
                    course: quick_course::PlayerCourse::default(),
                    recipe_cooldowns: RecipeCooldownCounts::from_counts(
                        arrival
                            .progression
                            .recipe_cooldowns
                            .iter()
                            .map(|count| CooldownCount {
                                recipe: count.recipe_id.clone(),
                                count: count.count,
                                ends_ns: count.ends_ns,
                            }),
                    ),
                    last_interaction: None,
                    open_interaction: None,
                    open_board: None,
                    board_version: arrival.list_versions.board,
                    faction_offers: None,
                    interaction: None,
                    territories: Vec::new(),
                    last_zone: None,
                    travel: travel::TravelState::of(
                        arrival.progression.travel.clone(),
                        arrival.list_versions,
                    ),
                    strikes: quest_objects::Strikes::default(),
                    detected: HashSet::new(),
                    // The client gets the running ones with the first bundles.
                    cooldowns: arrival
                        .progression
                        .consumable_cooldowns
                        .iter()
                        .map(|cooldown| ConsumableCooldown {
                            consumable: cooldown.consumable,
                            end_us: cooldown.end_us,
                            group: cooldown.group,
                            started_by: cooldown.started_by,
                        })
                        .collect(),
                    cooldowns_changed: !arrival.progression.consumable_cooldowns.is_empty(),
                    shop_purchases: arrival.progression.shop_purchases.clone(),
                    shop_purchases_changed: false,
                    next_daily_sent_ns: None,
                    item_effects: item_calls::ItemEffects::default(),
                    status_effects: status_effects::StatusEffects::default(),
                    passives: passives::PassiveReady::default(),
                    fall: fall_damage::FallTrack::default(),
                    health_sent: None,
                    deaths_door_sent: false,
                    health_max_sent: None,
                    life_ms: 0,
                    stamina: arrival
                        .progression
                        .vitals
                        .map_or_else(Stamina::default, |saved| {
                            Stamina::restored(from_milli(saved.stamina_milli))
                        }),
                    abilities,
                    attack_playing: None,
                    // The clock of the last tick: a sim ticks before its first admit.
                    mount: mount::PlayerMount::of(
                        &arrival.progression.mounts,
                        self.last_now_ms,
                        self.server_ms,
                    )
                    .above(arrival.list_versions.mount),
                    fishing: fishing::PlayerFishing::continuing(
                        arrival.fishing_sequence,
                        arrival.list_versions.fishing,
                        arrival.progression.fishing_bait.clone(),
                    ),
                    music: music::PlayerMusicState::of(&arrival.progression.music),
                    notifications: notifications::ShownNotifications::of(
                        &arrival.progression.notifications,
                    ),
                    combat: CombatTimer::default(),
                    list_version: arrival.list_versions.lists.max(FIRST_VERSION),
                    extra_members: Vec::new(),
                    game_events: game_event_log::GameEventLog::default(),
                    social: social_states::PlayerSocial::default(),
                    gathers: GatherCounters::default(),
                    gather_impacts: gathering::GatherImpacts::default(),
                    capsule_fits: nw_sim_core::cage_body::ControllerFits::default(),
                    cyclic_turns: arrival
                        .progression
                        .cyclic_turns
                        .iter()
                        .map(|(stone, turns)| (stone.clone(), *turns))
                        .collect(),
                    node_versions: HashMap::new(),
                    encounter_root_versions: HashMap::new(),
                    encounter_object_versions: HashMap::new(),
                    bag_versions: HashMap::new(),
                    ended_gather: None,
                    name_tag_gather: None,
                    name_tag_set: false,
                    statics: StaticViews::default(),
                    assets: AssetViews::default(),
                    solids: None,
                    arena: instances::ArenaPlayer::of(arrival.progression.arena.clone()),
                    season,
                    war: wars::WarView::default(),
                    queue: queue::QueuePlayer::default(),
                    mutation_view: mutations::ScheduleView::default(),
                    claims_sent: None,
                    map_sent: None,
                    desk: governance::PlayerDesk::default(),
                    frozen: false,
                    held_credits: Vec::new(),
                    taken_credits: (!arrival.login).then(Vec::new),
                    handoffs,
                    no_handoff_before_ms,
                },
                Body { motion },
                vitals,
            ))
            .id();
        if arrival.god_mode {
            self.world.entity_mut(entity).insert(admin::GodMode);
        }
        self.by_connection.insert(arrival.connection, entity);
        self.camp_arrived(entity);
        self.restore_consumable_effects(entity, &kept_effects);
    }

    fn leave_all(&mut self, connections: &[ConnectionRef]) -> Vec<Departure> {
        connections
            .iter()
            .filter_map(|connection| self.leave(connection))
            .collect()
    }

    fn player_of(&mut self, character: Uuid) -> Option<Entity> {
        let mut query = self.world.query::<(Entity, &Player)>();
        query
            .iter(&self.world)
            .find(|(_, player)| player.character == character)
            .map(|(entity, _)| entity)
    }

    /// The departure of `entity` with all its items (outside the tutorial).
    fn departure(&self, entity: Entity) -> Option<Departure> {
        let player = self.world.get::<Player>(entity)?;
        let body = self.world.get::<Body>(entity)?;
        let saves = !self.is_tutorial();
        let items = player.gear.as_ref().filter(|_| saves).map(Gear::carried);
        let saved_quests = saves.then(|| quests_of(&self.quests, self.last_now_ms, player));
        let progression = saves.then(|| player.progression());
        Some(departure_of(player, body, items, saved_quests, progression))
    }
}

/// Where `shove` moves a player at `from` away from or toward a mob at `mob_at`, on the line
/// between them: away at the player's height, toward the mob at the mob's (it lands on the
/// mob's floor); `None` when they stand on one spot.
fn shoved_to(from: Position, mob_at: Position, shove: Shove) -> Option<Position> {
    let distance = from.horizontal_distance(mob_at);
    if distance <= f32::EPSILON {
        return None;
    }
    let (east, north) = (
        (from.x - mob_at.x) / distance,
        (from.y - mob_at.y) / distance,
    );
    let (base, metres) = match shove {
        Shove::To(metres) => (mob_at, metres),
        Shove::Away(metres) => (from, metres),
    };
    Some(Position {
        x: base.x + east * metres,
        y: base.y + north * metres,
        z: base.z,
    })
}

/// Queues `messages` for the client of `connection` on the reliable message channel; a message
/// that cannot be encoded is logged and left out.
pub(crate) fn send_now(
    outgoing: &mut Vec<Outgoing>,
    connection: &ConnectionRef,
    messages: &[ServerMessage],
) {
    let envelopes: Vec<Vec<u8>> = messages
        .iter()
        .filter_map(|message| {
            message
                .envelope()
                .inspect_err(|error| tracing::warn!(%error, "message not sent"))
                .ok()
        })
        .collect();
    if !envelopes.is_empty() {
        outgoing.push(Outgoing {
            connection: connection.clone(),
            channel: MESSAGE_CHANNEL,
            reliable: true,
            envelopes,
        });
    }
}

/// The messages when mob `mob` picks player `number` as its target (2415); a sailor's tutorial
/// AI also saw the player (955; live-tutorial note, section 7).
fn targeted(number: u64, mob: u64, tutorial_ai: bool) -> Vec<ServerMessage> {
    use nw_messages::facet::component;
    let mut messages = vec![
        ServerMessage::SelectedAsTarget(SelectedAsTargetMsg(TargetMsg {
            header: nw_messages::FacetHeader::of(component::AI_TARGETABLE, number),
            creature: facet_entity(mob),
        })),
        ServerMessage::HomingOverride(nw_messages::HomingOverrideMsg::clear(number)),
    ];
    if tutorial_ai {
        messages.push(ServerMessage::PlayerSeenByAi(PlayerSeenByAiMsg {
            header: nw_messages::FacetHeader::of_child(
                component::TUTORIAL_AI,
                component::TUTORIAL_AI_CHILD,
                mob,
            ),
        }));
    }
    messages
}

/// The messages when mob `mob`, whose `CharacterComponent` is `collision`, dies near player
/// `number`: it drops the player as its target (3916) and stops colliding (1793).
fn died(number: u64, mob: u64, collision: u64) -> [ServerMessage; 2] {
    use nw_messages::facet::component;
    [
        ServerMessage::UnselectedAsTarget(UnselectedAsTargetMsg(TargetMsg {
            header: nw_messages::FacetHeader::of(component::AI_TARGETABLE, number),
            creature: facet_entity(mob),
        })),
        ServerMessage::DisableCollision(DisableCollisionMsg {
            header: nw_messages::FacetHeader::of(collision, mob),
        }),
    ]
}

/// The display name string id of the ruin chest (the retail answer).
const CHEST_DISPLAY_NAME: &[u8] = b"@LootContainer_AncientSmall_DisplayName";
/// The validation result of an accepted interaction.
const INTERACTION_ACCEPTED: u8 = 1;

/// The entity number whose facet entity is that of the static entity `target` (its first eight
/// bytes reversed, as for a player).
fn facet_number(target: &[u8; nw_messages::wire::RAW_ID_LEN]) -> u64 {
    let mut first = [0; 8];
    first.copy_from_slice(&target[..8]);
    u64::from_be_bytes(first)
}

/// The answer to player `number`'s gather `request` (3743; ftue-static-entities note, section
/// 5): `status` 1 accepts it, 2 refuses a busy one; the chest's accept names it (`name`), an
/// open-world node's names nothing.
fn gather_answer(
    number: u64,
    request: InteractionRequest,
    status: u8,
    name: &[u8],
) -> ServerMessage {
    ServerMessage::InteractionValidated(InteractionValidatedMsg {
        header: nw_messages::FacetHeader::of(nw_messages::facet::component::INTERACTOR, number),
        target: request.target,
        target_entity: request.target_entity,
        interaction: request.interaction,
        kind: request.kind,
        status,
        name: name.to_vec(),
        extra: 0,
        // An id of unknown meaning: one per player and interaction.
        id: *Uuid::new_v5(
            &Uuid::from_u64_pair(number, request.interaction),
            &request.target,
        )
        .as_bytes(),
    })
}

/// The end of player `number`'s gather `request`: the interaction ends (3746) and the chest's
/// gathering stops (2724).
fn gather_end(number: u64, request: InteractionRequest) -> [ServerMessage; 2] {
    [
        ServerMessage::InteractionEnded(InteractionEndedMsg {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::INTERACTOR, number),
        }),
        gather_interrupted(request),
    ]
}

/// The gathering of the object of `request` stops (2724, to its gatherable controller).
fn gather_interrupted(request: InteractionRequest) -> ServerMessage {
    ServerMessage::GatheringInterrupted(GatheringInterruptedMsg {
        header: nw_messages::FacetHeader::of(
            nw_messages::facet::component::CHEST_GATHERABLE_CONTROLLER,
            facet_number(&request.target),
        ),
    })
}

fn departure_of(
    player: &Player,
    body: &Body,
    items: Option<Vec<CarriedItem>>,
    quests: Option<PlayerQuests>,
    progression: Option<PlayerProgression>,
) -> Departure {
    let inventory = items
        .as_ref()
        .and(player.gear.as_ref())
        .map(Gear::inventory);
    Departure {
        connection: player.connection.clone(),
        character: player.character,
        account: player.account,
        position: body.motion.position(),
        moved_at_ms: body.motion.moved_ms(),
        quests,
        items,
        inventory,
        progression,
        female: player.look.is_some_and(|look| look.is_female()),
    }
}

/// The quests of `player` to save or carry: its running quests (from `quests`, at `now_ms`) and
/// its done list.
fn quests_of(
    quests: &HashMap<u64, Vec<ActiveQuest>>,
    now_ms: u64,
    player: &Player,
) -> PlayerQuests {
    PlayerQuests {
        active: quests
            .get(&player.number)
            .into_iter()
            .flatten()
            .map(|quest| {
                let run = QuestRun {
                    mission: quest.take,
                    ..quest.run.export(now_ms)
                };
                (quest.def.id.clone(), run)
            })
            .collect(),
        done: player.done_quests.clone(),
        cooldowns: player.quest_cooldowns.clone(),
        tracker_version: player.tracker_shown(),
    }
}

impl SimWorld {
    /// How far a push of player `entity` from `from` toward `to` goes: over the floor the
    /// players walked, to the first wall of its ground (the level's and the solids it sees).
    fn push_reach(&self, entity: Entity, from: Position, to: Position) -> Position {
        let solids = self
            .world
            .get::<Player>(entity)
            .and_then(|player| player.solids.clone());
        match solids {
            Some(solids) => {
                self.walked_floor
                    .reach(from, to, &LevelGround::new(&*self.ground, solids))
            }
            None => self.walked_floor.reach(from, to, &*self.ground),
        }
    }
}

/// What mob `entity` of the creature slice `asset` shows from its tree, when it runs one: the
/// numbers of the action it plays in the creature's files (`table`), its tag state, and its
/// facing once it turned.
///
/// An action that the creature's files do not number goes out as a numbered action of the same
/// fragment ([`crate::mob_ai::MobAi::action_of_fragment`]). With none of those, or with a fragment that has no
/// number, nothing can go to the client: the mob shows its idle ([`mob_timeline`]), and the
/// first time for each mob and action (`logged`) a debug line says so. Live 2026-11-26 05:28:32 UTC on: the knife priest
/// (archetype 932) ran with the unnumbered `Move_Combat_Blocking` and glided in the idle pose
/// (the grid rule of `content-tool ai-data` now resolves its run to `Move_Combat`).
fn tree_pose(
    mobs: &Mobs,
    table: &CreatureAnimations,
    (entity, asset): (u64, [u8; ASSET_ID_LEN]),
    logged: &mut HashSet<(u64, u32)>,
) -> Option<TreePose> {
    let mind = mobs.tree(entity)?;
    let creature = table.get(&asset);
    let entry =
        mobs.shown(entity)
            .zip(creature)
            .and_then(|((shown, action, fragment), creature)| {
                // An action without a client number shows as a numbered action of its fragment.
                let numbered = creature.action(action).or_else(|| {
                    mobs.ai()
                        .action_of_fragment(mind.archetype(), fragment, |name| {
                            creature.action(name).is_some()
                        })
                        .and_then(|name| creature.action(name))
                });
                let numbers = creature.fragment(fragment).zip(numbered);
                if numbers.is_none() && logged.insert((entity, shown.action)) {
                    tracing::debug!(
                        mob = entity,
                        archetype = mind.archetype(),
                        action,
                        fragment,
                        "mob action without a client number"
                    );
                }
                let (fragment, action) = numbers?;
                Some(TreeEntry {
                    fragment,
                    action,
                    serial: shown.serial,
                })
            });
    let tag_names: Vec<&str> = mind.tags().iter().map(|tag| mobs.ai().name(*tag)).collect();
    Some(TreePose {
        entry,
        tags: creature.map_or([0; FRAG_TAGS_LEN], |creature| {
            creature.tag_state(&[], &tag_names)
        }),
        facing: mind.turned().then_some(mind.yaw()),
    })
}

/// What the bundle step of one tick reads: everyone's position, in a grid, and the cards of the
/// living mobs.
struct Neighbourhood<'a> {
    grid: &'a SpatialGrid<u64>,
    positions: HashMap<u64, Position>,
    cards: HashMap<u64, MobCard>,
    mob_looks: &'a MobLooks,
    /// The tutorial level's static and asset entities.
    level: &'a FtueLevel,
    /// The open world's gather nodes.
    nodes: &'a Nodes,
    /// The open world's encounter roots.
    encounter_roots: &'a encounter_roots::EncounterRoots,
    /// The open world encounters' start objects.
    encounter_objects: &'a encounter_roots::EncounterObjects,
    /// The level's crafting stations; none in the tutorial.
    stations: Option<&'a crafting::Stations>,
    /// The level's quest objects that the client knows by GDE id.
    quest_objects: &'a QuestObjects,
    /// The doors of the level's locked plots.
    locked_doors: &'a locked_doors::LockedDoors,
    /// How near a player a node, station or loot bag is shown: the interest radius.
    view_radius_m: f32,
    /// The loot bags.
    bags: &'a loot_bag::LootBags,
    /// The musical performances.
    performances: &'a music::Performances,
    /// The level table and the weapon masteries.
    progression: &'a Progression,
    /// The abilities of each key's whole cooldown map ([`PlayerContent::cooldown_abilities`]).
    cooldown_abilities: &'a [u32],
    /// The store table and the bit of each entitlement, for the entitlement state.
    store: &'a StoreTable,
    entitlement_indexes: &'a EntitlementIndexes,
    /// The server's resets ([`PlayerContent::loot_limits`]) and the shops' offers, for the next
    /// resets and the shop purchase cooldowns of the cooldowns state.
    reset_clock: Option<ResetClock>,
    shops: &'a ShopCatalog,
    /// The item weights, for the storages' weights of the global storage state.
    equip_loads: &'a EquipLoads,
    /// The week's mutated expeditions.
    mutations: &'a MutationCatalog,
    /// Unix seconds of this tick, for the mutation week.
    mutation_unix_s: u64,
    /// The territory claims and their owners.
    territories: &'a land_claims::Territories,
    /// The world map points ([`world_map`]).
    world_map: &'a world_map::WorldMap,
    /// The area map of the content, for the claim a player is in.
    charting: &'a crate::charting::ChartRules,
    /// The town projects of the content, for the planning boards.
    territory_projects: &'a nw_content::territory_projects::TerritoryProjects,
    /// The territory wars.
    wars: &'a wars::Wars,
    /// Unix ms of this tick, for the wars' phases.
    war_unix_ms: u64,
    /// Every player as the players who see it get it this tick.
    replicas: HashMap<u64, Replica>,
    /// The world this sim serves: every player's home world.
    world_id: Uuid,
    now_ms: u64,
    server_time: u64,
    /// The sim's input throttle window is open this tick ([`input_throttle::ThrottleWindow`]).
    input_throttled: bool,
}

impl Neighbourhood<'_> {
    /// The bundles and time messages of `players`, in their order.
    fn bundles_of(
        &self,
        players: &mut [(Mut<Player>, &Body, &Vitals)],
    ) -> Result<Bundled, MessageError> {
        let mut outgoing = Vec::new();
        let mut counted = 0_u64;
        for (player, body, vitals) in players.iter_mut() {
            if player.frozen {
                continue;
            }
            let mut parts = PartClock::new();
            let own = player.number;
            let own_position = body.motion.position();
            let viewer = self.replicas.get(&own);
            let others = self
                .grid
                .near(own_position)
                .filter(|(number, _)| *number != own)
                .map(|(number, position)| {
                    let pinned = viewer
                        .zip(self.replicas.get(&number))
                        .is_some_and(|(viewer, other)| other.fights(number, own, viewer));
                    (number, position, pinned)
                });
            let seen = player.interest.update(own_position, others);
            parts.bundle(BundlePart::Interest);
            // Until the client has spawned, other entities share the offline cache with the
            // own player (local-player-check note). After the time-sync they still wait
            // [`OTHER_ENTITY_SETTLE_MS`] so the first InGame bundle is only the own group
            // (live 2026-09-24: 20 beach first-cards 17 ms after InGame failed
            // StateReplication 4585).
            let just_in_game = player.others_due_ms == Some(OTHER_ENTITY_SETTLE_PENDING);
            if just_in_game {
                player.others_due_ms = Some(self.now_ms.saturating_add(OTHER_ENTITY_SETTLE_MS));
            }
            let hold_others = others_held(vitals.spawned, player.others_due_ms, self.now_ms);
            // The first InGame bundle stays own-only. Live 2026-09-24 dumped
            // statics and nodes 33 ms after InGame and failed StateReplication
            // 6077. Bags and nodes go on later ticks; mobs wait the settle.
            let hold_world = !vitals.spawned || just_in_game;
            let mut numbers: Vec<u64> = if positions_only() || hold_others {
                Vec::new()
            } else {
                seen.entered
                    .into_iter()
                    .chain(seen.stayed)
                    .filter(|number| self.cards.get(number).is_none_or(|card| card.seen_by(own)))
                    .collect()
            };
            if !positions_only() && vitals.spawned && !hold_world {
                numbers.extend(player.statics.numbers());
                numbers.extend(player.assets.numbers());
                numbers.extend(self.nodes.numbers_near(own_position, self.view_radius_m));
                numbers.extend(
                    self.encounter_roots
                        .numbers_near(own_position, self.view_radius_m),
                );
                numbers.extend(
                    self.encounter_objects
                        .numbers_near(own_position, self.view_radius_m),
                );
                if let Some(stations) = self.stations {
                    numbers.extend(stations.numbers_near(own_position, self.view_radius_m));
                }
                numbers.extend(quest_objects::numbers_near(
                    self.quest_objects,
                    own_position,
                    self.view_radius_m,
                ));
                numbers.extend(
                    self.locked_doors
                        .numbers_near(own_position, self.view_radius_m),
                );
                numbers.extend(player.social.entity_numbers());
                let desk_player = &mut **player;
                // A board view in a level entity's slot is in the list as that entity.
                numbers.extend(
                    desk_player
                        .desk
                        .number_in(governance::claim_of(
                            &desk_player.territories,
                            self.charting,
                        ))
                        .filter(|number| *number >= governance::DESK_ENTITY_BASE),
                );
                numbers.extend(
                    self.performances
                        .numbers_near(own_position, self.view_radius_m),
                );
            }
            // A bag is born at the kill. It must card on that tick (retail).
            if !positions_only() && vitals.spawned {
                numbers.extend(self.bags.numbers_near(own_position, self.view_radius_m));
            }
            numbers.sort_unstable();
            player.slots.keep_only(&numbers);
            // The other players this viewer gets this tick, by priority ([`replica`]).
            let remote: Vec<RemoteCandidate<'_>> = numbers
                .iter()
                .filter_map(|number| {
                    let replica = self.replicas.get(number)?;
                    let position = self.positions.get(number)?;
                    Some(RemoteCandidate {
                        number: *number,
                        distance_m: own_position.horizontal_distance(*position),
                        replica,
                        // A player without a slot yet gets one, and its card, below.
                        new: !player.slots.assigned().contains_key(number),
                    })
                })
                .collect();
            player.bundled_ticks = player.bundled_ticks.saturating_add(1);
            let step = player.bundled_ticks;
            let shown_players: HashSet<u64> =
                player.remote_plan.pick(step, &remote).into_iter().collect();
            parts.bundle(BundlePart::Numbers);
            // Until its client spawned the player, the client keeps the own states in its
            // offline portrayal cache and merges every later record of the slot into the cached
            // one; such a merge crashes it (player-component note, crashes 2 and 3). So until
            // then the own group goes out whole, with the card, and the same bundle goes
            // out again on the resend interval below (a fresh build each tick would merge
            // new records into the cached card); after the spawn only the position and the
            // changes go, every tick. Retail sent the own card again only until the client
            // spawned and on a level change, never after the spawn
            // (newchar-retail-2026-09-18: 27 cards in the 9 s before the spawn, 6 at the
            // tutorial exit, none in the 17.5 min after).
            let first_card = !player.own_card_sent && self.now_ms >= player.own_card_due_ms;
            // A player this sim took at a border has the own clock of the sim before: its client
            // is in the world already and gets the state of a sim change ([`OwnCard::Migrated`]).
            let own_card = match (first_card, player.own_spawned_ms) {
                (false, _) => OwnCard::Without,
                (true, None) => OwnCard::Spawn,
                (true, Some(_)) => OwnCard::Migrated(OwnMigration {
                    teleport_id: teleport_and_migration_id(player.teleports, player.migrations),
                    view: player.view,
                    posture: player.slayer.remote_posture(),
                    ground_distance: player.footing.ground_distance,
                    water_depth: player.footing.water.wire(),
                }),
            };
            if first_card {
                player.own_card_sent = true;
                player.life_ms = self.server_time;
                if let OwnCard::Migrated(migration) = own_card {
                    player.view_sent = migration.view;
                    player.footing_sent = player.footing;
                    player.slayer.migrated();
                } else {
                    player.own_spawned_ms = Some(self.server_time);
                    player.slayer.spawned();
                }
            }
            let own_sent = first_card || vitals.spawned;
            // A move by the server goes once the client has spawned, in three states, one per
            // bundle (retail; [`TeleportStep`]).
            let can_move = !own_card.carded() && vitals.spawned;
            let step = if can_move && std::mem::take(&mut player.moved) {
                player.teleports = player.teleports.wrapping_add(1);
                Some(TeleportStep::Place)
            } else if can_move {
                player.teleport_step.take()
            } else {
                None
            };
            let clock = SimWorld::alc_clock(player, self.server_time);
            let teleport = step.map(|step| {
                player.teleport_step = step.next();
                tracing::debug!(
                    player = own,
                    teleports = player.teleports,
                    since_spawn_ms = clock.since_spawn_ms,
                    ?step,
                    "own teleport"
                );
                OwnTeleport::of(
                    (player.teleports, player.migrations),
                    clock,
                    player.move_facing,
                    step,
                )
            });
            let mut groups: Vec<BundleGroup> = Vec::new();
            // The slot-2 entity's groups go last: the claims state is larger than a datagram
            // and takes a bundle of its own (retail sends it over several chunks).
            let mut slot_2_groups: Vec<BundleGroup> = Vec::new();
            if own_sent {
                // The whole gear and achievements go with the first card; later the
                // achievements send their changes, and the gear its whole states again after a
                // change.
                let first = own_card.carded();
                let achievements = if first {
                    Some(player.flow.first_achievements())
                } else {
                    player.flow.take_achievement_changes()
                };
                let gear = player.gear.as_mut().and_then(|gear| {
                    if first {
                        Some(gear.first_states())
                    } else {
                        gear.take_change()
                    }
                });
                // The weight and the stack count of each storage: whole with the first card,
                // then one changed entry per storage whose items changed, at the version of the
                // gear change that carries its container change (retail `Playthrough_Part_19`
                // 113.582 s).
                let storage_counts = match (&gear, player.gear.as_mut()) {
                    (Some(_), Some(held)) => {
                        let changed = held.take_storage_changes();
                        if first {
                            Some((held.storage_loads(self.equip_loads), held.version()))
                        } else {
                            let loads: Vec<_> = changed
                                .iter()
                                .filter_map(|storage| held.storage_load(storage, self.equip_loads))
                                .collect();
                            (!loads.is_empty()).then(|| (loads, held.version()))
                        }
                    }
                    _ => None,
                };
                let storage_counts = storage_counts.map(|(loads, version)| {
                    if first {
                        player.list_version += 1;
                        loot_bag::storage_card(&loads, player.list_version, version)
                    } else {
                        loot_bag::storage_counts_change(&loads, version)
                    }
                });
                // Retail sends one storage search items (7048) per changed item before the
                // bundle of the change, with the player's last search ([`storage_search`]).
                let item_changes = match (&gear, &player.gear) {
                    (Some(_), Some(held)) => {
                        let carried = held.carried();
                        let stored = held.stored_stacks();
                        let totals = held.stored_totals();
                        player
                            .item_changes
                            .messages(own, &carried, &stored, &totals)
                    }
                    _ => Vec::new(),
                };
                if !item_changes.is_empty() {
                    outgoing.push(Outgoing {
                        connection: player.connection.clone(),
                        channel: MESSAGE_CHANNEL,
                        reliable: true,
                        envelopes: item_changes
                            .iter()
                            .map(ServerMessage::envelope)
                            .collect::<Result<_, _>>()?,
                    });
                }
                // The quest tracker: the whole quest with the first card, then its changes.
                let objectives = player.quest.as_mut().and_then(|quest| {
                    if first {
                        Some(quest.take_first_state())
                    } else {
                        quest.take_change()
                    }
                });
                // The experience and the level: whole with the first card, then after each
                // change; a change of level sends the new level with the experience (retail
                // 899 at each level up, progression-and-gm-mode note section 3), and the camp
                // tiers of the level go in the same bundle's 911 list. The rested pool goes
                // with the first card and with each change of it.
                let rested_changed = player.rested.take_change();
                let progression = if first {
                    let level = self.progression.level_of(player.experience);
                    player.level_sent = Some(level);
                    player.masteries.reach_camp_tiers(self.progression, level);
                    Some(
                        ProgressionState::login_at_level(level, player.experience)
                            .with_rested(player.rested.experience()),
                    )
                } else if std::mem::take(&mut player.experience_changed) {
                    let level = self.progression.level_of(player.experience);
                    let leveled = player.level_sent != Some(level);
                    player.level_sent = Some(level);
                    let state = if leveled {
                        player.masteries.reach_camp_tiers(self.progression, level);
                        ProgressionState::level_up(level, player.experience)
                    } else {
                        ProgressionState::experience(player.experience)
                    };
                    Some(if rested_changed {
                        state.with_rested(player.rested.experience())
                    } else {
                        state
                    })
                } else {
                    None
                };
                // The weapon masteries and their point pools: whole with the first card, then
                // after each change.
                let (categorical_progression, progression_points) = if first {
                    let (masteries, pools) = player.masteries.first_states(self.progression);
                    (Some(masteries), Some(pools))
                } else {
                    player.masteries.take_change(self.progression)
                };
                // The attribute points and the mapped abilities (progression note, section 6):
                // whole with the first card, then after a change.
                let player_level = self.progression.level_of(player.experience);
                let point_members = [
                    player
                        .attributes
                        .take_state(&self.progression.points, player_level, first)
                        .map(|state| BundleMember {
                            component: ATTRIBUTE_COMPONENT,
                            state: MemberState::Attributes(state),
                        }),
                    player
                        .masteries
                        .take_abilities(self.progression, first)
                        .map(|state| BundleMember {
                            component: ABILITY_COMPONENT,
                            state: MemberState::Abilities(state),
                        }),
                    // The shown title (2474; title choice module).
                    std::mem::take(&mut player.title_changed).then(|| BundleMember {
                        component: nw_messages::SOCIAL_COMPONENT,
                        state: nw_messages::title_state(player.title.unwrap_or_default()),
                    }),
                    // The chosen pronoun type (4751; title choice module).
                    std::mem::take(&mut player.pronoun_changed).then(|| BundleMember {
                        component: nw_messages::SOCIAL_COMPONENT,
                        state: nw_messages::pronoun_state(player.pronoun),
                    }),
                    // The chatting state (2507; title choice module).
                    std::mem::take(&mut player.chatting_changed).then(|| BundleMember {
                        component: nw_messages::SOCIAL_COMPONENT,
                        state: nw_messages::chatting_state(player.chatting),
                    }),
                    // A barber change of the look (6420; barber module).
                    player.look_change.take().map(|change| BundleMember {
                        component: nw_messages::appearance::PLAYER_APPEARANCE_COMPONENT,
                        state: MemberState::Appearance(change),
                    }),
                ];
                // The coins: whole with the first card, then after each change (retail own c60
                // with each quest reward, beach-quests note).
                let currency = (first || std::mem::take(&mut player.coins_changed))
                    .then(|| CurrencyState::of(player.coins));
                // The cooldowns and a heal after a potion; an ability's cooldown goes in the map of
                // the key that started it, as one changed entry (ability-use-wire note).
                let consumables = std::mem::take(&mut player.cooldowns_changed).then(|| {
                    player.list_version += 1;
                    FullList {
                        version: Some(player.list_version),
                        elements: player.cooldowns.clone(),
                    }
                });
                // A first own state carries each key's whole map, as retail's login and level
                // cards do ([`super::abilities::AbilityRun::whole_cooldown_maps`]).
                let mut keys: [Option<CooldownMap>; nw_messages::MAX_MAPPED_SLOTS] = if first {
                    player
                        .abilities
                        .whole_cooldown_maps(self.cooldown_abilities, self.server_time)
                        .map(|elements| {
                            player.list_version += 1;
                            Some(CooldownMap::Full(FullList {
                                version: Some(player.list_version),
                                elements,
                            }))
                        })
                } else {
                    Default::default()
                };
                for (key, cooldown) in player.abilities.take_cooldown_changes() {
                    player.list_version += 1;
                    let change = CooldownChange {
                        cooldown,
                        version: player.list_version,
                    };
                    match keys.get_mut(key) {
                        Some(Some(CooldownMap::Changes(changes))) => changes.push(change),
                        Some(slot) => *slot = Some(CooldownMap::Changes(vec![change])),
                        None => {}
                    }
                }
                // The shop purchase cooldowns and the next resets (proof
                // `quest-recheck/wire-2932-2938.md`, section 1): with the first card, `gencds` only
                // when it has an entry; the next resets again alone once the daily reset passed;
                // `gencds` whole again after a purchase with a cooldown
                // ([`economy::general_cooldowns`]).
                let now_ns = gear::unix_ns(self.server_time);
                let purchased = std::mem::take(&mut player.shop_purchases_changed);
                let general = self
                    .reset_clock
                    .filter(|_| first || purchased)
                    .map(|clock| {
                        economy::general_cooldowns(self.shops, clock, &player.shop_purchases)
                    })
                    .filter(|elements| !elements.is_empty())
                    .map(|elements| {
                        player.list_version += 1;
                        FullList {
                            version: Some(player.list_version),
                            elements,
                        }
                    });
                let reset_passed = player
                    .next_daily_sent_ns
                    .is_some_and(|sent_ns| now_ns >= sent_ns);
                let (next_daily_ns, next_weekly_ns) = self
                    .reset_clock
                    .filter(|_| first || reset_passed)
                    .map(|clock| {
                        (
                            clock.end_ns(ResetCycle::Daily, now_ns),
                            clock.end_ns(ResetCycle::Weekly, now_ns),
                        )
                    })
                    .unzip();
                if next_daily_ns.is_some() {
                    player.next_daily_sent_ns = next_daily_ns;
                }
                let cooldowns = (consumables.is_some()
                    || keys.iter().any(Option::is_some)
                    || general.is_some()
                    || next_daily_ns.is_some())
                .then_some(CooldownsState {
                    keys,
                    consumables,
                    general,
                    next_daily_ns,
                    next_weekly_ns,
                });
                // What the account holds: whole with the first card, then whole again after each
                // change (retail sent the whole lists 0.3 s after each store purchase).
                let entitlements = (first || std::mem::take(&mut player.entitlements_changed))
                    .then(|| {
                        player.list_version += 1;
                        store_purchase::entitlement_state(
                            player.list_version,
                            self.store,
                            self.entitlement_indexes,
                            &player.entitlements,
                            &player.balances,
                        )
                    });
                // The health goes with each card; between cards, a change of it goes as its own
                // vitals change (retail: 40 to 110 ms after each damaging 3601, flags 3 on the
                // first damage from full health).
                let health = vitals.health.current();
                // A death and a new life go even with a card: the client shows its death screen
                // and takes its moves again only on them (open-world note).
                // Death's door goes first with its own block, then its end with the dead block
                // and the time spent in it (status effects note 2026-10-31).
                // The incapacitated state is on at death's door and off when it ends, by death or
                // by a revive ([`HealthChange::incapacitated`]).
                let was_at_door = player.deaths_door_sent;
                let life = match player.health_sent {
                    // A player that comes in dead (a saved death, or a dead one handed over):
                    // its client shows the death screen and asks for a respawn.
                    None if health == 0 => Some(VitalsData::player_dead(player.life_ms)),
                    Some(sent) if sent > 0 && health == 0 => {
                        player.deaths_door_sent = vitals.downed();
                        Some(if vitals.downed() {
                            VitalsData::player_at_deaths_door(player.life_ms)
                        } else {
                            VitalsData::player_dead(player.life_ms)
                        })
                    }
                    Some(0) if health == 0 && player.deaths_door_sent && !vitals.downed() => {
                        player.deaths_door_sent = false;
                        Some(VitalsData::player_dead_after_door(
                            player.life_ms,
                            vitals.deaths_door_ms.unwrap_or_default(),
                        ))
                    }
                    Some(0) if health > 0 => {
                        player.deaths_door_sent = false;
                        player.life_ms = self.server_time;
                        Some(VitalsData::player_alive(self.server_time))
                    }
                    _ => None,
                };
                // A new max goes as its own vitals change too (retail: `healthMax` alone after a
                // level up or a Constitution spend).
                let health_max = vitals.health.max();
                let max = (own_card == OwnCard::Without
                    && player
                        .health_max_sent
                        .is_some_and(|sent| sent != health_max))
                .then_some(health_max);
                let health_change = ((own_card == OwnCard::Without
                    && player.health_sent != Some(health))
                    || life.is_some()
                    || max.is_some())
                .then(|| HealthChange {
                    health,
                    first_damage: player.health_sent.is_some()
                        && player.health_sent == player.health_max_sent,
                    life,
                    max,
                    incapacitated: (was_at_door != player.deaths_door_sent)
                        .then_some(player.deaths_door_sent),
                });
                player.health_sent = Some(health);
                player.health_max_sent = Some(health_max);
                let stamina = player.stamina.take_change();
                if let Some(percent) = player.abilities.charge.take_change() {
                    player.extra_members.push(abilities::charge_member(percent));
                }
                player.combat.tick(self.now_ms);
                let combat_status = player.combat.take_change(self.now_ms, self.server_time);
                if let Some(state) = objectives.as_ref() {
                    tracing::debug!(
                        player = player.number,
                        first,
                        tracked = ?state.tracked.as_ref().map(|list| (list.version, list.elements.len())),
                        active = ?state.active.as_ref().map(|list| (list.version, list.elements.len())),
                        tasks = ?state.tasks.as_ref().map(|list| (list.version, list.elements.len())),
                        "objectives sent"
                    );
                }
                if let Some(state) = progression.as_ref() {
                    tracing::debug!(player = player.number, first, ?state, "progression sent");
                }
                let card_name = first.then(|| player.name.clone());
                let social = player.shown_social();
                let life = SimWorld::own_life(vitals, player.own_spawned_ms, self.server_time);
                let states = PlayerStates {
                    character_id: *player.character.as_bytes(),
                    identity: card_name.as_deref().map(|name| PlayerIdentity {
                        name,
                        home_world: *self.world_id.as_bytes(),
                        life,
                        social,
                    }),
                    look: player.look,
                    health: Some((vitals.health.current(), vitals.health.max())),
                    gear: gear.as_ref(),
                    achievements: achievements.as_ref(),
                    objectives: objectives.as_ref(),
                    progression,
                    categorical_progression: categorical_progression.as_ref(),
                    progression_points: progression_points.as_ref(),
                    currency,
                    health_change,
                    cooldowns: cooldowns.as_ref(),
                    entitlements: entitlements.as_ref(),
                    stamina,
                    combat_status,
                    mana: player.abilities.mana.take_change(),
                };
                // Every own state carries the own clock, and the place whenever it changed, moving
                // or not, as retail's ([`OwnPlaces`]); not
                // while its moves are refused: that body is the last good one, behind the client
                // (live 2026-09-18: 529 refused moves while running and dodging). The client
                // needs the place: without it (run 22, 2026-09-26) it could not move on the ship and
                // hung in the air after the drop into the sea. The place is only this server's
                // estimate of the body, so the patched client does not correct itself toward it
                // (`scripts/patch-client.py`, own-movement correction): every correction pulled the
                // client and moved the camera the estimate follows (run 21).
                let plain_tick = !own_card.carded() && teleport.is_none();
                let slayer = player.slayer.take_due();
                if slayer.state.is_some() || slayer.slots.is_some() {
                    tracing::debug!(
                        player = player.number,
                        state = ?slayer.state,
                        time = ?slayer.time,
                        slots = ?slayer.slots,
                        "own slayer state"
                    );
                }
                let throttle_bits =
                    player
                        .throttle
                        .data_bits(plain_tick, self.input_throttled, self.now_ms);
                let on_floor = player.stands_on_floor();
                let tick = OwnTick {
                    clock,
                    with_position: player.refused_since_ms.is_none() || player.push.is_some(),
                    data_bits: player
                        .own_floor
                        .data_bits(plain_tick, throttle_bits, on_floor),
                    slayer,
                    // Retail sent `rotation` and `lookDir` in most own states; the lock holds
                    // only while the client has a current look (lock-on note, section 15.2).
                    view: player.view.filter(|view| Some(*view) != player.view_sent),
                    // Retail's server moves carry no slot 1: a change waits for a plain state.
                    footing: if plain_tick {
                        player.footing.change_since(player.footing_sent)
                    } else {
                        (None, None)
                    },
                };
                if tick.view.is_some() {
                    player.view_sent = tick.view;
                }
                let plain_step = own_card == OwnCard::Without && teleport.is_none();
                if let Some(mut group) = own_group(
                    own,
                    states,
                    own_position,
                    own_card,
                    teleport,
                    tick,
                    &mut player.own_places,
                )? {
                    if plain_tick {
                        player.footing_sent = player.footing;
                    }
                    player.own_copy = group.members.last().filter(|_| plain_step).map(|alc| {
                        let copy = BundleGroup {
                            interest: group.interest,
                            members: vec![alc.clone()],
                        };
                        (self.now_ms, copy)
                    });
                    for member in point_members.into_iter().flatten() {
                        put_member(&mut group.members, member);
                    }
                    if let Some(member) = storage_counts {
                        put_member(&mut group.members, member);
                    }
                    if let Some(member) = player.status_effects.take_member(first) {
                        put_member(&mut group.members, member);
                    }
                    if let Some(lists) = player.afflictions.take_lists() {
                        afflictions::put_afflictions(&mut group.members, lists);
                    }
                    if let Some(member) = player.mount.take_own_member(first) {
                        put_member(&mut group.members, member);
                    }
                    if let Some(member) = player.abilities.instances.take_member(first) {
                        put_member(&mut group.members, member);
                    }
                    if let Some(member) = player.fishing.take_own_member(first) {
                        put_member(&mut group.members, member);
                    }
                    if let Some(member) = player.music.take_own_member(first, self.server_time) {
                        put_member(&mut group.members, member);
                    }
                    // The card carries the faction, as retail's (a change sent before the
                    // client took the player as its own was lost: live 2026-11-15), and the
                    // name tag once it was set ([`Player::name_tag`]).
                    if first {
                        put_member(
                            &mut group.members,
                            player
                                .own_faction_card(self.now_ms, self.server_time)
                                .member()?,
                        );
                        if let Some(hide_level) = player.name_tag() {
                            put_member(
                                &mut group.members,
                                nw_messages::player_components::name_tag_member(hide_level),
                            );
                        }
                        if let Some(goals) = player.community_goals_card() {
                            put_member(&mut group.members, goals);
                        }
                    }
                    if achievements.is_some() {
                        player.mount.achievements_changed();
                    }
                    if std::mem::take(&mut player.loadout_change_due) {
                        put_looking_through_loadout(
                            &mut group.members,
                            player.looking_through_loadout,
                        );
                    }
                    // Before the position, one member per component: appended after it, a
                    // second arena state (2406) followed the own ALC of the open-world arrival
                    // and the client failed to read the bundle (run 17, beach: stateSequence 9).
                    for member in player.extra_members.drain(..) {
                        put_member(&mut group.members, member);
                    }
                    if player.game_events.has_change() {
                        player.list_version += 1;
                        let version = player.list_version;
                        if let Some(member) = player.game_events.take_member(version) {
                            put_member(&mut group.members, member);
                        }
                    }
                    groups.push(group);
                }
                // The slot-2 world entity, once the client spawned and the other entities may
                // go out (its card is another entity's card; retail sends it 9 s after the first
                // bundle): the weekly mutations (again at each new week), and once its card,
                // position and territory claims.
                if vitals.spawned && !hold_others {
                    let mut slot_2 = mutations::schedule_group(
                        self.mutations,
                        self.mutation_unix_s,
                        &mut player.mutation_view,
                    )?;
                    if let Some(spawn) = self.territories.members_due(&mut player.claims_sent)? {
                        slot_2 = Some(land_claims::with_slot_2_members(slot_2, spawn));
                    }
                    if player.claims_sent.is_some()
                        && let Some(map) = self.world_map.member_due(&mut player.map_sent)?
                    {
                        slot_2 = Some(land_claims::with_slot_2_members(slot_2, vec![map]));
                    }
                    if let Some(wars) = self.wars.member_due(&mut player.war, self.war_unix_ms) {
                        slot_2 = Some(land_claims::with_slot_2_members(slot_2, vec![wars]));
                    }
                    slot_2_groups.extend(slot_2);
                }
            }
            if let Some(level_info) = player.flow.level_info_due(self.now_ms) {
                outgoing.push(Outgoing {
                    connection: player.connection.clone(),
                    channel: MESSAGE_CHANNEL,
                    reliable: true,
                    envelopes: vec![level_info.envelope()?],
                });
            }
            parts.bundle(BundlePart::Own);
            let statics_ids = player.flow.phase_id().map(|phase_id| {
                let player_gde_ref = raw_id_of_entity(own);
                let mut player_facet = [0; FACET_LEN];
                player_facet.copy_from_slice(&player_gde_ref[..FACET_LEN]);
                player_facet.reverse();
                ftue_entities::SessionIds {
                    player_gde_ref,
                    player_facet,
                    phase_id,
                }
            });
            let mut kinds = EntityClock::new();
            for number in numbers {
                if (music::PERFORMANCE_ENTITY_BASE..crafting::STATION_ENTITY_BASE).contains(&number)
                {
                    kinds.at(BundleEntity::Performances);
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.performances.group(
                            number,
                            slot,
                            own,
                            own_position,
                            &mut player.music.seen,
                        ));
                    }
                    continue;
                }
                if (social_states::GROUP_ENTITY_BASE..music::PERFORMANCE_ENTITY_BASE)
                    .contains(&number)
                {
                    kinds.at(BundleEntity::Social);
                    let player = &mut **player;
                    if let Some(slot) = player.slots.slot(number) {
                        groups.extend(player.social.entity_group(number, slot));
                    }
                    continue;
                }
                if (crafting::STATION_ENTITY_BASE..loot_bag::BAG_ENTITY_BASE).contains(&number) {
                    kinds.at(BundleEntity::Stations);
                    let Some(slot) = player.slots.slot(number) else {
                        continue;
                    };
                    let station = self
                        .stations
                        .and_then(|stations| stations.group(number, slot));
                    // A board the player uses shows its data in the board's own slot
                    // ([`governance::BoardKind::TownBoard`]).
                    let board = player.desk.group(
                        number,
                        slot,
                        self.territories,
                        self.territory_projects,
                        nw_common::time::unix_ms(),
                    );
                    let group = match (station, board) {
                        (Some(mut station), Some(board)) => {
                            station.members.extend(board.members);
                            Some(station)
                        }
                        (station, board) => station.or(board),
                    };
                    if group.is_some() {
                        tracing::debug!(player = player.number, station = number, "station shown");
                    }
                    groups.extend(group);
                    continue;
                }
                if (loot_bag::BAG_ENTITY_BASE..GATHERABLE_ENTITY_BASE).contains(&number) {
                    kinds.at(BundleEntity::Bags);
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.bags.group(number, slot, &mut player.bag_versions));
                    }
                    continue;
                }
                if (GATHERABLE_ENTITY_BASE..STATIC_ENTITY_BASE).contains(&number) {
                    kinds.at(BundleEntity::Nodes);
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.nodes.group(number, slot, &mut player.node_versions));
                    }
                    continue;
                }
                if number >= locked_doors::LOCKED_DOOR_ENTITY_BASE {
                    kinds.at(BundleEntity::Doors);
                    groups.extend(
                        player
                            .slots
                            .slot(number)
                            .and_then(|slot| self.locked_doors.group(number, slot)),
                    );
                    continue;
                }
                if number >= governance::DESK_ENTITY_BASE {
                    kinds.at(BundleEntity::Desks);
                    if let Some(slot) = player.slots.slot(number) {
                        groups.extend(player.desk.group(
                            number,
                            slot,
                            self.territories,
                            self.territory_projects,
                            nw_common::time::unix_ms(),
                        ));
                    }
                    continue;
                }
                if number >= encounter_roots::ENCOUNTER_OBJECT_ENTITY_BASE {
                    kinds.at(BundleEntity::EncounterObjects);
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.encounter_objects.group(
                            number,
                            slot,
                            &mut player.encounter_object_versions,
                        ));
                    }
                    continue;
                }
                if number >= encounter_roots::ENCOUNTER_ROOT_ENTITY_BASE {
                    kinds.at(BundleEntity::EncounterRoots);
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.encounter_roots.group(
                            number,
                            slot,
                            &mut player.encounter_root_versions,
                        ));
                    }
                    continue;
                }
                if number >= quest_objects::QUEST_OBJECT_ENTITY_BASE {
                    kinds.at(BundleEntity::QuestObjects);
                    groups.extend(
                        player.slots.slot(number).and_then(|slot| {
                            quest_objects::group(self.quest_objects, number, slot)
                        }),
                    );
                    continue;
                }
                if number >= STATIC_ENTITY_BASE {
                    kinds.at(BundleEntity::Statics);
                    let (Some(ids), Some(slot)) = (statics_ids, player.slots.slot(number)) else {
                        continue;
                    };
                    groups.extend(if number >= ASSET_ENTITY_BASE {
                        player.assets.group(number, slot, self.level, &ids)
                    } else {
                        player
                            .statics
                            .group(number, slot, &self.level.statics, &ids)
                    });
                    continue;
                }
                let seen = match (self.cards.get(&number), self.positions.get(&number)) {
                    (Some(card), _) => Ok(card),
                    (None, Some(position)) => Err(*position),
                    (None, None) => continue,
                };
                kinds.at(if seen.is_ok() {
                    BundleEntity::Mobs
                } else {
                    BundleEntity::Players
                });
                // Every slot in use: the entity is not sent until one is free.
                let Some(slot) = player.slots.slot(number) else {
                    continue;
                };
                // A mob card, else a player's position.
                groups.extend(match seen {
                    Ok(card) => {
                        let look = self.mob_looks.look(card.state.vitals_id, card.asset);
                        // A mob with a prefab gets its card once, as on retail: the card makes
                        // the client load the creature slice, and a card again starts that
                        // load over, so the mob never shows (live 2026-09-12). A mob without
                        // one sends its card again, staggered by the entity number, so the
                        // cards of a crowd do not all come in one bundle.
                        let carded = slot.new
                            || (look.is_none()
                                && player.bundled_ticks.wrapping_add(number)
                                    % CARD_REFRESH_BUNDLES
                                    == 0);
                        let group = mob_group(slot.interest, card, look, carded)?;
                        if let Some(group) = &group {
                            log_mob_group(number, carded, group);
                            log_mob_health(player.number, card, carded, group);
                        }
                        group
                    }
                    // Another player gets its card once too. Retail sends it when the player
                    // comes into view and then only its states (general-other-01: one card in a
                    // slot, then up to 7,368 groups without one); a card again starts the load
                    // of the player slice over, as it does a mob's (live 2026-11-09: while the
                    // card went every second, two players 2 m apart did not see each other).
                    Err(position) => match self.replicas.get(&number) {
                        Some(replica) if shown_players.contains(&number) => {
                            let group = replica.group(
                                slot.interest,
                                number,
                                position,
                                slot.new,
                                *self.world_id.as_bytes(),
                                player.remote_plan.sight(number),
                            )?;
                            if let Some(group) = &group {
                                if slot.new {
                                    log_player_card(own, number, group);
                                } else {
                                    log_player_state(own, number, group);
                                    player.remote_plan.copy_at_half_tick(number);
                                }
                            }
                            group
                        }
                        Some(_) => None,
                        None => remote_group(
                            slot.interest,
                            number,
                            EntityKind::REMOTE_PLAYER,
                            position,
                            slot.new,
                        )?,
                    },
                });
            }
            kinds.finish();
            parts.bundle(BundlePart::Entities);
            groups.append(&mut slot_2_groups);
            counted += groups
                .iter()
                .map(|group| group.members.len() as u64)
                .sum::<u64>();
            let envelopes = sequenced_bundles(player, groups)?;
            // The own spawn card goes reliably, as retail's first bundle does, and is
            // kept: until the client spawns, the same bundle goes out again every
            // [`OWN_CARD_RESEND_MS`], because the client drops the bundles that reach
            // it while its level context is down (live 2026-09-22, the beach switch).
            if first_card {
                player.own_card_bundle = Some(envelopes.clone());
                player.own_card_sent_ms = self.now_ms;
            }
            let reliable = reliable_bundles() || first_card;
            outgoing.extend(replication_outgoing(
                &player.connection,
                reliable,
                envelopes,
            ));
            let resend_due = player.login
                && !vitals.spawned
                && player.own_card_bundle.is_some()
                && self.now_ms.saturating_sub(player.own_card_sent_ms) >= OWN_CARD_RESEND_MS;
            if resend_due {
                player.own_card_sent_ms = self.now_ms;
                let card = player.own_card_bundle.clone().unwrap_or_default();
                outgoing.extend(replication_outgoing(&player.connection, true, card));
            }
            if self.now_ms.saturating_sub(player.last_time_synch_ms) >= TIME_SYNCH_INTERVAL_MS {
                player.last_time_synch_ms = self.now_ms;
                outgoing.push(Outgoing {
                    connection: player.connection.clone(),
                    channel: MESSAGE_CHANNEL,
                    reliable: true,
                    envelopes: vec![
                        ServerMessage::TimeSynch(TimeSynchMsg::at_server_ms(self.server_time))
                            .envelope()?,
                    ],
                });
            }
            parts.bundle(BundlePart::Encode);
        }
        Ok(Bundled {
            outgoing,
            members: counted,
            ..Bundled::default()
        })
    }
}

/// Whether a player's client gets no other entities yet: until its client spawned (`spawned`)
/// from its own spawn card, and for the settle after ([`Player::others_due_ms`]) at `now_ms`.
fn others_held(spawned: bool, others_due_ms: Option<u64>, now_ms: u64) -> bool {
    let settling = others_due_ms.is_some_and(|due| due > 0 && now_ms < due);
    !spawned || settling
}

/// The bundle envelopes of `groups` for `player`, numbered on from its last bundle
/// ([`members::bundles`]).
fn sequenced_bundles(
    player: &mut Player,
    groups: Vec<BundleGroup>,
) -> Result<Vec<Vec<u8>>, MessageError> {
    let envelopes = bundles(
        player.bundles_sent,
        player.client_context,
        &mut player.slots,
        groups,
    )?;
    player.bundles_sent = player.bundles_sent.saturating_add(envelopes.len() as u64);
    Ok(envelopes)
}

/// One replication message to `connection` for each bundle of `envelopes`.
fn replication_outgoing(
    connection: &ConnectionRef,
    reliable: bool,
    envelopes: Vec<Vec<u8>>,
) -> impl Iterator<Item = Outgoing> + '_ {
    envelopes.into_iter().map(move |bundle| Outgoing {
        connection: connection.clone(),
        channel: REPLICATION_CHANNEL,
        reliable,
        envelopes: vec![bundle],
    })
}

/// The offer that hands `player` to another sim, with its run of its open-world `quest`.
/// `enter_at` is `Some` for a player that leaves this level for another one (the end of the
/// tutorial): it appears there at that position, the taker sends the level change, and the
/// client's entity slots start empty.
fn handoff_offer(
    player: &Player,
    body: &Body,
    vitals: &Vitals,
    now_ms: u64,
    enter_at: Option<Position>,
    quests: PlayerQuests,
    god_mode: bool,
) -> HandoffOffer {
    let state = body.motion.export(now_ms);
    let enters = enter_at.is_some();
    HandoffOffer {
        connection: player.connection.clone(),
        character: player.character,
        name: player.name.clone(),
        entity: player.number,
        gde_ref: raw_id_of_entity(player.number),
        position: Point::from(enter_at.unwrap_or(state.position)),
        move_age_ms: state.move_age_ms,
        budget_m: state.budget_m,
        bundles_sent: player.bundles_sent,
        slots: if enters {
            Vec::new()
        } else {
            player
                .slots
                .assigned()
                .iter()
                .map(|(entity, interest)| (*entity, *interest))
                .collect()
        },
        pending_stops: if enters {
            Vec::new()
        } else {
            player.slots.pending_stops().to_vec()
        },
        time_synch_age_ms: now_ms.saturating_sub(player.last_time_synch_ms),
        handoffs: player.handoffs.saturating_add(1),
        health: vitals.health.current(),
        look: player.look.map(|look| look.choices()),
        backstory: player.backstory.clone(),
        phasing_sequence: player.flow.phasing_sequence(),
        client_context: player.client_context,
        enter_level: enters,
        items: player.gear.as_ref().map(Gear::carried),
        inventory: player
            .gear
            .as_ref()
            .map(Gear::inventory)
            .unwrap_or_default(),
        drawn_weapon: player.gear.as_ref().and_then(Gear::drawn),
        active_weapon: player.gear.as_ref().map(Gear::active),
        mastery_versions: player.masteries.versions(),
        attribute_version: player.attributes.version(),
        list_versions: player.list_versions(),
        fishing_sequence: player.fishing.next_sequence(),
        game_master: player.game_master,
        god_mode,
        account_in_probation: player.account_in_probation,
        account: player.account,
        entitlements: player.entitlements.iter().cloned().collect(),
        balances: player.balances.clone(),
        quests,
        progression: player.progression(),
        achievement_version: player.flow.achievement_version(),
        pvp_flagged: player.pvp_flagged,
        pvp_flag_left_ms: player.pvp_wait.left_ms(now_ms),
        auto_pin: player.auto_pin,
        holds: player.holds,
        // A player that enters another level spawns there standing, as at a login.
        motion: (!enters).then(|| HandoffMotion {
            counter: player.input_counter,
            body: player.tracked.carried(),
            runner: player.slayer.carried(),
            mount: player.mount.carried_motion(),
            own: player.own_spawned_ms.map(|spawn_ms| OwnStream {
                spawn_ms,
                number: player
                    .state_number
                    .map(|state| (state.number, state.since_ms)),
                teleports: player.teleports,
                migrations: player.migrations,
                view: player.view.map(|view| [view.yaw, view.pitch]),
            }),
        }),
    }
}

/// The items of `carried` as item tasks read them: item id, quantity and whether it is worn.
/// The territories (zones) of each area or point of interest the client named (`areas`).
fn player_territories(content: &PlayerContent, areas: &[u16]) -> Vec<u32> {
    let mut territories: Vec<u32> = areas
        .iter()
        .filter_map(|id| content.charting.territory_of(u32::from(*id)))
        .collect();
    territories.sort_unstable();
    territories.dedup();
    territories
}

/// The families of item `item_id`: its `ItemClass` tags and its weapon mastery
/// (`SwordAbilityTable`), for the family tasks of quests.
fn item_families(content: &PlayerContent, item_id: &str) -> Vec<String> {
    content
        .item_rolls
        .item(item_id)
        .map(|row| row.classes.clone())
        .unwrap_or_default()
        .into_iter()
        .chain(
            content
                .kill_rewards
                .weapon_mastery(item_id)
                .map(str::to_owned),
        )
        .collect()
}

/// Whether item `item_id` is of family `family` ([`item_families`]).
fn item_of_family(content: &PlayerContent, item_id: &str, family: &str) -> bool {
    item_families(content, item_id)
        .iter()
        .any(|seen| seen.eq_ignore_ascii_case(family))
}

fn held_items(carried: &[CarriedItem]) -> Vec<(&str, u32, bool)> {
    carried
        .iter()
        .map(|item| {
            (
                item.item_id.as_str(),
                item.quantity,
                matches!(item.place, ItemPlace::Worn(_)),
            )
        })
        .collect()
}

/// Takes `count` of `item_id` (any case) from `gear` at time `time_ns` for a quest's
/// `TaskRemoveItem` (its `TargetQty`). When the player holds no more than that, every stack goes
/// ([`Gear::remove`]: a worn weapon is put away as retail's tutorial sword). Else the bag gives
/// first and worn stacks give the rest one at a time (Inferred: retail's only capture of the task,
/// the tutorial sword, held one worn item and none in the bag).
fn remove_quest_item(gear: &mut Gear, item_id: &str, count: u32, time_ns: u64) {
    let carried: Vec<CarriedItem> = gear
        .carried()
        .into_iter()
        .filter(|item| item.item_id.eq_ignore_ascii_case(item_id))
        .collect();
    let held: u32 = carried.iter().map(|item| item.quantity).sum();
    if held <= count {
        let mut ids: Vec<&str> = carried.iter().map(|item| item.item_id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            gear.remove(id, time_ns, ItemReason::Quest);
        }
        return;
    }
    let from_bag = gear.bag_count(item_id).min(count);
    gear.take(item_id, from_bag, ItemReason::Quest);
    let mut left = count - from_bag;
    for item in &carried {
        let ItemPlace::Worn(slot_id) = item.place else {
            continue;
        };
        let from_slot = left.min(item.quantity);
        for _ in 0..from_slot {
            gear.use_one(slot_id, ItemReason::Quest);
        }
        left -= from_slot;
    }
}

/// The sim of `table` that owns the cell at `position`; `None` when the table does not fit its
/// own size or no live sim owns that cell.
fn owner_in(table: &CellTable, position: Position) -> Option<SimSlot> {
    let cell = table.cell_size_m;
    let grid = CellGrid::new(table.columns as f32 * cell, table.rows as f32 * cell, cell).ok()?;
    let owners = CellOwners::from_cells(grid, table.owners.clone())?;
    let index = owners.owner_at(position)?;
    table.sims.get(usize::from(index)).cloned()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nw_bus::CellTable;
    use nw_carrier::sender::MAX_CHUNK_PAYLOAD;
    use nw_content::gathering::{Gatherable, Gatherables};
    use nw_content::loot::{LootContext, LootRow, LootSource, LootTables, MobLoot, MobLootRow};
    use nw_messages::{
        ALC_TYPE_INDEX, ClientControls, ClientKey, GDE_METADATA_TYPE_INDEX, InputDevice,
        InputPosition, LOCAL_PLAYER_INTEREST, LOGIN_MESSAGE_TYPES, LOOK_CHOICES, MemberState,
        OPEN_WORLD_LEVEL, PAPERDOLL_TYPE_INDEX, PLAYER_APPEARANCE_TYPE_INDEX,
        PLAYER_COMPONENT_TYPE_INDEX, PLAYER_EMPTY_COMPONENTS, POS_REL_CHILD, PlayerAppearanceState,
        REMOTE_PLAYER_CARD_CLASSES, ReplicatedStateBundle, SlotRead, SlotUpdate, VITALS_TYPE_INDEX,
        VitalsState,
    };
    use nw_reflect::{Envelope, encode_server_messages};
    use nw_sim_core::test_support::{FlatGround, NoGround};
    use nw_sim_core::{
        CellGrid, CellOwners, GroundCheck, MoveLimits, MoveRefusal, TUTORIAL_EXIT, TUTORIAL_START,
    };

    use super::*;

    /// The cost of the players' input records on the real open world: `PLAYERS` players in the
    /// town of Monarch's Bluffs walk by records (each message holds the new record and the last,
    /// as the client sends), and the measure prints the time of one record and the records a
    /// second one core takes. Run with `NW_CONTENT_DIR=local-data/content cargo test -p sim
    /// --release --features local-data input_records_cost -- --ignored --nocapture`.
    #[cfg(feature = "local-data")]
    #[test]
    #[ignore = "a measure on the real level: it prints, it checks nothing"]
    #[allow(clippy::print_stdout, reason = "a measure")]
    fn input_records_cost_on_the_real_open_world() {
        use nw_messages::{InputPosition, InputRecord};
        const PLAYERS: u64 = 100;
        const FRAMES: u16 = 225;
        const FRAME_S: f32 = 1.0 / 22.5;
        const TOWN: [f32; 2] = [7380.0, 3700.0];
        const SPACING_M: f32 = 3.0;
        const BOOM_M: f32 = 4.0;
        const CAMERA_UP_M: f32 = 1.8;
        let (ground, _) = nw_sim_core::test_support::installed_player_ground(
            nw_world::dungeon_scripts::OPEN_WORLD_LEVEL,
        );
        let ground: Arc<dyn Ground + Send + Sync> = Arc::new(ground);
        let max_players = u32::try_from(PLAYERS + 1).expect("players");
        let mut world = world_with_spawns_in(settings(MANY, max_players), Vec::new());
        world.ground = Arc::clone(&ground);
        let mut places = Vec::new();
        for number in 1..=PLAYERS {
            #[allow(clippy::cast_precision_loss, reason = "a hundred players")]
            let (x, y) = (
                TOWN[0] + (number % 10) as f32 * SPACING_M,
                TOWN[1] + (number / 10) as f32 * SPACING_M,
            );
            let z = ground.floor_at(x, y, 200.0).unwrap_or(100.0);
            let admit = Admit {
                position: Point { x, y, z },
                ..admit_at(number, x, true)
            };
            world.admit(&admit, NOW, SERVER_TIME).expect("admit");
            places.push(Position { x, y, z });
        }
        world.take_messages();
        let (still, forward) = (standing(), running());
        let mut last: Vec<Option<InputRecord>> = vec![None; places.len()];
        let started = std::time::Instant::now();
        let mut records = 0_u64;
        for counter in 1..=FRAMES {
            for (index, number) in (1..=PLAYERS).enumerate() {
                let at = places[index];
                let camera = InputPosition::from_metres(at.x, at.y - BOOM_M, at.z + CAMERA_UP_M)
                    .expect("camera");
                let before = if counter == 1 { &still } else { &forward };
                let record =
                    InputRecord::frame(counter, FRAME_S, [0.0, 0.3], camera, &forward, before);
                let sent: Vec<InputRecord> = std::iter::once(record.clone())
                    .chain(last[index].replace(record))
                    .collect();
                let now = NOW + u64::from(counter) * 44;
                if let Some((_, next)) = world.move_from_input(&connection(number), &sent, now) {
                    places[index] = next;
                }
                records += 1;
            }
        }
        let elapsed = started.elapsed();
        #[allow(clippy::cast_precision_loss, reason = "a measure")]
        let per_record_us = elapsed.as_secs_f64() * 1e6 / records as f64;
        println!(
            "{records} input records of {PLAYERS} players in {elapsed:?}: {per_record_us:.1} us a record, {:.0} records a second on one core",
            1e6 / per_record_us
        );
    }
    use crate::combat::test_support::{TEST_LEVEL, TEST_MOB};
    use crate::combat::tests::test_combat;
    use crate::mobs::VitalsSpawn;

    /// How many of `item_id` `gear` holds in the bag and worn.
    fn bag_and_worn(gear: &Gear, item_id: &str) -> (u32, u32) {
        gear.carried()
            .iter()
            .filter(|item| item.item_id == item_id)
            .fold((0, 0), |(bag, worn), item| match item.place {
                ItemPlace::Bag(_) => (bag + item.quantity, worn),
                ItemPlace::Worn(_) => (bag, worn + item.quantity),
            })
    }

    #[test]
    fn a_quest_removal_takes_its_target_quantity_from_the_bag_first() {
        const IN_BAG: u32 = 2;
        const IN_QUICK_SLOT: u32 = 3;
        const TARGET_QTY: u32 = 4;
        let items = [
            CarriedItem {
                item_id: gear::tests::FLINT.to_owned(),
                quantity: TARGET_QTY,
                place: ItemPlace::Bag(0),
                state: nw_bus::ItemState::default(),
            },
            CarriedItem {
                item_id: gear::tests::POTION.to_owned(),
                quantity: IN_BAG,
                place: ItemPlace::Bag(1),
                state: nw_bus::ItemState::default(),
            },
            CarriedItem {
                item_id: gear::tests::POTION.to_owned(),
                quantity: IN_QUICK_SLOT,
                place: ItemPlace::Worn(QUICK_SLOT_1),
                state: nw_bus::ItemState::default(),
            },
        ];
        let mut gear = Gear::carried_in(
            &gear::tests::kits(),
            gear::tests::CHARACTER,
            &items,
            None,
            None,
        );
        // One of a stack (the `TargetQty` 1 of each `BearUrine_Gift` task), in any case.
        remove_quest_item(
            &mut gear,
            &gear::tests::FLINT.to_lowercase(),
            1,
            SERVER_TIME,
        );
        assert_eq!(bag_and_worn(&gear, gear::tests::FLINT), (TARGET_QTY - 1, 0));
        // The bag gives its two, the quick slot the rest.
        remove_quest_item(&mut gear, gear::tests::POTION, TARGET_QTY, SERVER_TIME);
        assert_eq!(
            bag_and_worn(&gear, gear::tests::POTION),
            (0, IN_BAG + IN_QUICK_SLOT - TARGET_QTY)
        );
        // A count above what is held takes what there is.
        remove_quest_item(&mut gear, gear::tests::FLINT, TARGET_QTY, SERVER_TIME);
        assert_eq!(bag_and_worn(&gear, gear::tests::FLINT), (0, 0));
    }

    #[test]
    fn a_quest_removal_of_all_the_player_holds_takes_the_worn_sword() {
        let mut gear = gear::tests::starter_gear().expect("gear");
        assert_eq!(bag_and_worn(&gear, gear::tests::SWORD), (0, 1));
        // `01_SoleSurvivor2_Tutorial_RemoveLongsword`: `TargetQty` 1 of the worn sword.
        remove_quest_item(&mut gear, gear::tests::SWORD, 1, SERVER_TIME);
        assert_eq!(bag_and_worn(&gear, gear::tests::SWORD), (0, 0));
    }

    /// The largest entity number that fits the 5-byte prefix code (35 bits).
    const LARGEST_NUMBER_SHIFT: u32 = 29;

    const RADIUS: f32 = 100.0;
    pub(super) const NOW: u64 = 10_000;
    pub(super) const SERVER_TIME: u64 = 7;
    /// A saved look: male, face05, skin01, hairstyle65m (player-appearance note).
    const SAVED_LOOK: [u8; LOOK_CHOICES] = [0, 5, 0, 65, 44, 4, 4, 11, 0, 6, 26, 14];
    /// 5 m/s with no margin and a burst of 1 s: at most 5 m in one move.
    const SPEED_MPS: f32 = 5.0;
    const BURST_SECONDS: f32 = 1.0;
    const GROUND_TOLERANCE_M: f32 = 2.0;
    const MAX_ABOVE_GROUND_M: f32 = 150.0;
    const LEVEL_M: f32 = 14_336.0;
    pub(super) const CELL_M: f32 = 2048.0;
    /// The first column of the second sim of two (columns 3 to 6).
    pub(super) const BORDER_X: f32 = 3.0 * CELL_M;
    const MARGIN_M: f32 = 5.0;
    const RETRY_MS: u64 = 1000;
    const GHOST_TTL_MS: u64 = 1000;
    pub(super) const MAX_PLAYERS: u32 = 3;
    pub(super) const MANY: usize = 1000;
    const TWO: usize = 2;
    const ONE_SECOND_MS: u64 = 1000;
    const A_BIT_LATER_MS: u64 = 100;
    const CLOSE_M: f32 = 0.01;
    const GENERATION: u64 = 5;
    const BUNDLES_BEFORE: u64 = 900;
    const GHOST_NUMBER: u64 = 99;
    const RESUME_BASE: u64 = 1 << 32;

    pub(super) fn slot(name: &str) -> SimSlot {
        SimSlot {
            id: BusId::try_from(name.to_owned()).expect("id"),
            generation: GENERATION,
        }
    }

    /// The sea height of the test level: below the test players.
    pub(super) const OCEAN_LEVEL_M: f32 = 20.0;

    /// The world of the test sims.
    pub(super) const TEST_WORLD_ID: Uuid =
        Uuid::from_u128(0x8d0f_4c2e_0000_4000_8000_0000_0000_0001);

    pub(super) fn settings(max_visible_players: usize, max_players: u32) -> WorldSettings {
        WorldSettings {
            world_id: TEST_WORLD_ID,
            interest_radius_m: RADIUS,
            max_visible_players,
            max_players,
            limits: MoveLimits::new(
                SPEED_MPS,
                0.0,
                BURST_SECONDS,
                GROUND_TOLERANCE_M,
                MAX_ABOVE_GROUND_M,
            )
            .expect("limits"),
            bounds: grid().bounds(),
            handoff_margin_m: MARGIN_M,
            handoff_retry_ms: RETRY_MS,
            ghost_ttl_ms: GHOST_TTL_MS,
            tick_threads: 1,
            level: OPEN_WORLD_LEVEL,
            logging_mining_duration_percent: 100,
            ocean_level_m: OCEAN_LEVEL_M,
            instance_role: false,
            world_events: false,
            instance_request_timeout_ms: INSTANCE_REQUEST_TIMEOUT_MS,
            max_gm_spawn: MAX_GM_SPAWN,
            closed_queues: crate::config::ClosedQueues::default(),
            start_beach: Some(StartBeach::MonarchsBluffs),
            own_state_lead: TEST_OWN_STATE_LEAD,
        }
    }

    /// The own state lead of the test worlds ([`settings`]).
    pub(super) const TEST_OWN_STATE_LEAD: u16 = OWN_STATE_LEAD_FREE;

    /// The GM spawn limit of the test worlds (the committed config's).
    pub(super) const MAX_GM_SPAWN: u32 = 50;

    /// The instance request wait of the test worlds.
    const INSTANCE_REQUEST_TIMEOUT_MS: u64 = 3000;

    fn world_of(name: &str, settings: WorldSettings) -> SimWorld {
        SimWorld::new(
            settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot(name),
            test_combat(),
            Arc::default(),
        )
    }

    pub(super) fn world() -> SimWorld {
        world_of("sim-a", settings(MANY, MAX_PLAYERS))
    }

    /// A spawn of the test mob type at (`x`, 10).
    pub(super) fn test_spawn(x: f32) -> VitalsSpawn {
        VitalsSpawn {
            vitals_id: nw_formats::objectstream::lowercase_crc32(TEST_MOB),
            level: TEST_LEVEL,
            position: [x, 10.0, 50.0],
            ..VitalsSpawn::default()
        }
    }

    /// A world of `sim-a` with the test mob spawns `spawns`.
    pub(super) fn world_with_spawns(spawns: Vec<VitalsSpawn>) -> SimWorld {
        world_with_spawns_in(settings(MANY, MAX_PLAYERS), spawns)
    }

    /// [`world_with_spawns`] with `settings`.
    pub(super) fn world_with_spawns_in(
        settings: WorldSettings,
        spawns: Vec<VitalsSpawn>,
    ) -> SimWorld {
        let mut combat = test_combat();
        combat.spawns = spawns.into();
        world_with_combat(settings, combat)
    }

    /// A world of `sim-a` with `settings` and the combat settings `combat` (its rows and
    /// spawns).
    pub(super) fn world_with_combat(settings: WorldSettings, combat: CombatSettings) -> SimWorld {
        SimWorld::new(
            settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::default(),
        )
    }

    fn grid() -> CellGrid {
        CellGrid::new(LEVEL_M, LEVEL_M, CELL_M).expect("grid")
    }

    /// The table of `names` in column stripes.
    pub(super) fn table(names: &[&str]) -> CellTable {
        let indexes: Vec<u16> = (0..).take(names.len()).collect();
        let owners = CellOwners::columns(grid(), &indexes);
        CellTable {
            version: 1,
            cell_size_m: CELL_M,
            columns: grid().columns(),
            rows: grid().rows(),
            sims: names.iter().map(|name| slot(name)).collect(),
            owners: owners.cells().to_vec(),
            maintenance_left_ms: None,
        }
    }

    pub(super) fn connection(number: u64) -> ConnectionRef {
        ConnectionRef {
            gateway: BusId::try_from("gw-1".to_owned()).expect("id"),
            connection: number,
        }
    }

    fn at(x: f32) -> Position {
        Position {
            x,
            y: 10.0,
            z: 50.0,
        }
    }

    /// The character name of test player `number`.
    fn player_name(number: u64) -> String {
        format!("Player{number}")
    }

    pub(super) fn admit_at(number: u64, x: f32, login: bool) -> Admit {
        Admit {
            connection: connection(number),
            account: Uuid::new_v4(),
            character: Uuid::new_v4(),
            name: player_name(number),
            entity: number,
            position: Point {
                x,
                y: 10.0,
                z: 50.0,
            },
            login,
            handoffs: 0,
            bundles_sent: 0,
            look: None,
            backstory: None,
            items: None,
            inventory: PlayerInventory::default(),
            quests: PlayerQuests::default(),
            progression: PlayerProgression::default(),
            game_master: false,
            account_in_probation: false,
            entitlements: Vec::new(),
            balances: nw_bus::AccountBalances::default(),
            holds: nw_bus::StaffHolds::default(),
        }
    }

    pub(super) fn join(world: &mut SimWorld, number: u64, x: f32) {
        world
            .admit(&admit_at(number, x, true), NOW, SERVER_TIME)
            .expect("admit");
        // The combat tests treat a joined player as already in the world, so end its spawn
        // protection (a real client does this with its first time sync request).
        let entity = world.player_by_number(number).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
    }

    #[test]
    fn a_shove_moves_the_player_and_holds_its_client_moves() {
        const MOB_X: f32 = CELL_M / 2.0;
        const SHOVE_MS: u64 = 200;
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 4.0);
        tick(&mut world, NOW);
        let entity = world.player_by_number(1).expect("player");
        let at = |world: &SimWorld| {
            world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position()
        };
        let start = at(&world);
        let pull = Order::Shove {
            mob: crate::mobs::mob_entity(0),
            shove: Shove::To(2.0),
            length_ms: SHOVE_MS,
        };
        assert!(world.mob_order(entity, 1, &pull, NOW));
        assert!(
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .push
                .is_none(),
            "no push over floor nobody walked on"
        );
        // The players walked between the mob and the player: open floor.
        for step in 0..=16 {
            #[allow(clippy::cast_precision_loss, reason = "a few steps")]
            let x = MOB_X + step as f32 / 4.0;
            world.walked_floor.walked(Position { x, ..start });
        }
        assert!(world.mob_order(entity, 1, &pull, NOW));
        assert!(matches!(
            world.move_to(&connection(1), start, NOW + 1),
            Err(MoveError::Pushed)
        ));
        world.tick_pushes(NOW + SHOVE_MS / 2);
        assert!((at(&world).x - (MOB_X + 3.0)).abs() < 1e-3, "halfway");
        world.tick_pushes(NOW + SHOVE_MS);
        assert!((at(&world).x - (MOB_X + 2.0)).abs() < 1e-3, "2 m in front");
        assert!(
            world.world.get::<Player>(entity).expect("player").moved,
            "the end goes as a server move"
        );
        world.tick_pushes(NOW + SHOVE_MS + 1);
        assert!(
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .push
                .is_none()
        );
        assert!(!matches!(
            world.move_to(&connection(1), at(&world), NOW + SHOVE_MS + 2),
            Err(MoveError::Pushed)
        ));
    }

    #[test]
    fn a_dead_player_is_not_shoved_or_swung_at() {
        const MOB_X: f32 = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 4.0);
        tick(&mut world, NOW);
        let entity = world.player_by_number(1).expect("player");
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        for step in 0..=16 {
            #[allow(clippy::cast_precision_loss, reason = "a few steps")]
            let x = MOB_X + step as f32 / 4.0;
            world.walked_floor.walked(Position { x, ..start });
        }
        let max = world
            .world
            .get::<Vitals>(entity)
            .expect("vitals")
            .health
            .max();
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .health
            .take(max);
        let mob = crate::mobs::mob_entity(0);
        let pull = Order::Shove {
            mob,
            shove: Shove::To(2.0),
            length_ms: 200,
        };
        assert!(world.mob_order(entity, 1, &pull, NOW));
        assert!(
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .push
                .is_none(),
            "no pull of a body"
        );
        let swings_before = world.scripted_swings.len();
        let swing = Order::Swing {
            mob,
            mob_move: encounter::tests::any_mob_move(),
        };
        assert!(world.mob_order(entity, 1, &swing, NOW));
        assert_eq!(
            world.scripted_swings.len(),
            swings_before,
            "no swing at a body"
        );
    }

    #[test]
    fn a_push_away_goes_further_from_the_mob() {
        let mob = Position {
            x: 0.0,
            y: 0.0,
            z: 22.0,
        };
        let player = Position {
            x: 3.0,
            y: 4.0,
            z: 22.5,
        };
        let pushed = shoved_to(player, mob, Shove::Away(5.0)).expect("pushed");
        assert!((pushed.horizontal_distance(mob) - 10.0).abs() < 1e-4);
        assert_eq!(pushed.z, player.z);
        assert_eq!(shoved_to(mob, mob, Shove::To(2.0)), None);
    }

    /// The entity numbers in the replication bundles of one connection this tick.
    fn seen_by(world: &SimWorld, outgoing: &[Outgoing], who: &ConnectionRef) -> Vec<u64> {
        positions_seen_by(world, outgoing, who)
            .into_iter()
            .map(|(number, _)| number)
            .collect()
    }

    /// The reliable messages of player `number` among `outgoing`.
    pub(super) fn messages_to(outgoing: &[Outgoing], number: u64) -> Vec<ServerMessage> {
        outgoing
            .iter()
            .filter(|out| {
                out.connection == connection(number)
                    && out.reliable
                    && out.channel == MESSAGE_CHANNEL
            })
            .flat_map(|out| &out.envelopes)
            .map(|bytes| {
                let envelope = Envelope::decode(bytes).expect("envelope");
                ServerMessage::from_envelope(&envelope)
                    .expect("known")
                    .expect("decodes")
            })
            .collect()
    }

    fn bundle_of(outgoing: &[Outgoing], who: &ConnectionRef) -> Option<ReplicatedStateBundle> {
        let message = outgoing
            .iter()
            .find(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)?;
        Some(bundle_in(&message.envelopes[0]))
    }

    /// The member states of the own group of the bundle of `who` in `outgoing`; none without a
    /// bundle.
    pub(super) fn own_member_states(
        outgoing: &[Outgoing],
        who: &ConnectionRef,
    ) -> Vec<MemberState> {
        bundle_of(outgoing, who)
            .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
            .unwrap_or_default()
            .into_iter()
            .filter(SlotUpdate::is_local_player)
            .flat_map(|update| update.members)
            .map(|member| member.state)
            .collect()
    }

    pub(super) fn bundle_in(bytes: &[u8]) -> ReplicatedStateBundle {
        let envelope = Envelope::decode(bytes).expect("envelope");
        let Some(Ok(ServerMessage::Bundle(bundle))) = ServerMessage::from_envelope(&envelope)
        else {
            panic!("expected a bundle");
        };
        bundle
    }

    /// The entity in slot `interest` of `who`, as this sim gave the slots.
    fn entity_in_slot(world: &SimWorld, who: &ConnectionRef, interest: u16) -> Option<u64> {
        let player = world.world.get::<Player>(*world.by_connection.get(who)?)?;
        if interest == LOCAL_PLAYER_INTEREST {
            return Some(player.number);
        }
        player
            .slots
            .assigned()
            .iter()
            .find(|(_, slot)| **slot == interest)
            .map(|(entity, _)| *entity)
    }

    /// The groups of `bundle` of `who`, each with the entity of its slot; the never-carded
    /// slot-2 entity (the mutations and the territory claims) is left out.
    fn groups_in(
        world: &SimWorld,
        who: &ConnectionRef,
        bundle: &ReplicatedStateBundle,
    ) -> Vec<(u64, SlotUpdate)> {
        SlotRead::of(bundle)
            .expect("read")
            .updates
            .into_iter()
            .filter(|update| u64::from(update.interest) != nw_messages::LAND_CLAIM_MANAGER_INTEREST)
            .map(|update| {
                let entity = update
                    .entity
                    .or_else(|| entity_in_slot(world, who, update.interest))
                    .expect("every slot is tied");
                (entity, update)
            })
            .collect()
    }

    /// The entity numbers and x positions in every replication bundle of one connection this tick.
    fn positions_seen_by(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
    ) -> Vec<(u64, f32)> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| {
                out.envelopes.iter().flat_map(|bytes| {
                    groups_in(world, who, &bundle_in(bytes))
                        .into_iter()
                        .filter_map(|(entity, update)| Some((entity, update.position?.x)))
                })
            })
            .collect()
    }

    pub(super) fn tick(world: &mut SimWorld, now: u64) -> TickOutput {
        world.tick(now, SERVER_TIME).expect("tick")
    }

    /// The mob's spawn card in the bundle of `who`: its slot and `GdeRef`.
    fn mob_card(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        mob: u64,
    ) -> Option<(u16, [u8; nw_messages::RAW_ID_LEN])> {
        let bundle = bundle_of(outgoing, who)?;
        groups_in(world, who, &bundle)
            .into_iter()
            .find(|(entity, update)| *entity == mob && update.card.is_some())
            .and_then(|(_, update)| Some((update.interest, update.card?.gde_ref?)))
    }

    /// The slots that the bundle of `who` stops.
    fn stops_of(outgoing: &[Outgoing], who: &ConnectionRef) -> Vec<u16> {
        bundle_of(outgoing, who)
            .and_then(|bundle| bundle.index_block)
            .map(|block| {
                let stops = usize::try_from(block.stop_count).expect("count");
                block.indexes.into_iter().take(stops).collect()
            })
            .unwrap_or_default()
    }

    /// A world whose one mob, of spawn `index`, respawns `respawn_ms` after its death, with
    /// player 1 beside it. The spawns before it lie in the other sim's cells; each test takes its
    /// own index, so no other test's world gives its mob number another id.
    fn respawn_world(index: u32, respawn_ms: u64) -> SimWorld {
        let mut combat = test_combat();
        combat.mob_respawn_ms = respawn_ms;
        let elsewhere = LEVEL_M - CELL_M / 2.0;
        let mut spawns: Vec<VitalsSpawn> = (0..index).map(|_| test_spawn(elsewhere)).collect();
        spawns.push(test_spawn(CELL_M / 2.0));
        combat.spawns = spawns.into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::default(),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, CELL_M / 2.0 + 2.0);
        world
    }

    #[test]
    fn a_respawned_mob_is_a_new_spawn_with_a_new_id_and_card() {
        const RESPAWN_MS: u64 = 1_000;
        const TICK_MS: u64 = 33;
        const LETHAL: u32 = 100_000;
        const INDEX: u32 = 301;
        let mob = crate::mobs::mob_entity(INDEX);
        let who = connection(1);
        let mut world = respawn_world(INDEX, RESPAWN_MS);
        let first = tick(&mut world, NOW);
        let (slot_before, id_before) = mob_card(&world, &first.messages, &who, mob).expect("card");
        assert!(nw_messages::is_dynamic_raw_id(&id_before));
        world.apply_hit(mob, 1, LETHAL, 0, NOW);
        let mut now = NOW;
        let mut stops = Vec::new();
        let card = loop {
            now += TICK_MS;
            let output = tick(&mut world, now);
            stops.extend(stops_of(&output.messages, &who));
            if let Some(card) = mob_card(&world, &output.messages, &who, mob) {
                break card;
            }
            assert!(now < NOW + 2 * RESPAWN_MS, "the mob respawns with a card");
        };
        assert!(world.mobs.health(mob).is_some_and(|health| health > 0));
        let id_after = nw_messages::raw_id_of_entity(mob);
        assert_ne!(id_after, id_before, "a new id per spawn");
        assert_eq!(nw_messages::entity_of_raw_id(&id_before), None);
        assert!(stops.contains(&slot_before), "the old card's slot stops");
        // A stopped slot may serve the new spawn once its stop has gone out.
        let (_, card_id) = card;
        assert_eq!(card_id, id_after, "the new card names the new id");
    }

    #[test]
    fn players_and_mobs_that_leave_take_their_ids_along() {
        const CYCLES: u64 = 20;
        const INDEX: u32 = 302;
        /// Player numbers of this test only.
        const FIRST_PLAYER: u64 = 0x3f00_0000_0100;
        let mob = crate::mobs::mob_entity(INDEX);
        let mut world = respawn_world(INDEX, crate::config::DEFAULT_MOB_RESPAWN_MS);
        tick(&mut world, NOW);
        let mob_id = nw_messages::raw_id_of_entity(mob);
        let mut player_ids = Vec::new();
        for cycle in 0..CYCLES {
            let number = FIRST_PLAYER + cycle;
            join(&mut world, number, CELL_M / 2.0 + 3.0);
            tick(&mut world, NOW + cycle);
            player_ids.push(nw_messages::raw_id_of_entity(number));
            world.leave(&connection(number));
        }
        for id in &player_ids {
            assert_eq!(
                nw_messages::entity_of_raw_id(id),
                None,
                "a player's id goes with it"
            );
        }
        assert_eq!(nw_messages::entity_of_raw_id(&mob_id), Some(mob));
        assert!(nw_messages::holds_raw_id(world.raw_ids, mob));
        // The mob's cell goes to another sim: the mob leaves with its id. The registry is
        // process-wide and mob numbers come from spawn indexes, so another test's world may
        // hold the same mob's entry: this world's hold is what goes.
        world.set_table(&table(&["sim-b", "sim-a"])).expect("table");
        tick(&mut world, NOW + CYCLES);
        assert!(
            !nw_messages::holds_raw_id(world.raw_ids, mob),
            "a mob's id goes with it"
        );
    }

    #[test]
    fn a_ghosts_id_is_held_while_it_is_sent_and_a_new_one_recards_it() {
        /// A player number of this test only.
        const GHOST: u64 = 0x3_f000_0001;
        let who = connection(1);
        let mut world = world();
        join(&mut world, 1, 0.0);
        let id = nw_messages::as_dynamic_raw_id([0x5c; nw_messages::RAW_ID_LEN]);
        let ghost = Ghost {
            entity: GHOST,
            position: Point {
                x: 10.0,
                y: 10.0,
                z: 50.0,
            },
            mob: None,
            player: None,
        };
        world.adopt_ghost_ids(&[(GHOST, id)]);
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW);
        let first = tick(&mut world, NOW);
        assert_eq!(nw_messages::entity_of_raw_id(&id), Some(GHOST));
        let seen = seen_by(&world, &first.messages, &who);
        assert!(seen.contains(&GHOST), "{seen:?}");
        // Its owner respawned it: a new id, and a new card here.
        let renewed = nw_messages::as_dynamic_raw_id([0x6e; nw_messages::RAW_ID_LEN]);
        world.adopt_ghost_ids(&[(GHOST, renewed)]);
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW + 33);
        let again = tick(&mut world, NOW + 33);
        assert_eq!(nw_messages::entity_of_raw_id(&id), None);
        assert!(
            !stops_of(&again.messages, &who).is_empty(),
            "the old slot stops"
        );
        // The other sim stops sending it: the id goes.
        world.set_ghosts(&slot("sim-b").id, Vec::new(), NOW + 66);
        tick(&mut world, NOW + 66);
        assert_eq!(nw_messages::entity_of_raw_id(&renewed), None);
    }

    #[test]
    fn the_cell_table_spawns_the_mobs_of_this_sims_cells() {
        let west = CELL_M / 2.0;
        let east = LEVEL_M - CELL_M / 2.0;
        let spawns = [west, west + 1.0, east].map(test_spawn).to_vec();
        let mut world = world_with_spawns(spawns);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let changes = world.take_mob_changes();
        assert_eq!((changes.spawned, changes.removed), (2, 0));
        let total: usize = world.mob_counts().iter().map(|(_, count)| count).sum();
        assert_eq!(total, 2);
        world.set_table(&table(&["sim-b", "sim-a"])).expect("table");
        let changes = world.take_mob_changes();
        assert_eq!((changes.spawned, changes.removed), (1, 2));
    }

    #[test]
    fn a_border_mob_is_a_ghost_next_door() {
        let mut world = world_with_spawns(vec![test_spawn(BORDER_X - 20.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 60.0);
        tick(&mut world, NOW);
        let ghosts = tick(&mut world, NOW + 33).ghosts;
        let (target, entities) = &ghosts[0];
        assert_eq!(target, &slot("sim-b").id);
        let mob = entities
            .iter()
            .find(|ghost| ghost.mob.is_some())
            .expect("the mob is a ghost");
        assert_eq!(mob.entity, crate::mobs::mob_entity(0));
        assert_eq!(mob.mob.map(|state| state.returning), Some(false));
    }

    /// The member classes of `entity` in every bundle of `who`, in order.
    fn classes_of(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        entity: u64,
    ) -> Vec<u64> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(world, who, &bundle_in(bytes)))
            .filter(|(number, _)| *number == entity)
            .flat_map(|(_, update)| update.members)
            .map(|member| member.state.type_index())
            .collect()
    }

    /// [`classes_of`] the bundles of the next tick.
    fn next_classes_of(
        world: &mut SimWorld,
        now: u64,
        who: &ConnectionRef,
        entity: u64,
    ) -> Vec<u64> {
        let messages = tick(world, now).messages;
        classes_of(world, &messages, who, entity)
    }

    const CARD_CLASSES: [u64; 2] = [GDE_METADATA_TYPE_INDEX, ALC_TYPE_INDEX];

    #[test]
    fn a_mob_entering_view_sends_its_card_and_alc_once() {
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        let mob = crate::mobs::mob_entity(0);
        assert_eq!(
            next_classes_of(&mut world, NOW, &connection(1), mob),
            CARD_CLASSES
        );
        assert_eq!(
            next_classes_of(&mut world, NOW + 33, &connection(1), mob),
            [ALC_TYPE_INDEX]
        );
    }

    #[test]
    fn an_open_world_mob_sends_no_look_target() {
        const TICKS: u64 = 10;
        let x = CELL_M / 2.0;
        // A prefab look, so its groups go the prefab way.
        let prefab = format!(
            r#"[{{"vitals_id":{},"vitals_name":null,"asset":"{SAILOR_ASSET_HEX}","sub_id":2,
                "alc_component":5,"vitals_component":9,"first_members":[],"death_members":[],
                "seen":1}}]"#,
            nw_formats::objectstream::lowercase_crc32(TEST_MOB)
        );
        let prefabs = nw_content::mob_prefabs::MobPrefabs::parse(&prefab).expect("table");
        let (mob_looks, _) = crate::player_content::MobLooks::of(&prefabs);
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(x)].into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                mob_looks,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        let mob = crate::mobs::mob_entity(0);
        let mut classes = Vec::new();
        for step in 0..TICKS {
            classes.extend(next_classes_of(
                &mut world,
                NOW + 33 * step,
                &connection(1),
                mob,
            ));
        }
        assert_eq!(world.mobs.target(mob), Some(1), "it fights the player");
        assert!(
            !classes.contains(&nw_messages::LOOK_TARGETING_TYPE_INDEX),
            "its prefab's component 4 may hold another state: {classes:?}"
        );
    }

    #[test]
    fn the_world_snapshot_has_players_and_awake_mobs() {
        const FAR_M: f32 = 500.0;
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x), test_spawn(x + FAR_M)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        tick(&mut world, NOW);
        let (players, mobs, counts) = world.snapshot();
        assert_eq!(players.len(), 1);
        assert_eq!((players[0].entity, players[0].dead), (1, false));
        assert_eq!(players[0].name, player_name(1));
        assert_eq!(
            mobs.iter().map(|mob| mob.entity).collect::<Vec<_>>(),
            vec![crate::mobs::mob_entity(0)],
            "only the awake mob"
        );
        assert_eq!(counts[0], 1, "the far mob sleeps and is only counted");
        assert_eq!(counts.iter().sum::<u32>(), 2);
    }

    #[test]
    fn a_dead_player_is_marked() {
        const LETHAL: u32 = 100_000;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, CELL_M / 2.0);
        world.apply_hit(1, crate::mobs::mob_entity(0), LETHAL, 0, NOW);
        assert!(world.snapshot().0[0].dead);
    }

    #[test]
    fn bundle_members_count_self_and_others() {
        const PLAYERS: u64 = 3;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        for number in 1..=PLAYERS {
            join(&mut world, number, CELL_M / 2.0 + number as f32);
        }
        // The world has no weekly mutations, so no scheduler group, but each client gets the
        // slot-2 entity once: its position, card, claims, global map data (3780) and war data
        // (1739), as in the retail spawn group (wars study 2026-11-12: 1739 goes in the same
        // group as 3780 and 3086); the arrival's arena state takes the place of the card's own.
        const SLOT_2_SPAWN_MEMBERS: u64 = 5;
        assert_eq!(
            tick(&mut world, NOW + OWN_CARD_DELAY_MS).bundle_members,
            PLAYERS * (2 + PLAYER_EMPTY_COMPONENTS.len() as u64)
                + PLAYERS * (PLAYERS - 1) * (2 + REMOTE_PLAYER_CARD_CLASSES.len() as u64)
                + PLAYERS * SLOT_2_SPAWN_MEMBERS,
            "3 bundles of 3 groups: the own player's card, its empty player components and its \
             position, each other player's card, the states retail shows of it and its \
             position (no name tag before a gather), and the slot-2 entity of each player"
        );
    }

    /// The name tag states of the first cards that player 1 gets of itself and of player 2,
    /// when both players' name tags were set since their login (`gathered`) or not.
    fn first_card_name_tags(gathered: bool) -> (Vec<MemberState>, Vec<MemberState>) {
        use nw_messages::player_components::PLAYER_NAME_TAG_TYPE_INDEX;
        const VIEWER: u64 = 1;
        const OTHER: u64 = 2;
        const APART_M: f32 = 2.0;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, VIEWER, CELL_M / 2.0);
        join(&mut world, OTHER, CELL_M / 2.0 + APART_M);
        for number in [VIEWER, OTHER] {
            let entity = world.player_by_number(number).expect("player");
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .name_tag_set = gathered;
        }
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let name_tags = |entity| -> Vec<MemberState> {
            states_of(&world, &messages, &connection(VIEWER), entity)
                .into_iter()
                .filter(|state| state.type_index() == PLAYER_NAME_TAG_TYPE_INDEX)
                .collect()
        };
        (name_tags(VIEWER), name_tags(OTHER))
    }

    /// Inferred ([`nw_messages::player_components::NAME_TAG_IDLE`]): a card holds the name tag
    /// only once the player's name tag was set since its login, then at 0 outside a gather.
    /// Before, the own card sets no slot of it and another player's card leaves it out.
    #[test]
    fn a_card_carries_the_name_tag_at_0_only_after_the_first_gather() {
        use nw_messages::player_components::{
            NAME_TAG_IDLE, PLAYER_NAME_TAG_TYPE_INDEX, name_tag_member,
        };
        let (own, other) = first_card_name_tags(false);
        assert_eq!(
            own,
            [MemberState::Empty(nw_messages::EmptyState {
                class: PLAYER_NAME_TAG_TYPE_INDEX
            })],
            "the own card before a gather: no slot set"
        );
        assert!(
            other.is_empty(),
            "another player's card before a gather: none"
        );
        let idle = name_tag_member(NAME_TAG_IDLE).state;
        assert_eq!(
            first_card_name_tags(true),
            (vec![idle.clone()], vec![idle]),
            "both cards after a gather: 0"
        );
    }

    #[test]
    fn another_player_gets_its_card_once_with_only_what_retail_shows() {
        const TICK_MS: u64 = 33;
        const VIEWER: u64 = 1;
        const OTHER: u64 = 2;
        const APART_M: f32 = 2.0;
        const REFRESH_PERIODS: u64 = 3;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, VIEWER, CELL_M / 2.0);
        join(&mut world, OTHER, CELL_M / 2.0 + APART_M);
        let viewer = connection(VIEWER);
        let mut cards: Vec<BTreeSet<u64>> = Vec::new();
        let mut first_states: Vec<nw_messages::AlcState> = Vec::new();
        let mut card_states: Vec<MemberState> = Vec::new();
        for step in 0..=CARD_REFRESH_BUNDLES * REFRESH_PERIODS {
            let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS + step * TICK_MS).messages;
            for out in messages
                .iter()
                .filter(|out| out.connection == viewer && out.channel == REPLICATION_CHANNEL)
            {
                for bytes in &out.envelopes {
                    for (entity, update) in groups_in(&world, &viewer, &bundle_in(bytes)) {
                        if entity == OTHER && update.card.is_some() {
                            cards.push(
                                update
                                    .members
                                    .iter()
                                    .map(|member| member.state.type_index())
                                    .collect(),
                            );
                            card_states
                                .extend(update.members.iter().map(|member| member.state.clone()));
                            first_states.extend(update.members.iter().filter_map(|member| {
                                match &member.state {
                                    MemberState::Alc(alc) => Some(alc.clone()),
                                    _ => None,
                                }
                            }));
                        }
                    }
                }
            }
        }
        assert_eq!(
            cards.len(),
            1,
            "one card while the other player stays in view, as on retail (general-other-01)"
        );
        let retail: BTreeSet<u64> = [GDE_METADATA_TYPE_INDEX, ALC_TYPE_INDEX]
            .into_iter()
            .chain(REMOTE_PLAYER_CARD_CLASSES)
            .collect();
        assert_eq!(
            cards[0], retail,
            "the states retail shows of another player, never its coins, bags or progression \
             points, and no name tag before its first gather"
        );
        /// The ALC slot byte of slot 0 alone.
        const ALC_SLOT_0: u8 = 0x01;
        let mut alc = nw_messages::Writer::new();
        first_states[0].write(&mut alc);
        assert_eq!(
            alc.finish()[0],
            ALC_SLOT_0,
            "its first state without the own client's slot 1 (retail: 40 of 40 first cards)"
        );
        let player = card_states
            .iter()
            .find_map(|state| match state {
                MemberState::PlayerComponent(player) => Some(player.clone()),
                _ => None,
            })
            .expect("3935");
        assert_eq!(
            player.character_name.as_deref(),
            Some(player_name(OTHER).as_bytes()),
            "its name (retail: every other player's first card)"
        );
        assert_eq!(player.home_world_id, Some(*TEST_WORLD_ID.as_bytes()));
        assert_eq!(player.looking_through_loadout, Some(false));
        assert!(
            card_states.iter().any(|state| matches!(
                state,
                MemberState::Progression(ProgressionState {
                    level: Some(_),
                    experience: None,
                    rested: None,
                })
            )),
            "its level alone: {card_states:?}"
        );
        assert!(
            card_states.iter().any(|state| matches!(
                state,
                MemberState::Vitals(vitals)
                    if vitals.slot_0.is_some_and(|slot| slot.vitals_data.is_some_and(|life| !life.is_dead()))
            )),
            "its life block: alive"
        );
    }

    /// The `Camping` entry of the own 911 list in the bundle of `who`: its rank and points as that
    /// bundle sends them (`None` for a list it leaves out), or `None` without a 911 or without
    /// the entry. `ids` keeps the list's ids across bundles.
    fn camping_in(
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        ids: &mut Vec<u32>,
    ) -> Option<(Option<u16>, Option<u64>)> {
        use nw_messages::list_delta::ReplicatedList;
        let bundle = bundle_of(outgoing, who)?;
        let known = nw_messages::BundlePayload::decode_known(&bundle.payload).expect("payload");
        let state = known
            .members
            .iter()
            .find_map(|(member, _)| match &member.state {
                MemberState::CategoricalProgression(state) => Some(state.clone()),
                _ => None,
            })?;
        match &state.progression_ids {
            Some(ReplicatedList::Full(list)) => ids.clone_from(&list.elements),
            Some(ReplicatedList::Changes(changes)) => {
                for change in changes {
                    let index = usize::try_from(change.index).expect("index");
                    if index >= ids.len() {
                        ids.resize(index + 1, 0);
                    }
                    ids[index] = change.value;
                }
            }
            None => {}
        }
        let camping =
            nw_formats::objectstream::lowercase_crc32(nw_content::progression::CAMPING_PROGRESSION);
        let index = ids.iter().position(|id| *id == camping)?;
        fn at<T: Copy>(list: Option<&ReplicatedList<T>>, index: usize) -> Option<T> {
            match list? {
                ReplicatedList::Full(list) => list.elements.get(index).copied(),
                ReplicatedList::Changes(changes) => changes
                    .iter()
                    .find(|change| usize::try_from(change.index).is_ok_and(|at| at == index))
                    .map(|change| change.value),
            }
        }
        let sent = (
            at(state.ranks.as_ref(), index),
            at(state.points.as_ref(), index),
        );
        (sent != (None, None)).then_some(sent)
    }

    /// A world whose players level up by 100 experience a level and whose camp tiers open at
    /// the retail milestone levels, with one player.
    fn camping_world(number: u64) -> SimWorld {
        use nw_content::progression::{CAMPING_PROGRESSION, Progression, ProgressionSource};
        const LEVEL_EXPERIENCE: u32 = 100;
        const LEVELS: u32 = 60;
        /// `Camping`: `MaxLevel` 5, one point a rank (content bundle 25810808).
        const CAMPING_TOP: i64 = 5;
        /// `MilestoneLevel` of `CampingT1` to `CampingT5` (content bundle 25810808).
        const CAMP_TIER_LEVELS: [u32; 5] = [10, 15, 25, 40, 55];
        let progression = Progression::build(
            (0..LEVELS).map(|level| (i64::from(level), i64::from(level * LEVEL_EXPERIENCE))),
            std::iter::empty(),
            std::iter::empty::<(&str, i64)>(),
        )
        .with_progressions([ProgressionSource {
            id: CAMPING_PROGRESSION.to_owned(),
            max_level: CAMPING_TOP,
            auto_rank_up: true,
            ranks: (0..=CAMPING_TOP).map(|rank| (rank, 1)).collect(),
        }])
        .with_camp_tier_levels(CAMP_TIER_LEVELS);
        let mut world = world_with_spawns(Vec::new());
        world.content = Arc::new(crate::player_content::PlayerContent {
            progression,
            ..crate::player_content::PlayerContent::default()
        });
        join(&mut world, number, CELL_M / 2.0);
        world
    }

    /// Sets the level (zero-based) of player `number`.
    fn set_level(world: &mut SimWorld, number: u64, level: u32) {
        let command = nw_bus::AdminCommand {
            request: Uuid::from_u128(1),
            actor: None,
            action: nw_bus::AdminAction::SetLevel {
                entity: number,
                level,
            },
        };
        assert_eq!(world.admin(&command, NOW), nw_bus::AdminReply::Done);
    }

    #[test]
    fn a_level_up_opens_its_camp_tier_in_the_same_bundle_as_retail() {
        const PLAYER: u64 = 1;
        let mut world = camping_world(PLAYER);
        let who = connection(PLAYER);
        let mut ids = Vec::new();
        let mut now = NOW + OWN_CARD_DELAY_MS;
        let mut next = |world: &mut SimWorld, ids: &mut Vec<u32>| {
            let outgoing = tick(world, now);
            now += crate::config::TICK_MS;
            camping_in(&outgoing.messages, &who, ids)
        };
        assert_eq!(next(&mut world, &mut ids), None, "no camp tier at level 1");
        set_level(&mut world, PLAYER, 8);
        assert_eq!(next(&mut world, &mut ids), None, "none at level 9");
        // Retail `Playthrough_Part_01` 1,606.863 s: a new entry, rank 1 and 0 points, with the
        // level 10 level up.
        set_level(&mut world, PLAYER, 9);
        assert_eq!(next(&mut world, &mut ids), Some((Some(1), Some(0))));
        // 2,361.837 s: rank 2 alone with the level 15 level up.
        set_level(&mut world, PLAYER, 14);
        assert_eq!(next(&mut world, &mut ids), Some((Some(2), None)));
        set_level(&mut world, PLAYER, 13);
        assert_eq!(
            next(&mut world, &mut ids),
            None,
            "a lower level keeps the tier"
        );
    }

    #[test]
    fn a_character_past_a_camp_tier_has_it_in_its_first_card() {
        const PLAYER: u64 = 1;
        /// Level 16, zero-based (the live player of 2026-11-15 had no tier at level 16).
        const LEVEL: u32 = 15;
        let mut world = camping_world(PLAYER);
        set_level(&mut world, PLAYER, LEVEL);
        let mut ids = Vec::new();
        let outgoing = tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        assert_eq!(
            camping_in(&outgoing.messages, &connection(PLAYER), &mut ids),
            Some((Some(2), Some(0))),
            "the whole list holds the tier of the level"
        );
        let entity = world.player_by_number(PLAYER).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!(
            player.masteries.rank(
                &world.content.progression,
                nw_content::progression::CAMPING_PROGRESSION
            ),
            2,
            "a tier 2 camp may be placed"
        );
    }

    #[test]
    fn a_tick_times_each_of_its_parts_in_run_order() {
        let mut world = world_with_spawns(Vec::new());
        join(&mut world, 1, CELL_M / 2.0);
        let parts = tick(&mut world, NOW + OWN_CARD_DELAY_MS).parts;
        let labelled = parts.labelled();
        let labels: Vec<&str> = labelled.iter().map(|(label, _)| *label).collect();
        assert_eq!(
            labels,
            [
                TickParts::GHOSTS,
                TickParts::MOBS,
                TickParts::GAMEPLAY,
                TickParts::CARDS,
                TickParts::BUNDLES
            ]
        );
        assert!(
            labelled.iter().all(|(_, seconds)| *seconds >= 0.0),
            "{parts:?}"
        );
        assert!(parts.bundles > 0.0, "the bundle of a player takes time");
    }

    #[test]
    fn before_its_client_spawned_the_own_player_goes_out_only_whole() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let own_groups = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .map(|update| update.card.is_some())
                .collect::<Vec<bool>>()
        };
        assert!(
            own_groups(&mut world, NOW).is_empty(),
            "no card on the login tick: the client has not applied LevelInfoChanged yet"
        );
        let card_at = NOW + OWN_CARD_DELAY_MS;
        assert_eq!(
            own_groups(&mut world, card_at),
            vec![true],
            "the whole card once the login has settled"
        );
        // The same card bundle goes out again every OWN_CARD_RESEND_MS until the spawn
        // (retail resends its first bundle; live 2026-09-22), and nothing else: not a
        // fresh build, not even a card refresh.
        let mut last_card_ms = card_at;
        for step in 1..=CARD_REFRESH_BUNDLES {
            let now = card_at + 33 * step;
            let groups = own_groups(&mut world, now);
            if now.saturating_sub(last_card_ms) >= OWN_CARD_RESEND_MS {
                assert_eq!(groups, vec![true], "the card again on the resend interval");
                last_card_ms = now;
            } else {
                assert!(
                    groups.is_empty(),
                    "nothing more for the own slot before the spawn, not even a card refresh"
                );
            }
        }
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        assert_eq!(
            own_groups(&mut world, card_at + 33 * (CARD_REFRESH_BUNDLES + 1)),
            vec![false],
            "the position every tick after the spawn"
        );
        // Retail never sent the own card again after the spawn (newchar-retail-2026-09-18).
        let after_spawn = card_at + 33 * (CARD_REFRESH_BUNDLES + 1);
        let carded = (1..=CARD_REFRESH_BUNDLES * 3)
            .flat_map(|step| own_groups(&mut world, after_spawn + 33 * step))
            .filter(|carded| *carded)
            .count();
        assert_eq!(carded, 0, "no own card again after the spawn");
    }

    #[test]
    fn each_changed_item_sends_an_empty_storage_search_before_its_bundle() {
        let mut world = world_with_kit_player(settings(MANY, MAX_PLAYERS).level, CELL_M / 2.0);
        let entity = world.player_by_number(1).expect("player");
        // The places of the storage searches and of the bundle among the outgoing messages.
        let sent = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            let mut searches = Vec::new();
            let mut first_bundle = None;
            for (index, out) in messages.iter().enumerate() {
                if out.connection != connection(1) {
                    continue;
                }
                if out.channel == REPLICATION_CHANNEL {
                    first_bundle.get_or_insert(index);
                }
                if out.channel == MESSAGE_CHANNEL {
                    let count = messages_to(std::slice::from_ref(out), 1)
                        .iter()
                        .filter(|message| matches!(message, ServerMessage::StorageSearchItems(_)))
                        .count();
                    searches.extend(std::iter::repeat_n(index, count));
                }
            }
            (searches, first_bundle)
        };
        let mut worn: Vec<String> = world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.gear.as_ref())
            .map(Gear::carried)
            .unwrap_or_default()
            .into_iter()
            .map(|stack| stack.item_id)
            .collect();
        worn.sort_unstable();
        worn.dedup();
        assert!(!worn.is_empty(), "the starter gear");
        let card_at = NOW + OWN_CARD_DELAY_MS;
        let (searches, bundle) = sent(&mut world, card_at);
        assert_eq!(searches.len(), worn.len(), "one per item of the first card");
        let bundle = bundle.expect("the card's bundle");
        assert!(searches.iter().all(|at| *at < bundle), "before the bundle");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        let (searches, _) = sent(&mut world, card_at + 33);
        assert!(searches.is_empty(), "no change, no search");
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let gear = player.gear.as_mut().expect("gear");
            assert!(gear.remove(&worn[0], 0, ItemReason::GmGive), "worn");
        }
        let (searches, _) = sent(&mut world, card_at + 66);
        assert_eq!(searches.len(), 1, "one removed item");
    }

    #[test]
    fn a_hit_on_the_player_sends_its_new_health_with_the_next_own_state() {
        const HIT: u32 = 10;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        let health_changes = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Vitals(vitals) => vitals
                        .slot_0
                        .map(|slot| (slot.health_amount, slot.health_change_flags)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(
            health_changes(&mut world, card_at + 33).is_empty(),
            "no change"
        );
        let max = world
            .world
            .get::<Vitals>(entity)
            .expect("vitals")
            .health
            .max();
        world.apply_hit(1, crate::mobs::mob_entity(0), HIT, 0, card_at + 34);
        let left = attack::amount_of(max - HIT);
        assert_eq!(
            health_changes(&mut world, card_at + 66),
            vec![(Some(left), Some(nw_messages::FIRST_DAMAGE_FLAGS))],
            "the first damage from full health"
        );
        world.apply_hit(1, crate::mobs::mob_entity(0), HIT, 0, card_at + 67);
        assert_eq!(
            health_changes(&mut world, card_at + 99),
            vec![(Some(attack::amount_of(max - 2 * HIT)), None)]
        );
        assert!(
            health_changes(&mut world, card_at + 132).is_empty(),
            "sent once"
        );
    }

    #[test]
    fn the_own_state_carries_back_a_new_view_once() {
        /// The own `rotation` and `lookDir` children (retail sends them back in own states).
        const ROTATION_CHILD: usize = 11;
        const LOOK_DIR_CHILD: usize = 12;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(1).expect("player");
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        world.heard_from(&connection(1));
        let own_children = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Alc(alc) => alc.slot0_children().ok(),
                    _ => None,
                })
                .flatten()
                .map(|(child, _)| child)
                .collect::<Vec<_>>()
        };
        own_children(&mut world, card_at + 33);
        let view = LookDir {
            yaw: 0.5,
            pitch: 0.1,
        };
        world.world.get_mut::<Player>(entity).expect("player").view = Some(view);
        let first = own_children(&mut world, card_at + 66);
        assert!(
            first.contains(&ROTATION_CHILD) && first.contains(&LOOK_DIR_CHILD),
            "the new view goes back: {first:?}"
        );
        let next = own_children(&mut world, card_at + 99);
        assert!(
            !next.contains(&ROTATION_CHILD) && !next.contains(&LOOK_DIR_CHILD),
            "an unchanged view is not sent again: {next:?}"
        );
    }

    #[test]
    fn an_extra_member_goes_before_the_own_position_once_per_component() {
        // Run 17, the beach: the arrival's arena state followed the own ALC as a second 2406
        // member of the card, and the client failed to read the bundle.
        let mut world = world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let arena = nw_messages::PlayerArenaState::default()
            .member()
            .expect("arena state");
        let arena_component = arena.component;
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .extra_members
            .push(arena);
        let outgoing = tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        let bundle = bundle_of(&outgoing.messages, &a).expect("the own card");
        let known = nw_messages::BundlePayload::decode_known(&bundle.payload).expect("payload");
        assert_eq!(
            (&known.stopped_at, &known.failed),
            (&None, &None),
            "every member reads"
        );
        let own_alc = known
            .members
            .iter()
            .position(|(member, _)| member.state.type_index() == ALC_TYPE_INDEX)
            .expect("the own ALC");
        let arenas: Vec<usize> = known
            .members
            .iter()
            .enumerate()
            .filter(|(_, (member, _))| member.component == arena_component)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(arenas.len(), 1, "one arena state: {arenas:?}");
        assert!(
            arenas[0] < own_alc,
            "before the own ALC: {arenas:?} {own_alc}"
        );
    }

    #[test]
    fn a_held_player_sends_no_new_view() {
        // Run 17: the inventory camera's look turned the player at once and the client closed
        // its inventory; retail kept the rotation after an open.
        /// The own `rotation` and `lookDir` children.
        const ROTATION_CHILD: usize = 11;
        const LOOK_DIR_CHILD: usize = 12;
        let mut world = world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .camera_held_until_ms = Some(NOW + ONE_SECOND_MS);
        let view = LookDir {
            yaw: 0.5,
            pitch: 0.1,
        };
        let _ = world.move_from_input(
            &a,
            &[camera_record(
                1,
                at,
                view,
                [0.0; 2],
                &standing(),
                &standing(),
            )],
            NOW,
        );
        let outgoing = tick(&mut world, NOW + 33);
        let children = alc_children(&states_of(&world, &outgoing.messages, &a, 1));
        let child = |index| children.iter().any(|(found, _)| *found == index);
        assert!(
            !child(ROTATION_CHILD) && !child(LOOK_DIR_CHILD),
            "the hold sends no look: {children:?}"
        );
    }

    #[test]
    fn a_blocked_mob_hit_sends_the_stamina_change_in_the_own_update() {
        // Live 2026-11-01: the server blocked (stamina 100 to 76), the stamina bar did not move.
        const MOB_X: f32 = CELL_M / 2.0;
        const TICK_MS: u64 = 33;
        const LONG_MS: u64 = 60_000;
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 1.5);
        let blocking = standing().with_keys(&[ClientKey::Block]);
        let mut before = standing();
        let mut counter = 0;
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        let mut now = card_at;
        let mut sent = Vec::new();
        while now < card_at + LONG_MS && sent.is_empty() {
            counter += 1;
            let block = InputRecord::of_controls(counter, &blocking, &before);
            before = blocking.clone();
            world.attack_input(&connection(1), std::slice::from_ref(&block), now);
            let messages = tick(&mut world, now).messages;
            sent = bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Stamina(stamina) => stamina.cur,
                    _ => None,
                })
                .filter(|cur| *cur < 100.0)
                .collect();
            now += TICK_MS;
        }
        assert!(!sent.is_empty(), "no stamina change went to the client");
    }

    #[test]
    fn a_death_and_a_respawn_go_to_the_own_vitals() {
        const LETHAL: u32 = 100_000;
        /// Far beyond the committed `min_respawn_ms`.
        const RESPAWN_AFTER_MS: u64 = 60_000;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        let lives = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Vitals(vitals) => {
                        let slot = vitals.slot_0?;
                        Some((slot.health_amount, slot.vitals_data?.head))
                    }
                    // The respawn cooldown, as a health of -1 and head 0xff.
                    MemberState::PlayerComponent(state) => state
                        .on_death_respawn_cooldown
                        .map(|_| (Some(-1.0), u8::MAX)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        world.apply_hit(1, crate::mobs::mob_entity(0), LETHAL, 0, card_at + 1);
        assert_eq!(
            lives(&mut world, card_at + 33),
            vec![(Some(-1.0), u8::MAX), (Some(0.0), 1)],
            "the respawn cooldown and the dead block open the death screen"
        );
        let respawn_at = card_at + RESPAWN_AFTER_MS;
        world
            .request_respawn(&connection(1), None, respawn_at)
            .expect("respawn");
        let max = world
            .world
            .get::<Vitals>(entity)
            .expect("vitals")
            .health
            .max();
        assert_eq!(
            lives(&mut world, respawn_at + 33),
            vec![(Some(attack::amount_of(max)), 0)],
            "alive again at full health"
        );
    }

    #[test]
    fn a_refused_move_holds_the_own_position_until_a_move_is_taken() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        let own_positions = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Alc(alc) => Some(
                        alc.slot0_children()
                            .expect("walk")
                            .iter()
                            .any(|(child, _)| *child == POS_REL_CHILD),
                    ),
                    _ => None,
                })
                .collect::<Vec<bool>>()
        };
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let far = Position {
            x: start.x + 1_000.0,
            ..start
        };
        assert!(world.move_to(&connection(1), far, card_at + 1).is_err());
        assert_eq!(own_positions(&mut world, card_at + 33), vec![false]);
        let near = Position {
            x: start.x + 0.5,
            ..start
        };
        assert!(world.move_to(&connection(1), near, card_at + 300).is_ok());
        assert_eq!(own_positions(&mut world, card_at + 333), vec![true]);
    }

    #[test]
    fn other_entities_wait_until_the_client_spawned() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        world
            .admit(&admit_at(2, CELL_M / 2.0 + 1.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let updates = SlotRead::of(&bundle).expect("read").updates;
        assert_eq!(updates.len(), 1, "only the own player before spawn");
        assert!(
            updates.iter().all(SlotUpdate::is_local_player),
            "other entities share the offline cache until spawn"
        );
    }

    fn tutorial_world() -> SimWorld {
        let mut tutorial = settings(MANY, MAX_PLAYERS);
        tutorial.level = TUTORIAL_LEVEL;
        world_of("tut-1", tutorial)
    }

    fn level_info_in(outgoing: &Outgoing) -> nw_messages::LevelInfoChangedMsg {
        outgoing
            .envelopes
            .iter()
            .find_map(|bytes| {
                match ServerMessage::from_envelope(&Envelope::decode(bytes).expect("envelope")) {
                    Some(Ok(ServerMessage::LevelInfoChanged(level))) => Some(level),
                    _ => None,
                }
            })
            .expect("a level message")
    }

    /// A world of `settings` whose level has one crafting station at `at`, with players 1 (beside
    /// it) and 2 (beyond the interest radius) admitted at `x`s near it.
    fn station_world(settings: WorldSettings, at: [f32; 3]) -> SimWorld {
        let station = nw_world::stations::CraftingStation {
            id: STATION_ID,
            position: at,
            components: nw_world::stations::StationSlice {
                station_type: "Camp1".to_owned(),
                buildable: Some((1, 5)),
                ..nw_world::stations::StationSlice::default()
            },
            ..nw_world::stations::CraftingStation::default()
        };
        let mut world = SimWorld::new(
            settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                stations: vec![station],
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        join(&mut world, 1, at[0] + 2.0);
        join(&mut world, 2, at[0] + RADIUS + 10.0);
        world
    }

    /// The MB campfire's GDE id.
    const STATION_ID: u64 = 0x4d80_5a8c_13e7_21ff;

    /// The station groups in the bundle of `who`: their card `GdeRef`s.
    fn station_cards(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
    ) -> Vec<Option<[u8; nw_messages::RAW_ID_LEN]>> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(world, who, &bundle_in(bytes)))
            .filter(|(number, _)| *number == crafting::STATION_ENTITY_BASE)
            .map(|(_, update)| update.card.and_then(|card| card.gde_ref))
            .collect()
    }

    #[test]
    fn a_station_group_goes_out_once_to_the_players_that_see_it() {
        let mut station_ref = [0; nw_messages::RAW_ID_LEN];
        station_ref[..8].copy_from_slice(&STATION_ID.to_le_bytes());
        let mut world = station_world(settings(MANY, MAX_PLAYERS), [CELL_M / 2.0, 10.0, 50.0]);
        let first = tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        assert_eq!(
            station_cards(&world, &first.messages, &connection(1)),
            [Some(station_ref)],
            "a player beside the station gets its card"
        );
        assert!(
            station_cards(&world, &first.messages, &connection(2)).is_empty(),
            "a player beyond the interest radius gets none"
        );
        let second = tick(&mut world, NOW + OWN_CARD_DELAY_MS + 33);
        assert!(
            station_cards(&world, &second.messages, &connection(1)).is_empty(),
            "the group goes out once while the station stays in view"
        );
    }

    #[test]
    fn the_tutorial_sends_no_station() {
        let mut tutorial = settings(MANY, MAX_PLAYERS);
        tutorial.level = TUTORIAL_LEVEL;
        let start = nw_sim_core::TUTORIAL_START;
        let mut world = station_world(tutorial, [start.x, start.y, start.z]);
        let output = tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        assert!(station_cards(&world, &output.messages, &connection(1)).is_empty());
    }

    #[test]
    fn a_tutorial_sim_logs_players_into_the_tutorial_level() {
        let mut world = tutorial_world();
        let login = world
            .admit(
                &admit_at(1, nw_sim_core::TUTORIAL_START.x, true),
                NOW,
                SERVER_TIME,
            )
            .expect("admit")
            .expect("login messages");
        let level = level_info_in(&login);
        assert_eq!(level.level, TUTORIAL_LEVEL);
        assert_eq!(level.client_context, LOGIN_CLIENT_CONTEXT);
    }

    /// The messages of `outgoing` for `who` on the message channel.
    pub(super) fn messages_for(outgoing: &[Outgoing], who: &ConnectionRef) -> Vec<ServerMessage> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == MESSAGE_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .filter_map(|bytes| {
                ServerMessage::from_envelope(&Envelope::decode(bytes).expect("envelope"))
            })
            .map(|message| message.expect("message"))
            .collect()
    }

    #[test]
    fn the_tutorial_quest_unlocks_the_intro_the_level_is_answered_and_leaving_works() {
        const INTRO_UNLOCK_BIT: u32 = 14_804;
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("tut-1"),
            test_combat(),
            Arc::new(PlayerContent {
                achievements: nw_content::achievements::AchievementIndexes::build([(
                    "FTUE_Intro2_Cinematic_Unlock".to_owned(),
                    INTRO_UNLOCK_BIT,
                )]),
                tutorial_quest: Some(encounter::tests::tree()),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        world
            .admit(
                &admit_at(1, nw_sim_core::TUTORIAL_START.x, true),
                NOW,
                SERVER_TIME,
            )
            .expect("admit");
        let card_at = NOW + OWN_CARD_DELAY_MS;
        let bundle = bundle_of(&tick(&mut world, card_at).messages, &who).expect("card");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let achievements = own.members.iter().find_map(|member| match &member.state {
            MemberState::Achievement(state) => state.bits.clone(),
            _ => None,
        });
        let Some(nw_messages::AchievementBits::Full(bits)) = achievements else {
            panic!("the whole bitset with the card: {achievements:?}");
        };
        assert_ne!(
            bits.elements[(INTRO_UNLOCK_BIT / 8) as usize] & 1 << (INTRO_UNLOCK_BIT % 8),
            0,
            "the intro is unlocked"
        );
        world.heard_from(&who);

        let again = tick(&mut world, NOW + level_flow::LEVEL_INFO_AGAIN_MS).messages;
        assert!(
            messages_for(&again, &who)
                .iter()
                .any(|message| matches!(message, ServerMessage::LevelInfoChanged(_))),
            "the level message again"
        );
        let header = nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1);
        world
            .facet_message(
                &who,
                ClientFacetMsg::AckLevelInfo {
                    header,
                    client_context: LOGIN_CLIENT_CONTEXT,
                },
                NOW,
            )
            .expect("ack");
        world
            .facet_message(
                &who,
                ClientFacetMsg::ReturnToMainWorld { header, flag: 0 },
                NOW,
            )
            .expect("leave");
        let staying = tick(&mut world, NOW + LEAVE_DELAY_MS - 1);
        assert!(staying.handoffs.is_empty(), "the last states go out first");
        let types = |output: &TickOutput| -> Vec<u64> {
            messages_for(&output.messages, &who)
                .iter()
                .map(ServerMessage::type_index)
                .collect()
        };
        assert_eq!(
            types(&staying),
            [
                nw_messages::facet::UPDATE_PHASING_TYPE_INDEX,
                nw_messages::facet::TELEPORT_WITH_LOADING_SCREEN_TYPE_INDEX,
            ],
            "the answer to the level, then the loading screen at once"
        );
        let left_at = NOW + level_flow::LEVEL_INFO_AGAIN_MS + 33;
        let output = tick(&mut world, left_at);
        let left = messages_for(&output.messages, &who);
        let [ServerMessage::UpdatePhasing(empty)] = left.as_slice() else {
            panic!("the empty phasing before the handoff: {left:?}");
        };
        assert!(empty.entries.is_empty());
        assert!(output.handoffs.is_empty(), "the phasing goes first");
        let output = tick(&mut world, left_at + PHASING_BEFORE_HANDOFF_MS);
        assert_eq!(output.handoffs.len(), 1, "a request leaves from anywhere");
        let offer = &output.handoffs[0].offer;
        assert!(offer.enter_level);
        assert_eq!(
            offer.phasing_sequence, 2,
            "the level change goes on from it"
        );
    }

    /// The sailor asset of the prefab table (mob-cards note, section 1.3).
    const SAILOR_ASSET_HEX: &str = "b7e33b294bcf57b8a476abdc3a31fae7";

    /// The mobs whose cards name `asset` in the bundles of `outgoing` for `who`.
    fn cards_of(
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        asset: nw_messages::AssetId,
    ) -> Vec<u64> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| SlotRead::of(&bundle_in(bytes)).expect("read").updates)
            .flat_map(|update| update.members)
            .filter_map(|member| match member.state {
                MemberState::GdeMetadata(card) if card.asset == Some(asset) => card.entity_number(),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_chest_gather_sends_its_own_gather_states() {
        const GATHER_LIMIT_MS: u64 = 3_000;
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("tut-1"),
            encounter::tests::sailor_combat(),
            Arc::new(PlayerContent {
                kill_types: encounter::tests::kill_types(),
                tutorial_quest: Some(encounter::tests::tree()),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        // The player stands at the chest it opens: the looted entry stays listed within the
        // loot container's 80 m (finding D11, retail newchar 2026-09-18 216.86 s to 282.33 s).
        let mut admit = admit_at(1, encounter::CHEST_AT.x, true);
        admit.position = Point::from(encounter::CHEST_AT);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let pressed_at = spawn_at + 33;
        let mut target = [0; nw_messages::wire::RAW_ID_LEN];
        target[..nw_content::ftue_entities::GDE_REF_PREFIX_LEN]
            .copy_from_slice(&encounter::CHEST_PREFIX);
        let request = InteractionRequest {
            target,
            target_entity: facet_of(&encounter::CHEST_PREFIX),
            interaction: 7,
            kind: 14,
            gatherable: None,
        };
        world.interact(&who, request, &[], pressed_at);
        // The own states of the next tick (a card refresh also carries empty ones).
        let own_states = |world: &mut SimWorld, now: u64| -> Vec<MemberState> {
            let messages = tick(world, now).messages;
            messages
                .iter()
                .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
                .flat_map(|out| &out.envelopes)
                .flat_map(|bytes| groups_in(world, &who, &bundle_in(bytes)))
                .filter(|(number, _)| *number == 1)
                .flat_map(|(_, update)| update.members)
                .map(|member| member.state)
                .collect()
        };
        let gathering = |states: &[MemberState], running: bool| {
            states.iter().any(|state| {
                matches!(state, MemberState::Gathering(gather) if gather.is_gathering == Some(running))
            })
        };
        let started = own_states(&mut world, pressed_at + 33);
        assert!(
            started.contains(&interactor_target(request.target_entity).state),
            "the accept names the chest: {started:?}"
        );
        assert!(gathering(&started, true), "and runs the gather");
        for class in [
            nw_messages::seasons::SEASONS_REWARDS_TYPE_INDEX,
            nw_messages::seasons::SEASONS_TRACKED_STATS_TYPE_INDEX,
        ] {
            assert!(
                started.iter().any(|state| state.type_index() == class),
                "the client in game gets the season states that start its quest pins"
            );
        }
        let after: Vec<MemberState> = (2..GATHER_LIMIT_MS / 33)
            .flat_map(|step| own_states(&mut world, pressed_at + 33 * step))
            .collect();
        assert!(
            gathering(&after, false),
            "the end sends the done gather state"
        );
        let looted = after.iter().find_map(|state| match state {
            MemberState::LootTracker(tracker) => tracker
                .loot
                .as_ref()?
                .elements
                .iter()
                .find(|loot| loot.bag == request.target)
                .cloned(),
            _ => None,
        });
        let looted = looted.expect("the loot tracker lists the looted chest");
        assert_eq!(
            (looted.state, looted.kind, looted.privileged),
            (2, 0, false),
            "retail: taken, point-of-interest loot, not privileged"
        );
        let entity = world.by_connection[&who];
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!(player.gathers.gathers(), 1, "one gather made");
    }

    #[test]
    fn interactions_put_the_drawn_weapon_away_and_the_inventory_facet_keeps_it() {
        use nw_messages::client_input::{EXIT_DUNGEON_KIND, GATHER_KIND, TALK_KIND};
        use nw_messages::paperdoll::slot::MAIN_HAND_OPTION_1;
        /// Retail flint (`GatheringType` None) and an iron vein (`Mining`): by hand and with a
        /// tool.
        const FLINT_CRC: u32 = 0xa417_137f;
        const VEIN: &str = "IronVeinSmall";
        const NPC: [u8; nw_messages::wire::RAW_ID_LEN] = [0x6e; nw_messages::wire::RAW_ID_LEN];
        let gatherable = |id: &str, by_hand| Gatherable {
            id: id.to_owned(),
            gather_ms: ONE_SECOND_MS,
            respawn_ms: (ONE_SECOND_MS, ONE_SECOND_MS),
            loot_table: None,
            loot_container: false,
            tradeskill: None,
            tool_required: false,
            by_hand,
            game_event: None,
            action: None,
            fragment: None,
        };
        let gatherables =
            Gatherables::build([gatherable("SingleStone", true), gatherable(VEIN, false)]);
        let vein_crc = nw_formats::objectstream::lowercase_crc32(VEIN);
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                gatherables,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let entity = world.by_connection[&who];
        let drawn = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref()?.drawn())
        };
        let draw = |world: &mut SimWorld| {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            assert!(player.gear.as_mut().expect("gear").draw_to_attack(1));
        };
        let request = |interaction, kind, gatherable| InteractionRequest {
            target: NPC,
            target_entity: interaction,
            interaction,
            kind,
            gatherable,
        };
        // A gather by hand keeps it here: the player's own `Gather` puts it away in the record
        // that asks for it, and draws it again at the end (`stow_for_interaction`).
        draw(&mut world);
        world.interact(&who, request(1, GATHER_KIND, Some(FLINT_CRC)), &[], NOW);
        assert_eq!(
            drawn(&world),
            Some(MAIN_HAND_OPTION_1),
            "the flint: no put-away of the server's own"
        );
        world.interaction_over(&who, NOW);
        // A gather with a tool keeps the weapon.
        world.interact(&who, request(2, GATHER_KIND, Some(vein_crc)), &[], NOW);
        assert_eq!(drawn(&world), Some(MAIN_HAND_OPTION_1));
        world.interaction_over(&who, NOW);
        // A revive and a trigger put it away for good.
        for (interaction, kind) in [(4, REVIVE_PLAYER_KIND), (5, TRIGGER_KIND)] {
            world.interact(&who, request(interaction, kind, None), &[], NOW);
            assert_eq!(drawn(&world), None, "kind {kind}");
            world.interaction_over(&who, NOW);
            assert_eq!(drawn(&world), None, "kind {kind} gives nothing back");
            draw(&mut world);
        }
        // The exit of a dungeon keeps it. A talk keeps it here too: the player's own
        // `CommittedInteraction` puts it away in the record that asks for the talk (`attack`
        // test `a_talk_and_a_lore_note_put_the_weapon_away_through_the_player_s_actions`).
        for (interaction, kind) in [(3, TALK_KIND), (6, EXIT_DUNGEON_KIND)] {
            world.interact(&who, request(interaction, kind, None), &[], NOW);
            assert_eq!(
                drawn(&world),
                Some(MAIN_HAND_OPTION_1),
                "kind {kind} keeps it"
            );
            world.interaction_over(&who, NOW);
        }
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        assert!(player.gear.as_mut().expect("gear").put_away(0));
        // The inventory keeps it here: the player's own `Inventory` puts it away and gives it
        // back (`abilities` test `a_block_after_the_inventory_or_a_sheathe_plays_the_shield_rows`).
        draw(&mut world);
        let loadout = |looking| ClientFacetMsg::LookingThroughLoadout {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            looking,
        };
        for looking in [true, false] {
            world
                .facet_message(&who, loadout(looking), NOW)
                .expect("loadout");
            assert_eq!(drawn(&world), Some(MAIN_HAND_OPTION_1), "looking {looking}");
        }
    }

    /// Inputs that repeat one held interaction request (game VM 2026-12-13: a crafting station
    /// held for about 2 s).
    const HELD_INPUTS: u64 = 60;
    /// The message of the play log line of an interaction press.
    const INTERACTION_PLAY_LINE: &str = "message=interaction request";

    /// The play log lines of the interaction presses of `who`: `request` held for
    /// [`HELD_INPUTS`] inputs from `pressed_at`, then, after the client stopped asking and a
    /// pause past [`INTERACTION_REPEAT_GAP_MS`], pressed again. Returns the lines after the held
    /// press and after the second press, and every line written.
    fn interaction_play_lines(
        world: &mut SimWorld,
        who: &ConnectionRef,
        request: InteractionRequest,
        pressed_at: u64,
    ) -> (usize, usize, Vec<String>) {
        let lines = Arc::new(crate::log_lines::Lines::default());
        let count = |lines: &crate::log_lines::Lines| {
            lines
                .taken()
                .iter()
                .filter(|line| line.contains(INTERACTION_PLAY_LINE))
                .count()
        };
        let (held, again) = tracing::subscriber::with_default(Arc::clone(&lines), || {
            let mut now = pressed_at;
            for _ in 0..HELD_INPUTS {
                world.interact(who, request, &[], now);
                now += crate::config::TICK_MS;
            }
            let held = count(&lines);
            world.interaction_over(who, now);
            now += INTERACTION_REPEAT_GAP_MS + crate::config::TICK_MS;
            world.interact(who, request, &[], now);
            (held, count(&lines))
        });
        (held, again, lines.taken())
    }

    #[test]
    fn a_held_open_world_interaction_writes_one_play_line_per_press() {
        let mut world = world();
        let who = connection(1);
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let request = InteractionRequest {
            target: [0x5b; nw_messages::wire::RAW_ID_LEN],
            target_entity: STATION_ID,
            interaction: 7,
            kind: CRAFTING_STATION_KIND,
            gatherable: None,
        };
        let (held, again, _) = interaction_play_lines(&mut world, &who, request, spawn_at);
        assert_eq!(held, 1, "one line for the held press, not one per input");
        assert_eq!(again, 2, "a new press after the pause gets its own line");
    }

    #[test]
    fn a_held_tutorial_chest_writes_one_play_line_per_press_and_still_opens() {
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("tut-1"),
            encounter::tests::sailor_combat(),
            Arc::new(PlayerContent {
                kill_types: encounter::tests::kill_types(),
                tutorial_quest: Some(encounter::tests::tree()),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        let mut admit = admit_at(1, encounter::CHEST_AT.x, true);
        admit.position = Point::from(encounter::CHEST_AT);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let mut target = [0; nw_messages::wire::RAW_ID_LEN];
        target[..nw_content::ftue_entities::GDE_REF_PREFIX_LEN]
            .copy_from_slice(&encounter::CHEST_PREFIX);
        let request = InteractionRequest {
            target,
            target_entity: facet_of(&encounter::CHEST_PREFIX),
            interaction: 7,
            kind: 14,
            gatherable: None,
        };
        let (held, again, lines) = interaction_play_lines(&mut world, &who, request, spawn_at);
        assert_eq!(held, 1, "one line for the held press, not one per input");
        assert_eq!(again, 2, "a new press after the pause gets its own line");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("tutorial: the chest is opened"))
                .count(),
            1,
            "the tutorial still takes the first press"
        );
    }

    #[test]
    fn an_open_world_flint_gather_fills_the_bag_and_depletes_the_node() {
        /// Retail flint: `SingleStone` (CRC-32 of its lowercase id `a417137f`), 0.25 s, back
        /// after 60 to 90 s, one `FlintT1`.
        const FLINT: &str = "SingleStone";
        const FLINT_CRC: u32 = 0xa417_137f;
        const FLINT_GATHER_MS: u64 = 250;
        const FLINT_RESPAWN_MS: (u64, u64) = (60_000, 90_000);
        const ALWAYS: i64 = 100_000;
        /// The 0.25 s gather rounded up to the 33 ms tick, plus one tick.
        const GATHER_END_MS: u64 = 297;
        const INTERACTION: u64 = 7;
        const FLINT_ENTITY: u64 = 0x5b;
        const ACCEPTED: u8 = 1;
        const BUSY: u8 = 2;
        const DEPLETED: u8 = 8;
        const HEALTHY: u8 = 4;
        const TICK_MS: u64 = 33;
        let loot = |id: &str, cells: &[(u32, &str)], and_or: Option<&str>, max_roll| LootRow {
            id: id.to_owned(),
            and_or: and_or.map(str::to_owned),
            conditions: None,
            max_roll,
            trigger_limit_on_visit: false,
            cells: cells
                .iter()
                .map(|(index, cell)| (*index, (*cell).to_owned()))
                .collect(),
            ..LootRow::default()
        };
        let gatherables = Gatherables::build([Gatherable {
            id: FLINT.to_owned(),
            gather_ms: FLINT_GATHER_MS,
            respawn_ms: FLINT_RESPAWN_MS,
            loot_table: Some(FLINT.to_owned()),
            loot_container: false,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: None,
            action: None,
            fragment: None,
        }]);
        let loot = LootTables::build(LootSource {
            rows: vec![
                loot(FLINT, &[(1, gear::tests::FLINT)], Some("AND"), None),
                loot(&format!("{FLINT}_Qty"), &[(1, "1")], None, None),
                loot(&format!("{FLINT}_Probs"), &[(1, "0")], None, Some(ALWAYS)),
            ],
            bucket_items: Vec::new(),
        });
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                gatherables,
                loot,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        gathering::tests::place_nodes(&mut world, 1, &[FLINT]);
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let request = InteractionRequest {
            target: [0x5b; nw_messages::wire::RAW_ID_LEN],
            target_entity: FLINT_ENTITY,
            interaction: INTERACTION,
            kind: nw_messages::client_input::GATHER_KIND,
            gatherable: Some(FLINT_CRC),
        };
        let answers = |messages: &[Outgoing]| -> Vec<(u8, Vec<u8>)> {
            messages_to(messages, 1)
                .into_iter()
                .filter_map(|message| match message {
                    ServerMessage::InteractionValidated(answer) => {
                        Some((answer.status, answer.name))
                    }
                    _ => None,
                })
                .collect()
        };
        let flint_in_bag = |world: &SimWorld| -> u32 {
            let entity = world.by_connection[&who];
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|item| item.item_id == gear::tests::FLINT)
                .map(|item| item.quantity)
                .sum()
        };
        let node_states = |world: &SimWorld, messages: &[Outgoing]| -> Vec<u8> {
            bundle_of(messages, &who)
                .map(|bundle| groups_in(world, &who, &bundle))
                .unwrap_or_default()
                .into_iter()
                .filter(|(number, _)| *number >= gathering::GATHERABLE_ENTITY_BASE)
                .flat_map(|(_, update)| update.members)
                .filter_map(|member| match member.state {
                    MemberState::GatherableController(state) => state.gatherable_state,
                    _ => None,
                })
                .collect()
        };

        let pressed_at = spawn_at + TICK_MS;
        world.interact(&who, request, &[], pressed_at);
        world.interact(&who, request, &[], pressed_at + TICK_MS);
        let accepted = tick(&mut world, pressed_at + TICK_MS).messages;
        assert_eq!(
            answers(&accepted),
            [(ACCEPTED, Vec::new())],
            "one accept with an empty name: a repeat starts nothing"
        );
        tick(&mut world, pressed_at + GATHER_END_MS - 1);
        assert_eq!(flint_in_bag(&world), 0, "the gather still runs");
        let ended = tick(&mut world, pressed_at + GATHER_END_MS).messages;
        assert!(
            messages_to(&ended, 1)
                .iter()
                .any(|message| matches!(message, ServerMessage::InteractionEnded(_))),
            "the end goes to the client"
        );
        assert_eq!(flint_in_bag(&world), 1, "one flint");
        let after_end = pressed_at + GATHER_END_MS + TICK_MS;
        assert_eq!(
            node_states(&world, &ended),
            [DEPLETED],
            "the node's card goes with the end"
        );
        // Inputs sent before the client took the end still hold the gather (retail: its cancel
        // came 2 to 23 ms after the 3746); they get no refusal (live run 9: 38 status-2 answers).
        world.interact(&who, request, &[], after_end);
        assert!(
            answers(&tick(&mut world, after_end).messages).is_empty(),
            "the ended gather is not refused"
        );

        world.interact(
            &who,
            InteractionRequest {
                interaction: INTERACTION + 1,
                ..request
            },
            &[],
            after_end,
        );
        let refused = tick(&mut world, after_end + TICK_MS).messages;
        assert_eq!(
            answers(&refused),
            [(BUSY, Vec::new())],
            "a depleted node is busy"
        );

        let grown_at = pressed_at + GATHER_END_MS + FLINT_RESPAWN_MS.1;
        let grown = tick(&mut world, grown_at).messages;
        assert_eq!(node_states(&world, &grown), [HEALTHY], "it grows back");
    }

    #[test]
    fn a_crate_gives_its_variants_loot_and_a_cancel_after_the_end_keeps_it() {
        use nw_content::gathering::{CrateLoot, CrateVariant};
        /// The retail start-beach armour chest (loot note): gatherable `LootLargeT1` (5 s,
        /// `FinalLootTable` `Empty`), its capital, the facet entity and name of the retail
        /// request, and its variant's table.
        const CHEST: &str = "LootLargeT1";
        const CHEST_GATHER_MS: u64 = 5_000;
        const CHEST_GUID: &str = "aabcf082-9526-2edf-760b-043d3db212c4";
        const CHEST_FACET: u64 = 0xdcb7_f4bf_a894_3c1b;
        const CHEST_TARGET: [u8; nw_messages::wire::RAW_ID_LEN] = [
            0x1b, 0x3c, 0x94, 0xa8, 0xbf, 0xf4, 0xb7, 0xdc, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        const CHEST_NAME: &[u8] = b"@LootContainer_ArmorChestBeach_DisplayName";
        const VARIANT: &str = "WeaponsChest_StarterBeach_1";
        const VARIANT_TABLE: &str = "BeachChestMB1";
        const EMPTY: &str = "Empty";
        /// The 5 s gather rounded up to the 33 ms tick, plus one tick.
        const GATHER_END_MS: u64 = 5_049;
        const INTERACTION: u64 = 11;
        const TICK_MS: u64 = 33;
        let gatherables = Gatherables::build([Gatherable {
            id: CHEST.to_owned(),
            gather_ms: CHEST_GATHER_MS,
            respawn_ms: (0, 0),
            loot_table: Some(EMPTY.to_owned()),
            loot_container: true,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: None,
            action: None,
            fragment: None,
        }]);
        let mut rows = loot_rows(VARIANT_TABLE, &[(gear::tests::POTION, "0")]);
        rows.extend(loot_rows(EMPTY, &[]));
        let crates = CrateLoot::build(
            vec![CrateVariant {
                variant_id: VARIANT.to_owned(),
                gatherable: CHEST.to_owned(),
                name: String::from_utf8(CHEST_NAME.to_vec()).expect("name"),
                table: VARIANT_TABLE.to_owned(),
            }],
            [(CHEST_GUID, VARIANT)],
            [],
        );
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                gatherables,
                loot: LootTables::build(LootSource {
                    rows,
                    bucket_items: Vec::new(),
                }),
                crates,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        gathering::tests::place_nodes(&mut world, 1, &[CHEST]);
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let potions = |world: &SimWorld| -> u32 {
            world
                .world
                .get::<Player>(world.by_connection[&who])
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|item| item.item_id == gear::tests::POTION)
                .map(|item| item.quantity)
                .sum()
        };
        let request = InteractionRequest {
            target: CHEST_TARGET,
            target_entity: CHEST_FACET,
            interaction: INTERACTION,
            kind: GATHER_KIND,
            gatherable: Some(nw_formats::objectstream::lowercase_crc32(CHEST)),
        };
        let pressed_at = spawn_at + TICK_MS;
        world.interact(&who, request, CHEST_NAME, pressed_at);
        tick(&mut world, pressed_at);
        let before = potions(&world);
        tick(&mut world, pressed_at + GATHER_END_MS);
        assert_eq!(
            potions(&world),
            before + 1,
            "the variant's table, not Empty"
        );
        let cancel = ClientFacetMsg::CancelInteraction {
            header: nw_messages::FacetHeader::of(0, 1),
            target: CHEST_TARGET,
            target_entity: CHEST_FACET,
            interaction: INTERACTION,
        };
        let cancelled_at = pressed_at + GATHER_END_MS + TICK_MS;
        world
            .facet_message(&who, cancel.clone(), cancelled_at)
            .expect("cancel");
        let interrupted = tick(&mut world, cancelled_at).messages;
        assert_eq!(
            messages_to(&interrupted, 1)
                .iter()
                .filter(|message| matches!(message, ServerMessage::GatheringInterrupted(_)))
                .count(),
            1,
            "retail answers the cancel after the end with 2724"
        );
        assert_eq!(potions(&world), before + 1, "the cancel keeps the loot");
        world
            .facet_message(&who, cancel, cancelled_at + TICK_MS)
            .expect("cancel again");
        let again = tick(&mut world, cancelled_at + TICK_MS).messages;
        assert!(
            !messages_to(&again, 1)
                .iter()
                .any(|message| matches!(message, ServerMessage::GatheringInterrupted(_))),
            "once"
        );
    }

    /// The beach quests' items (item id, class), recipes, rewards and gatherables.
    const KNIFE: &str = "1hSkinningKnifeT1";
    const WOOD: &str = "WoodT1";
    const PORK: &str = "PorkT1";
    const RATION: &str = "FoodHealthRecoveryT1";
    const MEAT_POUCH: &str = "QuestReward_MB_Meat_Pouch";
    const MYSTIC_FEET: &str = "MysticArchetypeFeet_Upgrade";
    const RATION_RECIPE: &str = "Procedural_HealthRecoveryT1";
    /// The objectives (retail rows of build 25810808, with their quest-chain cells).
    const SKINNING_KNIFE: &str = "12_skinningknife";
    const BOAR_FEAST: &str = "12_boarfeast";
    const BOAR_FEAST_MYSTIC: &str = "12_boarfeast_mystic";

    /// A world with the beach quests, their content, one boar (the test mob) at `CELL_M / 2`
    /// and player 1 (a mystic, so it has `Archetype_Theurgist`) next to it, spawned, who turned
    /// in `12_getoffbeach`.
    fn beach_world() -> SimWorld {
        use crate::objectives::{KillTypes, TaskBook};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::achievements::AchievementIndexes;
        use nw_content::crafting::{Ingredient, IngredientKind, Recipe, Recipes};
        use nw_content::rewards::{Reward, Rewards};
        const ACHIEVEMENTS: [&str; 6] = [
            "S_getoffbeach_mb",
            "S_skinningknife_mb",
            "S_boarfeast_mb",
            "Archetype_Theurgist",
            "SwapActive_01_AelstromMB_01",
            "SwapActive_01_AelstromMB_03",
        ];
        let objective = |id: &str, root: &str, requirement: &str, event: &str| ObjectiveRow {
            id: id.to_owned(),
            root: root.to_owned(),
            requirement: Some(requirement.to_owned()),
            achievement: Some(if root.starts_with("12_skinning") {
                "S_skinningknife_mb".to_owned()
            } else {
                "S_boarfeast_mb".to_owned()
            }),
            turn_in: Some("01_UrdaMB_01".to_owned()),
            success_event: Some(event.to_owned()),
            ..ObjectiveRow::default()
        };
        let quests = QuestBook::build(
            [
                objective(
                    SKINNING_KNIFE,
                    "12_skinningknife_container",
                    "S_getoffbeach_mb",
                    "01_skinningknife_success",
                ),
                objective(
                    BOAR_FEAST,
                    "12_boarfeast_container",
                    "S_skinningknife_mb && !Archetype_Theurgist",
                    "01_boarfeast_success",
                ),
                ObjectiveRow {
                    reward_item: Some(gear::tests::POTION.to_owned()),
                    reward_quantity: Some(5),
                    ..objective(
                        BOAR_FEAST_MYSTIC,
                        "12_boarfeast_container",
                        "S_skinningknife_mb && Archetype_Theurgist",
                        "01_boarfeast_success_mystic",
                    )
                },
            ],
            TaskBook::new(crate::objectives::tests::beach_rows()),
        );
        let reward = |coins, experience, item: &str| Reward {
            coins,
            experience,
            item: Some((item.to_owned(), 1)),
            whisper: None,
        };
        let item = |name: &str| Ingredient {
            kind: IngredientKind::Item(name.to_owned()),
            quantity: 1,
        };
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(CELL_M / 2.0)].into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits_with(&[
                    (WOOD, "Resource+Wood"),
                    (KNIFE, "EquippableTool+Axe+SkinningKnife"),
                    (PORK, "Consumable+RawFood"),
                    (RATION, "Consumable+Food"),
                    (MEAT_POUCH, "Resource+LootContainer"),
                    (MYSTIC_FEET, "EquippableFeet+Armor+Light"),
                ]),
                achievements: AchievementIndexes::build(
                    (100..)
                        .zip(ACHIEVEMENTS)
                        .map(|(bit, id)| (id.to_owned(), bit)),
                ),
                archetype_unlocks: vec![(
                    gear::tests::BACKSTORY.to_owned(),
                    "Archetype_Theurgist".to_owned(),
                )],
                kill_types: KillTypes::build([(TEST_MOB.to_owned(), "Boar,Hostile".to_owned())]),
                quests,
                gatherables: Gatherables::build([Gatherable {
                    id: "Boar".to_owned(),
                    gather_ms: 15_000,
                    respawn_ms: (1_260_000, 1_800_000),
                    loot_table: None,
                    loot_container: false,
                    tradeskill: Some("Skinning".to_owned()),
                    tool_required: true,
                    by_hand: false,
                    game_event: None,
                    action: None,
                    fragment: None,
                }]),
                // The T1 skinning knife's gathering efficiency range (2 to 2): retail skinned
                // the boar in 7.5 s of its 15 s.
                tools: nw_content::gathering::ToolEfficiencies::build([(
                    KNIFE.to_owned(),
                    nw_content::gathering::ToolEfficiency {
                        efficiency: (2.0, 2.0),
                        gear_score: (0, 0),
                    },
                )]),
                recipes: Recipes::build(
                    [
                        Recipe {
                            id: KNIFE.to_owned(),
                            item: KNIFE.to_owned(),
                            quantity: 1,
                            ingredients: vec![item(gear::tests::FLINT), item(WOOD)],
                            stations: vec!["camp1".to_owned()],
                        },
                        Recipe {
                            id: RATION_RECIPE.to_owned(),
                            item: RATION.to_owned(),
                            quantity: 1,
                            ingredients: vec![Ingredient {
                                kind: IngredientKind::Category("FoodIngredientT1".to_owned()),
                                quantity: 1,
                            }],
                            stations: vec!["camp1".to_owned()],
                        },
                    ],
                    [(PORK.to_owned(), "Meats,FoodIngredientT1".to_owned())],
                ),
                rewards: Rewards::build([
                    (
                        "01_skinningknife_success".to_owned(),
                        reward(225, 275, MEAT_POUCH),
                    ),
                    (
                        "01_boarfeast_success_mystic".to_owned(),
                        reward(250, 350, MYSTIC_FEET),
                    ),
                ]),
                // Urda's Campfire (its retail GDE id, the beach-quests note's `GdeRef`).
                stations: vec![nw_world::stations::CraftingStation {
                    id: 0x4d80_5a8c_13e7_21ff,
                    components: nw_world::stations::StationSlice {
                        station_type: "Camp1".to_owned(),
                        name: "@ui_watcherscampfire".to_owned(),
                        ..nw_world::stations::StationSlice::default()
                    },
                    ..nw_world::stations::CraftingStation::default()
                }],
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0 + 1.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        world.heard_from(&connection(1));
        let entity = world.by_connection[&connection(1)];
        let rules = world.achievement_rules.clone();
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .flow
            .set_achievement(&rules, "S_getoffbeach_mb");
        world
    }

    #[test]
    fn the_skinning_knife_and_boar_feast_quests_run_from_talk_to_turn_in() {
        use nw_formats::objectstream::lowercase_crc32;
        use nw_messages::FacetHeader;
        /// Retail Urda's Campfire and the talk name (beach-quests note).
        const CAMPFIRE: [u8; nw_messages::wire::RAW_ID_LEN] =
            0xff21_e713_8c5a_804d_0000_0000_0000_0000_u128.to_be_bytes();
        const NPC: [u8; nw_messages::wire::RAW_ID_LEN] = [0x27; nw_messages::wire::RAW_ID_LEN];
        const KNIFE_SLOT: u32 = 35;
        const CRAFT_MS: u64 = 1_057;
        const TICK_MS: u64 = 33;
        const SKIN_MS: u64 = 7_500;
        const LETHAL: u32 = 100_000;
        let mut world = beach_world();
        let who = connection(1);
        let entity = world.by_connection[&who];
        let mut now = NOW + OWN_CARD_DELAY_MS;
        let step = |world: &mut SimWorld, now: &mut u64, ms: u64| {
            *now += ms;
            tick(world, *now).messages
        };
        let request = |target, kind, interaction| InteractionRequest {
            target,
            target_entity: 0x1234,
            interaction,
            kind,
            gatherable: (kind == nw_messages::client_input::GATHER_KIND)
                .then(|| lowercase_crc32("Boar")),
        };
        let answers = |messages: &[Outgoing]| -> Vec<(u8, u8, Vec<u8>)> {
            messages_to(messages, 1)
                .into_iter()
                .filter_map(|message| match message {
                    ServerMessage::InteractionValidated(answer) => {
                        Some((answer.kind, answer.status, answer.name))
                    }
                    _ => None,
                })
                .collect()
        };
        let crafted = |messages: &[Outgoing]| -> Vec<(Vec<u8>, u32)> {
            messages_to(messages, 1)
                .into_iter()
                .filter_map(|message| match message {
                    ServerMessage::CraftProgress(progress) => {
                        Some((progress.recipe, progress.quantity))
                    }
                    _ => None,
                })
                .collect()
        };
        let header = FacetHeader::of(0, 1);
        let holds = |world: &SimWorld, item: &str| -> u32 {
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|stack| stack.item_id == item)
                .map(|stack| stack.quantity)
                .sum()
        };
        let has = |world: &SimWorld, achievement: &str| {
            world.world.get::<Player>(entity).is_some_and(|player| {
                player
                    .flow
                    .has_achievement(&world.achievement_rules, achievement)
            })
        };
        let wallet = |world: &SimWorld| {
            let player = world.world.get::<Player>(entity).expect("player");
            (player.coins, player.experience)
        };
        let facet = |world: &mut SimWorld, message: ClientFacetMsg, at: u64| {
            world.facet_message(&who, message, at).expect("facet");
        };
        let accept = |objective: &str| ClientFacetMsg::AcceptObjective {
            header,
            objective: lowercase_crc32(objective),
        };
        let complete = |objective: &str| ClientFacetMsg::CompleteObjective {
            header,
            objective: lowercase_crc32(objective),
        };
        let craft = |recipe: &str, items: &[&str]| ClientFacetMsg::SetCraftingDetails {
            header,
            recipe: lowercase_crc32(recipe),
            quantity: 1,
            fee: 0,
            gear_score: 0,
            perk_items: Vec::new(),
            unknown: 0,
            ingredients: items
                .iter()
                .map(|item| nw_messages::CraftIngredient {
                    kind: nw_messages::facet::INGREDIENT_ITEM,
                    quantity: 1,
                    item: lowercase_crc32(item),
                })
                .collect(),
        };

        // Aelstrom: the talk is accepted, then the quest.
        // The client repeats the request in each input; retail answers it once.
        let talk_request = request(NPC, nw_messages::client_input::TALK_KIND, 1);
        world.interact(&who, talk_request, &[], now);
        world.interact(&who, talk_request, &[], now);
        let talk = step(&mut world, &mut now, TICK_MS);
        world.interact(&who, talk_request, &[], now);
        assert_eq!(
            answers(&talk),
            [(
                nw_messages::client_input::TALK_KIND,
                1,
                b"@01_Reese".to_vec()
            )]
        );
        assert!(
            answers(&step(&mut world, &mut now, TICK_MS)).is_empty(),
            "a held talk is answered once"
        );
        facet(&mut world, accept(SKINNING_KNIFE), now);
        assert_eq!(
            world
                .quests_of_player(1)
                .first()
                .map(|quest| quest.def.id.as_str()),
            Some(SKINNING_KNIFE)
        );
        assert!(has(&world, "SwapActive_01_AelstromMB_01"), "its first task");
        let accepted = world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.quest.clone()?.take_change())
            .expect("the accept state");
        assert!(
            accepted
                .active
                .is_some_and(|active| active.elements.len() == 1),
            "the journal gets the quest as active"
        );

        // Flint and wood, then the knife at Urda's Campfire.
        world.give_loot(
            1,
            vec![(gear::tests::FLINT.to_owned(), 1), (WOOD.to_owned(), 1)],
            ItemReason::GmGive,
            now,
        );
        step(&mut world, &mut now, TICK_MS);
        let station = nw_messages::client_input::CRAFTING_STATION_KIND;
        world.interact(&who, request(CAMPFIRE, station, 2), &[], now);
        world.interact(&who, request(CAMPFIRE, station, 2), &[], now);
        let opened = step(&mut world, &mut now, TICK_MS);
        assert_eq!(
            answers(&opened),
            [(station, 1, b"@ui_watcherscampfire".to_vec())]
        );
        facet(&mut world, craft(KNIFE, &[gear::tests::FLINT, WOOD]), now);
        assert_eq!(
            holds(&world, gear::tests::FLINT),
            1,
            "the request takes nothing (retail: the bag changes with the result)"
        );
        assert_eq!(holds(&world, KNIFE), 0, "not yet made");
        let made = step(&mut world, &mut now, CRAFT_MS);
        assert_eq!(
            holds(&world, gear::tests::FLINT),
            0,
            "taken with the result"
        );
        assert_eq!(
            crafted(&made),
            [(KNIFE.as_bytes().to_vec(), 1), (Vec::new(), 0)],
            "the craft, then idle"
        );
        assert_eq!(holds(&world, KNIFE), 1);
        step(&mut world, &mut now, TICK_MS);
        assert!(
            world
                .quests_of_player(1)
                .first()
                .is_some_and(|quest| quest.run.finished()),
            "the knife ends the tasks"
        );
        assert!(world.quests.contains_key(&1), "it waits for its turn-in");
        facet(&mut world, ClientFacetMsg::CancelCrafting { header }, now);

        // The turn-in at Urda: achievement, coins, experience and the meat pouch.
        facet(&mut world, complete(BOAR_FEAST), now);
        assert!(
            world.quests.contains_key(&1),
            "another quest's turn-in does nothing"
        );
        facet(&mut world, complete(SKINNING_KNIFE), now);
        assert!(!world.quests.contains_key(&1));
        assert!(has(&world, "S_skinningknife_mb"));
        assert_eq!(wallet(&world), (225, 275));
        assert_eq!(holds(&world, MEAT_POUCH), 1);

        // The boar feast: the mystic's variant only.
        facet(&mut world, accept(BOAR_FEAST), now);
        assert!(!world.quests.contains_key(&1), "not offered to a mystic");
        facet(&mut world, accept(BOAR_FEAST_MYSTIC), now);
        assert!(world.quests.contains_key(&1));
        let boar = crate::mobs::mob_entity(0);
        world.apply_hit(boar, 1, LETHAL, 0, now);
        let corpse = raw_id_of_entity(boar);
        let gather = nw_messages::client_input::GATHER_KIND;
        world.interact(&who, request(corpse, gather, 3), &[], now);
        let refused = step(&mut world, &mut now, TICK_MS);
        assert_eq!(
            answers(&refused),
            [(gather, 2, Vec::new())],
            "no knife equipped"
        );
        let knife = world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.gear.as_ref())
            .map(Gear::carried)
            .unwrap_or_default()
            .into_iter()
            .find_map(|stack| match stack.place {
                ItemPlace::Bag(bag_slot) if stack.item_id == KNIFE => Some(u32::from(bag_slot)),
                _ => None,
            })
            .expect("the knife in the bag");
        let character = world.world.get::<Player>(entity).expect("player").character;
        facet(
            &mut world,
            ClientFacetMsg::EquipItem {
                header,
                bag_slot: knife,
                equip_slot: KNIFE_SLOT,
                quantity: 1,
                instance: gear::instance_id(character, KNIFE),
                flag: 0,
            },
            now,
        );
        // The same equip again, as a retail client sent it: the knife left the bag, so the
        // equip fails and the answer names its slot (3626).
        world.take_messages();
        facet(
            &mut world,
            ClientFacetMsg::EquipItem {
                header,
                bag_slot: knife,
                equip_slot: KNIFE_SLOT,
                quantity: 1,
                instance: gear::instance_id(character, KNIFE),
                flag: 0,
            },
            now,
        );
        assert!(
            messages_to(&world.take_messages(), 1).contains(&ServerMessage::EquipItemFail(
                nw_messages::EquipItemFailMsg {
                    header,
                    equip_slot: KNIFE_SLOT,
                }
            )),
            "a failed equip is answered"
        );
        world.interact(&who, request(corpse, gather, 4), &[], now);
        let accepted = step(&mut world, &mut now, TICK_MS);
        assert_eq!(answers(&accepted), [(gather, 1, Vec::new())]);
        step(&mut world, &mut now, SKIN_MS);
        assert_eq!(holds(&world, PORK), 1, "the quest drop");
        let shown = |world: &SimWorld| world.mobs.corpses().any(|(mob, _)| mob == boar);
        assert!(shown(&world), "a skinned corpse stays a while");
        step(
            &mut world,
            &mut now,
            nw_content::corpse_times::SKINNED_CORPSE_MS,
        );
        assert!(!shown(&world), "then it goes");

        // The Light Ration at the campfire, then the turn-in at Aelstrom.
        world.interact(&who, request(CAMPFIRE, station, 5), &[], now);
        facet(&mut world, craft(RATION_RECIPE, &[PORK]), now);
        step(&mut world, &mut now, CRAFT_MS);
        assert_eq!(holds(&world, PORK), 0, "the pork is cooked");
        assert_eq!(holds(&world, RATION), 1);
        step(&mut world, &mut now, TICK_MS);
        facet(&mut world, complete(BOAR_FEAST_MYSTIC), now);
        assert!(!world.quests.contains_key(&1));
        assert!(has(&world, "S_boarfeast_mb"));
        assert_eq!(wallet(&world), (225 + 250, 275 + 350));
        assert_eq!(holds(&world, gear::tests::POTION), 5);
        assert_eq!(holds(&world, MYSTIC_FEET), 1);
        let done = world
            .world
            .get::<Player>(entity)
            .map(|player| player.done_quests.clone())
            .unwrap_or_default();
        assert_eq!(done, [SKINNING_KNIFE, BOAR_FEAST_MYSTIC]);
    }

    #[test]
    fn the_wreck_steps_run_from_the_accept_to_the_turn_in() {
        use crate::objectives::TaskBook;
        use crate::objectives::tests::{
            MANIFEST_LORE, NODULE_EVENT, TREASURE, TREASURE_GATHERABLE, WHISPER_EVENT, WRECK_POI,
            WRECK_ROOT, wreck_rows,
        };
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::achievements::AchievementIndexes;
        use nw_content::poi_tags::PoiTags;
        use nw_content::rewards::{Reward, Rewards};
        use nw_formats::objectstream::lowercase_crc32;
        use nw_messages::FacetHeader;
        use nw_messages::client_input::GATHER_KIND;
        use nw_world::records::GatherablePoint;
        const QUEST: &str = "12_pillageship";
        const WRECK_TERRITORY: u16 = 30_129;
        /// Half the side of the wreck's square shape.
        const WRECK_HALF_M: f32 = 30.0;
        const WHISPER: &str = "01_IsabellasFirstWhisper_Isabella_01";
        const NODULE: &str = "MSQ_Grace_CorruptedNodule_1";
        const NODULE_LOOT: &str = "IO_MSQ_Grace_CorruptedNodule_1";
        /// Retail nodule A: its capital and GDE id (newchar 2026-09-18).
        const NODULE_CAPITAL: &str = "64f2702e-9c3b-a5a5-1dae-1b0d80c5666b";
        const NODULE_ID: u64 = 0x795c_6b23_1cfe_c3cb;
        /// Its variant, whose tag is its tracker entry's, and its slice's `m_aoiRadius`
        /// (`io_custom_msq_corruptednodule_a`: instanced, `m_instancedLootType` 4, 100 m).
        const NODULE_VARIANT: &str = "MSQ_Grace_CorruptedNodule_1";
        const NODULE_AOI_RADIUS_M: f32 = 100.0;
        const MANIFEST: &[u8] = b"@00_Aeternum_Title_31_01";
        const TREASURE_GATHER_MS: u64 = 1_000;
        const NODULE_RESPAWN_MS: u64 = 33_000;
        const TICK_MS: u64 = 33;
        const SWING_GAP_MS: u64 = 800;
        const X: f32 = CELL_M / 2.0 + 1.0;
        const BLUNDERBUSS: &str = "BlunderbussT2";
        const BLUNDERBUSS_STANCE: &str = "2H_Ranged,Blunderbuss";
        /// The input counters of the swing that breaks the nodule and of a swing at it broken.
        const FIRST_PRESS: u16 = 10;
        const SECOND_PRESS: u16 = 20;
        let gatherable = |id: &str, event: &str, gather_ms, respawn_ms| Gatherable {
            id: id.to_owned(),
            gather_ms,
            respawn_ms: (respawn_ms, respawn_ms),
            loot_table: None,
            loot_container: false,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: Some(event.to_owned()),
            action: None,
            fragment: None,
        };
        let gatherables = Gatherables::build([
            gatherable(
                TREASURE_GATHERABLE,
                "MSQ_Treasure_A_interact",
                TREASURE_GATHER_MS,
                0,
            ),
            Gatherable {
                loot_table: Some(NODULE_LOOT.to_owned()),
                ..gatherable(NODULE, NODULE_EVENT, 0, NODULE_RESPAWN_MS)
            },
        ]);
        // The nodule stands where the player stands.
        let nodule = GatherablePoint {
            gatherable_id: lowercase_crc32(NODULE),
            position: [X, 10.0, 50.0],
            ..GatherablePoint::default()
        };
        let capital = nw_world::records::Capital {
            id: NODULE_CAPITAL.to_owned(),
            position: nodule.position,
            variant_name: Some(NODULE_VARIANT.to_owned()),
            ..nw_world::records::Capital::default()
        };
        let interact_tags = nw_content::interact_tags::InteractTags::build(
            &HashMap::from([(
                NODULE_VARIANT.to_lowercase(),
                nw_content::interact_tags::VariantTag {
                    tag: NODULE_LOOT.to_owned(),
                    only_on_quest: true,
                },
            )]),
            [(NODULE_CAPITAL, Some(NODULE_VARIANT), &[][..])],
            [],
        );
        let instanced_gathers = nw_content::gathering::InstancedGathers::build(
            [(
                NODULE_CAPITAL,
                nw_content::gathering::InstancedObject {
                    loot_type: nw_messages::LOOT_QUEST_OBJECT,
                    aoi_radius_m: Some(NODULE_AOI_RADIUS_M),
                },
            )],
            [],
        );
        let quest_objects = QuestObjects::build(
            &[nodule],
            &gatherables,
            &nw_content::gathering::DetectionSpheres::default(),
            &crate::objectives::counted_game_events(&wreck_rows()),
            &[capital],
        );
        // The kit sword shoots as the retail blunderbuss: its stance's hit scan reaches 14 m.
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons.push((
            BLUNDERBUSS.to_owned(),
            nw_content::combat::WeaponRow {
                spread_shot: true,
                stance: nw_content::player_attacks::stance_key(BLUNDERBUSS_STANCE),
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), BLUNDERBUSS.to_owned()));
        let shooting = crate::combat::test_support::with_runner_tables(
            nw_content::combat::CombatData::build(
                source,
                &nw_content::combat::CombatRows::default(),
            )
            .expect("data")
            .with_player_attacks(crate::combat::test_support::test_player_attacks()),
        );
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            crate::config::tests::committed().combat_settings(
                Arc::new(shooting),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
            Arc::new(PlayerContent {
                kits: gear::tests::kits_with(&[(TREASURE, "Resource")]),
                achievements: AchievementIndexes::build([(MANIFEST_LORE.to_owned(), 100)]),
                quests: QuestBook::build(
                    [ObjectiveRow {
                        id: QUEST.to_owned(),
                        root: WRECK_ROOT.to_owned(),
                        turn_in: Some("01_GraceMB_02".to_owned()),
                        ..ObjectiveRow::default()
                    }],
                    TaskBook::new(wreck_rows()),
                ),
                gatherables,
                rewards: Rewards::build([(
                    WHISPER_EVENT.to_owned(),
                    Reward {
                        whisper: Some(WHISPER.to_owned()),
                        ..Reward::default()
                    },
                )]),
                poi_tags: PoiTags::build([(u32::from(WRECK_TERRITORY), WRECK_POI.to_owned())]),
                quest_objects,
                interact_tags,
                instanced_gathers,
                ..PlayerContent::default()
            }),
        );
        // The reset clock that the nodule's lock needs.
        let mut content = (*world.content).clone();
        gathering::tests::with_resets(&mut content);
        world.content = Arc::new(content);
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut admit = admit_at(1, X, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let who = connection(1);
        let entity = world.by_connection[&who];
        let mut now = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, now);
        world.heard_from(&who);
        world.start_quest(1, QUEST, now).expect("accepted");
        let mut step = |world: &mut SimWorld, ms: u64| {
            now += ms;
            (tick(world, now).messages, now)
        };
        let header = FacetHeader::of(0, 1);
        let done = |world: &SimWorld, task: &str| {
            world
                .quests_of_player(1)
                .first()
                .is_some_and(|quest| quest.run.is_done(task))
        };
        let holds = |world: &SimWorld, item: &str| -> u32 {
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|stack| stack.item_id == item)
                .map(|stack| stack.quantity)
                .sum()
        };
        let request = |kind, interaction, gatherable| InteractionRequest {
            target: [0x31; nw_messages::wire::RAW_ID_LEN],
            target_entity: 0x1234,
            interaction,
            kind,
            gatherable,
        };

        step(&mut world, TICK_MS);
        assert!(!done(&world, "GoToWreck"), "not at the wreck yet");
        // The wreck's shape comes in around the player: its body is in the wreck.
        let wreck_centre = world
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
            .expect("body");
        world.content = Arc::new(PlayerContent {
            territory_map: crate::territory_map::TerritoryMap::build(
                vec![crate::territory_map::tests::square(
                    WRECK_TERRITORY,
                    [wreck_centre.x, wreck_centre.y, wreck_centre.z],
                    WRECK_HALF_M,
                )],
                [],
            ),
            ..(*world.content).clone()
        });
        let (_, at) = step(&mut world, TICK_MS);
        assert!(done(&world, "GoToWreck"), "the body is in the wreck");

        // The manifest: the read is accepted with its title, and its lore fires the whisper. Its
        // lore point lies at the player.
        let reader_at = world
            .player_by_number(1)
            .and_then(|entity| world.world.get::<Body>(entity))
            .map(|body| body.motion.position())
            .expect("reader");
        let manifest = crate::player_content::LoreNote::of(
            "00_Aeternum_31_01",
            &String::from_utf8_lossy(MANIFEST),
            Some(MANIFEST_LORE),
        );
        world.content = Arc::new(PlayerContent {
            lore_points: crate::placed_points::PlacedPoints::of([(manifest.id, reader_at)]),
            lore_notes: crate::player_content::LoreNotes::build([manifest]),
            ..(*world.content).clone()
        });
        world.interact(&who, request(LORE_KIND, 1, None), MANIFEST, at);
        let (read, at) = step(&mut world, TICK_MS);
        let read = messages_to(&read, 1);
        assert!(
            read.iter().any(|message| matches!(message,
                ServerMessage::InteractionValidated(answer)
                    if answer.kind == LORE_KIND && answer.status == 1 && answer.name == MANIFEST)),
            "{read:?}"
        );
        assert!(done(&world, "ShipsManifest"));
        assert!(
            read.iter().any(|message| matches!(message,
                ServerMessage::StartWhisper(start) if start.whisper == lowercase_crc32(WHISPER))),
            "the whisper plays: {read:?}"
        );

        // One swing breaks the nodule; a shot breaks it again once it is back. The client
        // repeats the first press in its next input: it does not count again.
        let here = InputPosition::from_metres(X, 10.0, 50.0).expect("finite");
        let press = |counter| nw_messages::ClientInputMsg::attack(here, counter).records;
        world.swing_at_quest_objects(&who, &press(FIRST_PRESS), at);
        world.swing_at_quest_objects(&who, &press(FIRST_PRESS), at + TICK_MS);
        assert!(
            world.quests_of_player(1)[0]
                .run
                .counts_game_event(NODULE_EVENT)
        );
        assert!(!done(&world, "Nodules"), "one break so far");
        let tracked = world
            .world
            .get::<Player>(entity)
            .map(|player| {
                player
                    .loot
                    .opened_kind(&nw_messages::entity_ids::gde_ref_of(NODULE_ID))
            })
            .expect("player");
        assert_eq!(
            tracked,
            Some((nw_messages::LOOT_QUEST_OBJECT, lowercase_crc32(NODULE_LOOT))),
            "the break lists it in the loot tracker"
        );
        let names_the_nodule = world
            .world
            .get::<Player>(entity)
            .expect("player")
            .extra_members
            .iter()
            .any(|member| {
                matches!(&member.state, MemberState::Gathering(state)
                    if state.gatherable == Some(NODULE_ID) && state.status.is_none())
            });
        assert!(
            names_the_nodule,
            "retail 12-5: the break's gather state names the nodule"
        );
        let (hit, at) = step(&mut world, SWING_GAP_MS);
        let hit = messages_to(&hit, 1);
        assert!(
            hit.iter().any(|message| matches!(message,
                ServerMessage::DamageDealt(dealt) if dealt.u64_c == NODULE_ID)),
            "the swing's 2071 names the nodule: {hit:?}"
        );
        assert!(
            hit.iter().any(|message| matches!(message,
            ServerMessage::GatheringInterrupted(ended) if ended.header
                == FacetHeader {
                    target: 0x21a8_8912_921f_9348,
                    entity: NODULE_ID,
                })),
            "the retail 2724 of nodule A: {hit:?}"
        );
        world.swing_at_quest_objects(&who, &press(SECOND_PRESS), at);
        assert!(!done(&world, "Nodules"), "a broken nodule takes no hit");
        let (_, at) = step(&mut world, SWING_GAP_MS);
        world.shoot_at_quest_objects(&who, at);
        assert!(!done(&world, "Nodules"), "broken until it grows back");
        let (_, at) = step(&mut world, NODULE_RESPAWN_MS);
        world.shoot_at_quest_objects(&who, at);
        assert!(done(&world, "Nodules"));

        // The treasure: a gather of its quest object drops it.
        gathering::tests::place_nodes(&mut world, 1, &[TREASURE_GATHERABLE]);
        let crc = Some(lowercase_crc32(TREASURE_GATHERABLE));
        world.interact(&who, request(GATHER_KIND, 2, crc), &[], at);
        step(&mut world, TICK_MS);
        step(&mut world, TREASURE_GATHER_MS + TICK_MS);
        assert_eq!(holds(&world, TREASURE), 1);
        assert!(done(&world, "Treasure"));

        let (_, at) = step(&mut world, TICK_MS);
        assert!(done(&world, "LeaveTrigger"), "far from the area");
        assert!(
            !world.quests_of_player(1)[0].run.finished(),
            "still at the wreck"
        );
        let out_of_wreck = Position {
            x: wreck_centre.x + 2.0 * WRECK_HALF_M,
            ..wreck_centre
        };
        world.place_player(entity, out_of_wreck, None, Placement::Stand, at);
        let (_, at) = step(&mut world, TICK_MS);
        assert!(world.quests_of_player(1)[0].run.finished());

        // The turn-in takes the treasure back and refreshes the schedule.
        let complete = ClientFacetMsg::CompleteObjective {
            header,
            objective: lowercase_crc32(QUEST),
        };
        world.facet_message(&who, complete, at).expect("facet");
        let (turned_in, _) = step(&mut world, TICK_MS);
        assert!(!world.quests.contains_key(&1));
        assert_eq!(holds(&world, TREASURE), 0, "given back");
        assert!(
            messages_to(&turned_in, 1)
                .iter()
                .any(|message| matches!(message, ServerMessage::GameModeSchedulerRefreshed(_)))
        );
    }

    #[test]
    fn the_coins_go_out_with_the_card_and_after_a_change() {
        let mut world = beach_world();
        let entity = world.by_connection[&connection(1)];
        let coins_sent = |world: &mut SimWorld, now: u64| -> Vec<u64> {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| groups_in(world, &connection(1), &bundle))
                .unwrap_or_default()
                .into_iter()
                .filter(|(number, _)| *number == 1)
                .flat_map(|(_, update)| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Currency(state) => state.coins,
                    _ => None,
                })
                .collect()
        };
        let later = NOW + 2 * OWN_CARD_DELAY_MS;
        assert!(
            coins_sent(&mut world, later).is_empty(),
            "no change, no coins"
        );
        if let Some(mut player) = world.world.get_mut::<Player>(entity) {
            player.coins = 375;
            player.coins_changed = true;
        }
        assert_eq!(coins_sent(&mut world, later + 33), [375]);
        let player = world.world.get::<Player>(entity).expect("player");
        let body = world.world.get::<Body>(entity).expect("body");
        let vitals = world.world.get::<Vitals>(entity).expect("vitals");
        let offer = handoff_offer(
            player,
            body,
            vitals,
            later,
            None,
            PlayerQuests::default(),
            false,
        );
        assert_eq!(offer.progression.coins, 375, "a handoff carries them");
    }

    #[test]
    fn the_ship_fight_shows_its_sailors_to_their_player_and_brings_two_more() {
        let prefab = format!(
            r#"[{{"vitals_id":{},"vitals_name":null,"asset":"{SAILOR_ASSET_HEX}","sub_id":2,
                "alc_component":5,"vitals_component":9,"first_members":[],"death_members":[],
                "seen":1}}]"#,
            encounter::tests::sailor_vitals()
        );
        let prefabs = nw_content::mob_prefabs::MobPrefabs::parse(&prefab).expect("table");
        let (mob_looks, _) = crate::player_content::MobLooks::of(&prefabs);
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("tut-1"),
            encounter::tests::sailor_combat(),
            Arc::new(PlayerContent {
                mob_looks,
                kill_types: encounter::tests::kill_types(),
                tutorial_quest: Some(encounter::tests::tree()),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let asset = world
            .content
            .mob_looks
            .look(encounter::tests::sailor_vitals(), None)
            .expect("sailor look")
            .asset;
        let sailor_cards =
            |outgoing: &[Outgoing], who: &ConnectionRef| cards_of(outgoing, who, asset);
        let (owner, other) = (connection(1), connection(2));
        for number in [1, 2] {
            let mut admit = admit_at(number, TUTORIAL_START.x, true);
            admit.position = Point::from(nw_sim_core::TUTORIAL_START);
            world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        }
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&owner);
        world.heard_from(&other);
        let output = tick(&mut world, spawn_at + 33);
        assert!(
            sailor_cards(&output.messages, &owner).is_empty(),
            "the first sailor comes later, as on retail"
        );
        let card_at = NOW + encounter::FIRST_SAILOR_DELAY_MS;
        let output = tick(&mut world, card_at + 33);
        let first = sailor_cards(&output.messages, &owner);
        assert_eq!(first.len(), 1, "the owner sees its waiting sailor");
        assert!(
            sailor_cards(&output.messages, &other)
                .iter()
                .all(|sailor| !first.contains(sailor)),
            "another player does not see it"
        );
        let mut again = 0;
        for step in 2..=CARD_REFRESH_BUNDLES + 1 {
            let output = tick(&mut world, card_at + 33 * step);
            again += sailor_cards(&output.messages, &owner)
                .iter()
                .filter(|sailor| **sailor == first[0])
                .count();
        }
        assert_eq!(again, 0, "a mob with a prefab gets its card once");
        let card_at = card_at + 33 * CARD_REFRESH_BUNDLES;
        let header = nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1);
        world
            .facet_message(
                &owner,
                ClientFacetMsg::QteCompleted {
                    header,
                    sequence: 0,
                },
                card_at,
            )
            .expect("lesson done");
        let sailor = world.mobs.get_mut(first[0]).expect("sailor");
        let max = sailor.health.max();
        sailor.health.take(max);
        let mut seen = Vec::new();
        let last_step = 5 + encounter::LAST_SAILOR_DELAY_MS / 33;
        for step in 2..last_step {
            let output = tick(&mut world, card_at + 33 * step);
            seen.extend(sailor_cards(&output.messages, &owner));
        }
        seen.retain(|sailor| *sailor != first[0]);
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 2, "two more sailors come to their owner");
    }

    #[test]
    fn the_tutorial_exit_moves_a_spawned_player_into_the_open_world() {
        let mut tutorial = tutorial_world();
        assert!(
            tutorial
                .set_table(&table(&["sim-a", "sim-b"]))
                .expect("table")
                .is_empty(),
            "a tutorial sim keeps its players whatever the open-world table says"
        );
        /// The tracker version the tutorial left (live run 12: 0x26).
        const TUTORIAL_TRACKER_VERSION: u64 = 0x26;
        let mut at_exit = admit_at(1, TUTORIAL_EXIT.x, true);
        at_exit.position = Point::from(TUTORIAL_EXIT);
        at_exit.quests = PlayerQuests {
            tracker_version: TUTORIAL_TRACKER_VERSION,
            ..PlayerQuests::default()
        };
        tutorial.admit(&at_exit, NOW, SERVER_TIME).expect("admit");
        let card_at = NOW + OWN_CARD_DELAY_MS;
        assert!(
            tick(&mut tutorial, card_at).handoffs.is_empty(),
            "a player whose client has not spawned stays"
        );
        tutorial.heard_from(&connection(1));
        let handoffs = tick(&mut tutorial, card_at + 33).handoffs;
        assert_eq!(handoffs.len(), 1);
        let start = &handoffs[0];
        assert_eq!(start.target, slot("sim-b"), "the owner of the beach start");
        let offer = &start.offer;
        assert!(offer.enter_level);
        assert_eq!(
            offer.position,
            Point::from(StartBeach::MonarchsBluffs.start())
        );
        assert_eq!(offer.client_context, LOGIN_CLIENT_CONTEXT);
        assert!(offer.slots.is_empty());
        assert_eq!(
            offer.quests.tracker_version, TUTORIAL_TRACKER_VERSION,
            "the beach lists go above the tutorial's"
        );

        let mut open = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        open.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let change = open
            .take(offer, card_at, SERVER_TIME)
            .expect("take")
            .expect("level change messages");
        assert_eq!(
            open.positions()[0].moved_at_ms,
            card_at,
            "the player arrives now: newer than the tutorial's save of its admission at {NOW}"
        );
        let level = level_info_in(&change);
        assert_eq!(level.level, OPEN_WORLD_LEVEL);
        assert_eq!(level.client_context, LOGIN_CLIENT_CONTEXT + 1);
        let messages = tick(&mut open, card_at + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("the new spawn card");
        assert_eq!(
            bundle.byte_3,
            LOGIN_CLIENT_CONTEXT + 1,
            "bundles carry the new context"
        );
        assert_eq!(
            bundle.leading,
            Some(FIRST_LOGIN_BUNDLE_SEQUENCE),
            "a new level starts the bundle sequence as a login does"
        );
        assert!(
            SlotRead::of(&bundle)
                .expect("read")
                .updates
                .iter()
                .any(|update| update.is_local_player() && update.card.is_some()),
            "the player spawns again in the new level"
        );
    }

    /// Retail has two start beaches (newchar capture of 2026-09-18: `06_getoffbeach` at the
    /// Windsward beach). The exit hands a player to the beach the config names, with no beach
    /// named the players go to both, and the open world starts the quest of the beach a player
    /// arrives on.
    #[test]
    fn the_tutorial_exit_puts_a_player_on_a_start_beach_with_its_quest() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        const PLAYERS: u64 = 16;
        const ITEM: &str = "NeverHeld";
        let exits = |beach: Option<StartBeach>| {
            let mut tutorial_settings = settings(MANY, PLAYERS as u32);
            tutorial_settings.level = TUTORIAL_LEVEL;
            tutorial_settings.start_beach = beach;
            let mut tutorial = world_of("tut-1", tutorial_settings);
            tutorial
                .set_table(&table(&["sim-a", "sim-b"]))
                .expect("table");
            for number in 1..=PLAYERS {
                let mut at_exit = admit_at(number, TUTORIAL_EXIT.x, true);
                at_exit.position = Point::from(TUTORIAL_EXIT);
                tutorial.admit(&at_exit, NOW, SERVER_TIME).expect("admit");
            }
            let card_at = NOW + OWN_CARD_DELAY_MS;
            tick(&mut tutorial, card_at);
            for number in 1..=PLAYERS {
                tutorial.heard_from(&connection(number));
            }
            tick(&mut tutorial, card_at + 33).handoffs
        };
        let windsward = Point::from(StartBeach::Windsward.start());
        let named = exits(Some(StartBeach::Windsward));
        assert_eq!(named.len(), PLAYERS as usize);
        for start in &named {
            assert_eq!(start.offer.position, windsward);
            assert_eq!(
                Some(&start.target),
                owner_in(&table(&["sim-a", "sim-b"]), StartBeach::Windsward.start()).as_ref(),
                "the owner of the Windsward start"
            );
        }
        let random = exits(None);
        assert_eq!(random.len(), PLAYERS as usize);
        for beach in StartBeach::ALL {
            assert!(
                random
                    .iter()
                    .any(|start| start.offer.position == Point::from(beach.start())),
                "{beach:?}"
            );
        }

        let quest = |beach: StartBeach, root: &str| ObjectiveRow {
            id: beach.objective().to_owned(),
            root: root.to_owned(),
            ..ObjectiveRow::default()
        };
        let task = |id: &str| TaskRow {
            task_id: id.to_owned(),
            kind: "TaskHaveItems".to_owned(),
            item_name: Some(ITEM.to_owned()),
            target_qty: Some(1),
            ..TaskRow::default()
        };
        let quests = QuestBook::build(
            [
                quest(StartBeach::MonarchsBluffs, "mb_root"),
                quest(StartBeach::Windsward, "ww_root"),
            ],
            TaskBook::new(vec![task("mb_root"), task("ww_root")]),
        );
        let mut open = SimWorld::new(
            settings(MANY, PLAYERS as u32),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            named[0].target.clone(),
            test_combat(),
            Arc::new(PlayerContent {
                quests,
                ..PlayerContent::default()
            }),
        );
        open.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let offer = &named[0].offer;
        open.take(offer, NOW + OWN_CARD_DELAY_MS, SERVER_TIME)
            .expect("take");
        let running: Vec<&str> = open
            .quests_of_player(offer.entity)
            .iter()
            .map(|quest| quest.def.id.as_str())
            .collect();
        assert_eq!(running, [StartBeach::Windsward.objective()]);
    }

    #[test]
    fn a_client_message_after_the_card_ends_the_hold() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let own_updates = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .iter()
                .filter(|update| update.is_local_player())
                .count()
        };
        world.heard_from(&connection(1));
        let card_at = NOW + OWN_CARD_DELAY_MS;
        assert_eq!(own_updates(&mut world, card_at), 1, "the card");
        assert_eq!(
            own_updates(&mut world, card_at + 33),
            0,
            "a message before the card does not end the hold"
        );
        world.heard_from(&connection(1));
        for step in 2..=4 {
            assert_eq!(
                own_updates(&mut world, card_at + 33 * step),
                1,
                "the position every tick once the client spawned"
            );
        }
    }

    #[test]
    fn a_move_before_the_spawn_keeps_the_hold_and_the_card_goes_again() {
        // Live 2026-09-22 (the beach switch): the client sent movement on the new
        // connection before the level had loaded; the move ended the hold, the mob cards
        // reached a client with no level context, and the first bundle it read after the
        // load failed. A move is not the spawn: the card bundle goes again until the
        // time sync request, and no other entity goes before it.
        let mut world = world_with_spawns(vec![test_spawn(CELL_M / 2.0 + 5.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let who = connection(1);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        let first = tick(&mut world, card_at);
        let card_bundle = bundle_of(&first.messages, &who).expect("the card bundle");
        assert!(
            first
                .messages
                .iter()
                .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
                .all(|out| out.reliable),
            "the card bundle goes reliably"
        );
        let entity = world.by_connection[&who];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let point = nw_messages::ClientInputMsg::position(
            InputPosition::from_metres(at.x, at.y, at.z).expect("finite"),
        );
        let _ = world.move_from_input(&who, &point.records, card_at + 33);
        let held = tick(&mut world, card_at + 33);
        assert_eq!(held.bundle_members, 0, "a move does not end the hold");
        let resent = tick(&mut world, card_at + OWN_CARD_RESEND_MS);
        assert_eq!(
            bundle_of(&resent.messages, &who).expect("the card again"),
            card_bundle,
            "the same card bundle goes out again"
        );
        world.heard_from(&who);
        let just_spawned = tick(&mut world, card_at + OWN_CARD_RESEND_MS + 33);
        let carded_at_spawn = just_spawned
            .messages
            .iter()
            .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| SlotRead::of(&bundle_in(bytes)).expect("read").updates)
            .any(|update| !update.is_local_player() && update.card.is_some());
        assert!(
            !carded_at_spawn,
            "other entities wait after the time sync (live 2026-09-24: \
             statics 33 ms after InGame failed StateReplication 6077; \
             20 first-cards failed 4585)"
        );
        let streamed = tick(
            &mut world,
            card_at + OWN_CARD_RESEND_MS + 33 + OTHER_ENTITY_SETTLE_MS,
        );
        let carded = streamed
            .messages
            .iter()
            .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| SlotRead::of(&bundle_in(bytes)).expect("read").updates)
            .any(|update| !update.is_local_player() && update.card.is_some());
        assert!(carded, "the mob card goes after the settle");
    }

    #[test]
    fn the_own_card_names_the_login_character() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let admit = admit_at(1, CELL_M / 2.0, true);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let character_id = own.members.iter().find_map(|member| match &member.state {
            MemberState::PlayerComponent(state) => state.character_id,
            _ => None,
        });
        assert_eq!(
            character_id,
            Some(*admit.character.as_bytes()),
            "the client sees its local player only when characterId is its login character"
        );
    }

    #[test]
    fn the_own_card_carries_the_saved_faction() {
        use crate::trading_post::{Settlement, Settlements};
        use nw_messages::faction_state::FACTION_TYPE_INDEX;
        const SYNDICATE: u8 = 1;
        const TOWN_ID: u64 = 1;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        // A login in a town: its first sanctuary check goes with the card.
        Arc::make_mut(&mut world.content).settlements = Settlements::of(vec![Settlement {
            id: TOWN_ID,
            x: admit.position.x,
            y: admit.position.y,
        }]);
        admit.progression.faction.faction = SYNDICATE;
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let faction = own.members.iter().find_map(|member| match &member.state {
            MemberState::Recorded { class, body } if *class == FACTION_TYPE_INDEX => {
                Some(body.clone())
            }
            _ => None,
        });
        assert_eq!(
            faction,
            Some(vec![
                0x06, 0x41, 0x00, 0x00, 0x0f, SYNDICATE, 0x00, 0x01, 0x00
            ]),
            "retail's login body (general-other-01) with the sanctuary: the client takes the \
             faction from the card, and no change takes the card's place"
        );
    }

    #[test]
    fn a_barber_change_goes_with_the_next_own_bundle() {
        use nw_messages::appearance::{AppearanceChangeRequest, LOOK_CHANGED};
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.look = Some(SAVED_LOOK);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let entity = world.player_by_number(1).expect("player");
        // A player at the barber has spawned: only then do the own changes go each tick.
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        let mut changed = SAVED_LOOK;
        changed[2] += 1;
        world.barber_change(
            entity,
            &AppearanceChangeRequest {
                header: nw_messages::FacetHeader {
                    target: 0,
                    entity: 0,
                },
                look: PlayerLook::of_choices(changed),
            },
        );
        let grants = world.take_store_grants();
        let [grant] = &grants[..] else {
            panic!("one token use");
        };
        let held = nw_db::AccountConsumable {
            entitlement: grant.entitlement.clone(),
            amount: 0,
            purchases: 1,
            updated_at_ms: 0,
        };
        assert!(world.store_answered(grant, store_purchase::GrantAnswer::Barber(Ok(Some(held)))));
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS + 33).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let change = PlayerAppearanceState::change(
            &PlayerLook::of_choices(SAVED_LOOK),
            &PlayerLook::of_choices(changed),
            LOOK_CHANGED,
        );
        assert!(
            own.members
                .iter()
                .any(|member| member.state == MemberState::Appearance(change)),
            "the skin tone, the icon and the flag: {:?}",
            own.members
        );
    }

    #[test]
    fn the_own_client_gets_what_its_account_holds_with_the_card_and_after_a_purchase() {
        use nw_content::store::EntitlementIndexes;
        use nw_formats::objectstream::lowercase_crc32;
        use nw_protocol::store_api::{STORE_CURRENCY, StoreEntitlement, StoreMount, StoreTable};

        const EXPANSION: &str = "Ent_Xpack_RiseOfTheAngryEarth_Owner";
        const BEAR: &str = "Ent_Mount_MTX_7_bear_Ronin";
        const WOLF: &str = "Ent_Mount_MTX_1_wolf";
        const TOKEN: &str = "Ent_Barbershop_Token";
        /// The `EntitlementIndex` of each in build 25810808.
        const EXPANSION_BIT: u32 = 1_484;
        const BEAR_BIT: u32 = 2_256;
        const WOLF_BIT: u32 = 1_500;
        const MARKS: i64 = 100_000;
        const PRICE: u32 = 20_000;
        const TOKENS: i64 = 2;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let content = Arc::make_mut(&mut world.content);
        content.entitlement_indexes = EntitlementIndexes::build([
            (EXPANSION, EXPANSION_BIT),
            (BEAR, BEAR_BIT),
            (WOLF, WOLF_BIT),
        ]);
        content.store = StoreTable {
            mounts: vec![StoreMount {
                unlock: StoreEntitlement {
                    entitlement: BEAR.to_owned(),
                    name: "Ronin Bear Mount".to_owned(),
                },
                mount: "Mount_MTX_7_bear_Ronin".to_owned(),
                product: "Mount_Bear_MTX7_Ronin".to_owned(),
            }],
            tokens: Vec::new(),
            held_by_all: vec![StoreEntitlement {
                entitlement: EXPANSION.to_owned(),
                name: "Rise of the Angry Earth".to_owned(),
            }],
        };
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.entitlements = vec![WOLF.to_owned()];
        admit.balances = nw_bus::AccountBalances {
            marks: MARKS,
            consumables: BTreeMap::from([(TOKEN.to_owned(), TOKENS)]),
        };
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let entity = world.player_by_number(1).expect("player");
        let held = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .find_map(|member| match member.state {
                    MemberState::Entitlements(state) if state.received.is_some() => Some(state),
                    _ => None,
                })
        };
        tick(&mut world, NOW);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        let first = held(&mut world, card_at).expect("the state goes with the own card");
        assert_eq!(first.received, Some(true));
        assert!(
            first.owns(EXPANSION_BIT),
            "every account holds the expansion"
        );
        assert!(first.owns(WOLF_BIT), "a mount the account got before");
        assert!(!first.owns(BEAR_BIT));
        assert_eq!(
            first.balance_of(lowercase_crc32(STORE_CURRENCY)),
            Some(100_000)
        );
        assert_eq!(first.balance_of(lowercase_crc32(TOKEN)), Some(2));
        assert_eq!(
            first.balance_of(lowercase_crc32(nw_protocol::store_api::TRANSMOG_TOKEN)),
            Some(0)
        );
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        assert_eq!(held(&mut world, card_at + 33), None, "no change, no state");
        world.store_purchase(
            entity,
            nw_messages::FacetHeader {
                target: 0,
                entity: 0,
            },
            &nw_messages::store::StorePurchase {
                language: b"en-US".to_vec(),
                currency: b"USD".to_vec(),
                country: b"US".to_vec(),
                word_a: 1,
                transaction: [7; nw_messages::RAW_ID_LEN],
                offer: BEAR.as_bytes().to_vec(),
                offer_again: BEAR.as_bytes().to_vec(),
                byte_b: 0,
                product: STORE_CURRENCY.as_bytes().to_vec(),
                price: PRICE,
                byte_c: 1,
            },
        );
        let grants = world.take_store_grants();
        let [grant] = &grants[..] else {
            panic!("one grant");
        };
        assert_eq!(grant.price, PRICE, "the retail price, not a free store");
        world.store_granted(
            grant,
            Ok(nw_db::Purchase::Bought {
                held: nw_db::AccountEntitlement {
                    entitlement: BEAR.to_owned(),
                    instance: Uuid::from_u128(7),
                    granted_at_ms: 0,
                },
                wallet: nw_db::Wallet {
                    marks: MARKS - i64::from(PRICE),
                    updated_at_ms: 0,
                },
            }),
        );
        let after = held(&mut world, card_at + 66).expect("the whole state after the purchase");
        assert!(after.owns(BEAR_BIT) && after.owns(EXPANSION_BIT) && after.owns(WOLF_BIT));
        assert_eq!(
            after.balance_of(lowercase_crc32(STORE_CURRENCY)),
            Some(80_000)
        );
        let version = |state: &nw_messages::EntitlementState| {
            state.entitlements.as_ref().and_then(|set| set.version)
        };
        assert!(version(&after) > version(&first), "a newer list version");
        assert_eq!(held(&mut world, card_at + 99), None, "sent once");
    }

    #[test]
    fn the_own_card_carries_the_saved_look_and_the_health() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.look = Some(SAVED_LOOK);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let max = world.combat.data.player_base_health();
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let state_of = |class: u64| {
            own.members
                .iter()
                .find(|member| member.state.type_index() == class)
                .map(|member| member.state.clone())
        };
        assert_eq!(
            state_of(PLAYER_APPEARANCE_TYPE_INDEX),
            Some(MemberState::Appearance(PlayerAppearanceState::of(
                PlayerLook::of_choices(SAVED_LOOK)
            ))),
            "the saved look, not the default mesh"
        );
        let Some(MemberState::Vitals(vitals)) = state_of(VITALS_TYPE_INDEX) else {
            panic!("vitals");
        };
        let life = vitals
            .slot_0
            .and_then(|slot| slot.vitals_data)
            .expect("the life block (retail: every own card)");
        assert!(!life.is_dead());
        assert_eq!(
            vitals,
            VitalsState::player(max, max).with_life(life),
            "full health of the player vitals row, so the bar is not 00/00"
        );
        let Some(MemberState::PlayerComponent(player)) = state_of(PLAYER_COMPONENT_TYPE_INDEX)
        else {
            panic!("3935");
        };
        assert_eq!(
            player.character_name.as_deref(),
            Some(admit.name.as_bytes()),
            "its name (retail: the own card)"
        );
        assert_eq!(player.home_world_id, Some(*TEST_WORLD_ID.as_bytes()));
    }

    /// The states that `who` got of entity `entity` in every replication bundle of `outgoing`.
    pub(super) fn states_of(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        entity: u64,
    ) -> Vec<MemberState> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(world, who, &bundle_in(bytes)))
            .filter(|(number, _)| *number == entity)
            .flat_map(|(_, update)| update.members)
            .map(|member| member.state)
            .collect()
    }

    /// The slot-0 ALC children of the remote states among `states`.
    pub(super) fn alc_children(states: &[MemberState]) -> Vec<(usize, Vec<u8>)> {
        states
            .iter()
            .filter_map(|state| match state {
                MemberState::Alc(alc) => alc.slot0_children().ok(),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// Two players 5 m apart, both past their cards.
    fn two_players() -> SimWorld {
        let mut world = world();
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 5.0);
        tick(&mut world, NOW);
        world
    }

    /// Input record `counter` of a `device` player that presses block, with no camera.
    fn block_record(counter: u16, device: InputDevice) -> InputRecord {
        let at_rest = ClientControls::new(device);
        InputRecord::of_controls(
            counter,
            &at_rest.clone().with_keys(&[ClientKey::Block]),
            &at_rest,
        )
    }

    #[test]
    fn a_player_in_a_fight_stays_in_sight_over_nearer_players() {
        const ONE: usize = 1;
        let mut world = world_of("sim-a", settings(ONE, MAX_PLAYERS));
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 5.0);
        join(&mut world, 3, 40.0);
        let first = tick(&mut world, NOW);
        assert_eq!(
            seen_by(&world, &first.messages, &connection(1)),
            [1, 2],
            "the nearest"
        );
        for number in [1, 3] {
            let entity = world.player_by_number(number).expect("player");
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .combat
                .hit(NOW + 1, false);
        }
        // The own player's later places are offsets: only the others carry a pos10 now.
        let fight = tick(&mut world, NOW + 33);
        assert_eq!(
            seen_by(&world, &fight.messages, &connection(1)),
            [3],
            "the one it fights"
        );
    }

    #[test]
    fn another_player_sees_the_stance_facing_and_block_in_the_next_tick() {
        /// The ALC children of facing, look direction and slayer state (replication note).
        const FACING: usize = 11;
        const LOOK_DIR: usize = 12;
        const SLAYER_STATE: usize = 13;
        /// The slayer state of a move from standing still (movement study).
        const START_STATE: u8 = 0x1a;
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        let mut world = two_players();
        let (a, b) = (connection(1), connection(2));
        let input_at = NOW + 33;
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let _ = world.move_from_input(
            &a,
            &[camera_record(
                1,
                at,
                VIEW,
                [0.0; 2],
                &running(),
                &standing(),
            )],
            input_at,
        );
        world.attack_input(&a, &[block_record(1, InputDevice::Keys)], input_at);
        let outgoing = tick(&mut world, input_at);
        let seen = states_of(&world, &outgoing.messages, &b, 1);
        let alc = alc_children(&seen);
        let child = |index| {
            alc.iter()
                .find(|(c, _)| *c == index)
                .map(|(_, b)| b.clone())
        };
        assert_eq!(
            child(SLAYER_STATE),
            Some(vec![START_STATE]),
            "the start of its move"
        );
        assert_eq!(
            child(FACING),
            Some(nw_messages::alc::rotation_bytes(VIEW.yaw)),
            "the facing"
        );
        assert_eq!(
            child(LOOK_DIR),
            Some(VIEW.bytes()),
            "where it looks, with the pitch"
        );
        assert!(
            seen.iter().any(|state| matches!(
                state,
                MemberState::DamageReceiver(receiver) if receiver.is_block_active == Some(true)
            )),
            "the block: {seen:?}"
        );
    }

    /// Live 2026-11-17: a controller player turned round on its own screen and ran; the others
    /// saw it walk backwards, facing the camera.
    #[test]
    fn another_player_sees_a_pad_run_face_the_stick_and_start_forward() {
        const FACING: usize = 11;
        const SLAYER_STATE: usize = 13;
        /// The slayer state of a forward start from standing still (a back start is `1b`).
        const START_STATE: u8 = 0x1a;
        /// The left stick pulled all the way back (right, forward).
        const STICK_BACK: [f32; 2] = [0.0, -1.0];
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        let mut world = two_players();
        let (a, b) = (connection(1), connection(2));
        let input_at = NOW + 33;
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let pad = ClientControls::new(InputDevice::Pad);
        let pulled = pad.clone().with_stick(STICK_BACK);
        let record = camera_record(1, at, VIEW, [0.0; 2], &pulled, &pad);
        let _ = world.move_from_input(&a, &[record], input_at);
        let outgoing = tick(&mut world, input_at);
        let alc = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
        let child = |index| {
            alc.iter()
                .find(|(c, _)| *c == index)
                .map(|(_, b)| b.clone())
        };
        assert_eq!(
            child(SLAYER_STATE),
            Some(vec![START_STATE]),
            "a forward start"
        );
        assert_eq!(
            child(FACING),
            Some(nw_messages::alc::rotation_bytes(
                VIEW.yaw - std::f32::consts::PI
            )),
            "facing the camera's back"
        );
    }

    /// Live 2026-12-03 (`vm-try-20261203-rubber1`, record 4797): a pad's left stick read 0.008
    /// back while its right stick turned the camera, and the others saw the pad player turn
    /// round; the client's body turns only from a tilt of 0.10 (`AnyNavInput`).
    #[test]
    fn another_player_sees_no_turn_from_a_pad_stick_barely_off_its_rest() {
        const FACING: usize = 11;
        /// The left stick pushed all the way right (right, forward).
        const STICK_RIGHT: [f32; 2] = [1.0, 0.0];
        /// The stick of record 4797: right at rest, forward -0.008 (the scaled byte 127).
        const STICK_NOISE: [f32; 2] = [0.0, -0.007_812_5];
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        let mut world = two_players();
        let (a, b) = (connection(1), connection(2));
        let entity = world.by_connection[&a];
        let mut facings = Vec::new();
        let mut before = ClientControls::new(InputDevice::Pad);
        for (counter, stick) in [(1, STICK_RIGHT), (2, STICK_NOISE)] {
            let input_at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let at = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let controls = ClientControls::new(InputDevice::Pad).with_stick(stick);
            let record = camera_record(counter, at, VIEW, [0.0; 2], &controls, &before);
            before = controls;
            let _ = world.move_from_input(&a, &[record], input_at);
            let outgoing = tick(&mut world, input_at);
            let alc = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
            facings.push(
                alc.iter()
                    .find(|(child, _)| *child == FACING)
                    .map(|(_, bytes)| bytes.clone()),
            );
        }
        let right = Some(nw_messages::alc::rotation_bytes(
            VIEW.yaw - std::f32::consts::FRAC_PI_2,
        ));
        assert_eq!(facings, [right.clone(), right], "it keeps the run's facing");
    }

    /// Live 2026-11-18: a keyboard player crouched and the other player saw it about a second
    /// later. Retail (the four posture captures, 16 toggles): the state of the change's sequence
    /// carries the posture in child 43, 28 to 68 ms after the toggle (`43=40` at a crouch,
    /// `43=00` at the stand-up), and other players get it with that sequence. Live 2026-11-20:
    /// a pad's crouch press sets its own input (298), not the keys' (277), and no other player
    /// saw it; each device's press also sets `crouch_toggle_virtual` (543), as the client's
    /// crouch sets of the records below do ([`nw_messages::client_keys::CROUCH_KEYS`],
    /// [`nw_messages::client_keys::PAD_CROUCH_KEYS`]).
    #[test]
    fn another_player_sees_a_crouch_and_its_stand_up_in_the_record_of_the_toggle() {
        const POSTURE: usize = 43;
        const SEQUENCE: usize = 15;
        const CROUCH_BYTE: u8 = 0x40;
        const STAND_BYTE: u8 = 0x00;
        /// The records of each toggle: the crouch, then the stand-up after the crouch's 0.433 s
        /// hold (`Crouch+FromStand`).
        const TOGGLES: [(u16, u8); 2] = [(4, CROUCH_BYTE), (24, STAND_BYTE)];
        const LAST_RECORD: u16 = 30;
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        for (device, moving) in [
            ("keys standing", standing()),
            ("keys moving", running()),
            ("pad moving", pad_running()),
        ] {
            let mut world = two_players();
            let (a, b) = (connection(1), connection(2));
            let entity = world.by_connection[&a];
            let mut shown = Vec::new();
            let mut before = ClientControls::new(moving.device);
            for counter in 1..=LAST_RECORD {
                let input_at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
                let at = world
                    .world
                    .get::<Body>(entity)
                    .expect("body")
                    .motion
                    .position();
                let mut controls = moving.clone();
                if TOGGLES.iter().any(|(toggle, _)| *toggle == counter) {
                    controls.keys.push(ClientKey::Crouch);
                }
                let record = camera_record(counter, at, VIEW, [0.0; 2], &controls, &before);
                before = controls;
                let _ = world.move_from_input(&a, &[record], input_at);
                let outgoing = tick(&mut world, input_at);
                let alc = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
                let child = |index| alc.iter().find(|(c, _)| *c == index).map(|(_, v)| v);
                if let Some(posture) = child(POSTURE) {
                    shown.push((counter, posture[0], child(SEQUENCE).is_some()));
                }
            }
            let firsts: Vec<(u16, u8, bool)> = TOGGLES
                .iter()
                .filter_map(|(toggle, byte)| {
                    shown
                        .iter()
                        .find(|(counter, shown, _)| *counter >= *toggle && shown == byte)
                        .copied()
                })
                .collect();
            assert_eq!(
                firsts,
                TOGGLES.map(|(toggle, byte)| (toggle, byte, true)).to_vec(),
                "{device}: the posture with the change's sequence, in the record of each toggle: \
                 {shown:?}"
            );
            let echo = u16::from(replica::REMOTE_ACTION_ECHO_STATES);
            assert!(
                shown.iter().all(|(counter, _, _)| TOGGLES
                    .iter()
                    .any(|(toggle, _)| (*toggle..toggle + echo).contains(counter))),
                "{device}: {echo} states carry each change, then no more: {shown:?}"
            );
        }
    }

    /// Live 2026-11-18: other players floated after jumps and dodges. Retail other players
    /// (1,195 ledgers): child 41 clears its floor bit (`0x10`, `f3` to `e3`) in the jump and the
    /// fall and sets it at the landing, in the state of the change and 1 to 3 more; ours sent
    /// `f3` in the first state only. The client here moves its own body as the server does and
    /// shows it to its camera; a pad runs by its left stick and jumps by the same input action
    /// as the keys (`jump`, 391, in the press sets of both devices: `defaultprofile.xml` binds
    /// `jump` to the space key and the pad's `az_a`).
    #[test]
    fn another_player_sees_a_jump_leave_the_floor_and_land() {
        use nw_sim_core::{CharacterInput, Intent};
        const DATA_BITS: usize = 41;
        const AIRBORNE_BITS: u8 = 0xe3;
        const GROUNDED_BITS: u8 = 0xf3;
        const JUMP_RECORD: u16 = 4;
        const LAST_RECORD: u16 = 60;
        /// The floor of the test world, at the test players' height.
        const GROUND_M: f32 = 50.0;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let still = Intent::default();
        let keys_run = Intent::of_keys(true, false, false, false);
        let pad_run = Intent::default().with_stick(Some(STICK_FORWARD));
        for (device, moving, intent) in [
            ("keys standing", standing(), still),
            ("keys running", running(), keys_run),
            ("pad running", pad_running(), pad_run),
        ] {
            let mut world = SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                WorldIds::random(0).expect("ids"),
                Arc::new(FlatGround(GROUND_M)),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            join(&mut world, 1, 0.0);
            join(&mut world, 2, 5.0);
            tick(&mut world, NOW);
            let (a, b) = (connection(1), connection(2));
            let entity = world.by_connection[&a];
            let start = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let mut client = nw_sim_core::Character::new(start);
            let mut shown = Vec::new();
            let mut before = ClientControls::new(moving.device);
            for counter in 1..=LAST_RECORD {
                let input_at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
                let jumps = counter == JUMP_RECORD;
                client.step(
                    CharacterInput {
                        intent: Intent {
                            jump: jumps,
                            ..intent
                        },
                        yaw: VIEW.yaw,
                        dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                    },
                    &FlatGround(GROUND_M),
                    OCEAN_LEVEL_M,
                );
                let mut controls = moving.clone();
                if jumps {
                    controls.keys.push(ClientKey::Jump);
                }
                let record = camera_record(
                    counter,
                    client.position(),
                    VIEW,
                    client.velocity(),
                    &controls,
                    &before,
                );
                before = controls;
                let _ = world.move_from_input(&a, &[record], input_at);
                let outgoing = tick(&mut world, input_at);
                let alc = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
                if let Some((_, bits)) = alc.iter().find(|(child, _)| *child == DATA_BITS) {
                    shown.push((counter, bits[0]));
                }
            }
            let mut runs: Vec<(u8, usize)> = Vec::new();
            for (_, bits) in &shown {
                match runs.last_mut() {
                    Some((last, count)) if last == bits => *count += 1,
                    _ => runs.push((*bits, 1)),
                }
            }
            assert_eq!(
                runs,
                [
                    (
                        AIRBORNE_BITS,
                        usize::from(replica::REMOTE_ACTION_ECHO_STATES)
                    ),
                    (
                        GROUNDED_BITS,
                        usize::from(replica::REMOTE_ACTION_ECHO_STATES)
                    ),
                ],
                "{device}: off the floor after the jump, on it at the landing, each in three \
                 states: {shown:?}"
            );
            assert!(
                shown
                    .first()
                    .is_some_and(|(counter, _)| *counter >= JUMP_RECORD),
                "{device}: from the jump key on (a running jump lifts at once): {shown:?}"
            );
        }
    }

    /// Live 2026-12-12 (a cliff run-off, records 27778 to 27828): every own state said "on a
    /// floor" through the fall. The client took the server's `Fall` over in each record, its
    /// replay read the copied floor bit (`HeightToGround`, `FUN_142be5b80`) and started a landing
    /// in each record again: a land sound per record. Retail own states clear the bit in a fall
    /// (on in 2.2 % of them) and set it at the landing. A running jump's fall, with the keys
    /// and with a pad: its own states clear the floor bit in the fall and set it at the landing,
    /// each change in its state and [`own_floor::OWN_FLOOR_ECHO_STATES`] more.
    #[test]
    fn own_states_clear_the_floor_bit_in_a_fall_and_set_it_at_the_landing() {
        use nw_sim_core::{CharacterInput, Intent};
        const DATA_BITS: usize = 41;
        const ACTIVE_OFF_FLOOR: u8 = 0xc3;
        const JUMP_RECORD: u16 = 4;
        const LAST_RECORD: u16 = 60;
        /// The floor of the test world, at the test players' height.
        const GROUND_M: f32 = 50.0;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let keys_run = Intent::of_keys(true, false, false, false);
        let pad_run = Intent::default().with_stick(Some(STICK_FORWARD));
        for (device, moving, intent) in [
            ("keys", running(), keys_run),
            ("pad", pad_running(), pad_run),
        ] {
            let ground = Arc::new(FlatGround(GROUND_M));
            let mut world = SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                WorldIds::random(0).expect("ids"),
                ground.clone(),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            join(&mut world, 1, 0.0);
            let a = connection(1);
            let card_ms = NOW + OWN_CARD_DELAY_MS;
            tick(&mut world, card_ms);
            tick(&mut world, card_ms + u64::from(attack::INPUT_RECORD_MS));
            let reported_off = ClientFacetMsg::SetInputsThrottled {
                header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
                throttled: false,
            };
            world
                .facet_message(&a, reported_off, card_ms)
                .expect("998 00");
            let entity = world.by_connection[&a];
            let start = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let mut client = nw_sim_core::Character::new(start);
            let mut shown = Vec::new();
            let mut before = ClientControls::new(moving.device);
            for counter in 1..=LAST_RECORD {
                let input_at =
                    card_ms + u64::from(counter + 1) * u64::from(attack::INPUT_RECORD_MS);
                let jumps = counter == JUMP_RECORD;
                client.step(
                    CharacterInput {
                        intent: Intent {
                            jump: jumps,
                            ..intent
                        },
                        yaw: VIEW.yaw,
                        dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                    },
                    &*ground,
                    OCEAN_LEVEL_M,
                );
                let mut controls = moving.clone();
                if jumps {
                    controls.keys.push(ClientKey::Jump);
                }
                let record = camera_record(
                    counter,
                    client.position(),
                    VIEW,
                    client.velocity(),
                    &controls,
                    &before,
                );
                before = controls;
                let _ = world.move_from_input(&a, &[record], input_at);
                let outgoing = tick(&mut world, input_at);
                let alc = alc_children(&states_of(&world, &outgoing.messages, &a, 1));
                if let Some((_, bits)) = alc.iter().find(|(child, _)| *child == DATA_BITS) {
                    shown.push(bits[0]);
                }
            }
            let states = usize::from(own_floor::OWN_FLOOR_ECHO_STATES) + 1;
            assert_eq!(
                shown,
                [
                    vec![ACTIVE_OFF_FLOOR; states],
                    vec![nw_messages::DATA_BITS_ACTIVE; states]
                ]
                .concat(),
                "{device}: off the floor in the fall, on it at the landing"
            );
        }
    }

    /// An open world jump pad: a level area of the pad's effect (the `Jump_Pad_Detection`
    /// entity of the pad slices: `GM_JumpPad_High`, `m_removeOnExit` 1, a sphere of 1.4 m). A
    /// player that stands on it holds the effect and its jump rises as the pad's scale makes it
    /// (`JumpModType` `High`, `JumpModScalar` 0.85); a player beside it jumps as before. The
    /// keys and a pad jump by the same input action (`jump`, the space key and `az_a`).
    #[test]
    fn a_jump_on_an_open_world_jump_pad_launches_the_body_and_one_beside_it_does_not() {
        use nw_sim_core::{CharacterInput, Intent, JumpScale};
        use nw_world::collision::{Geometry, IDENTITY_AFFINE};
        use nw_world::dungeon_scripts::Detector;
        use nw_world::effect_areas::{AreaRules, EffectArea};
        const PAD_EFFECT: &str = "GM_JumpPad_High";
        const PAD_RADIUS_M: f32 = 1.4;
        const PAD_SCALAR: f64 = 0.85;
        /// The floor of the test world, at the test players' height.
        const GROUND_M: f32 = 50.0;
        /// Where the test player joins ([`admit_at`]).
        const PLAYER_X: f32 = 0.0;
        const PLAYER_Y: f32 = 10.0;
        /// How far beside the player the pad stands when the player is not on it, m.
        const BESIDE_M: f32 = 5.0;
        const JUMP_RECORD: u16 = 4;
        const LAST_RECORD: u16 = 90;
        /// The retail standing jump's peak over the floor, m ([`nw_sim_core::JUMP_SPEED_MPS`]).
        const PLAIN_PEAK_M: f32 = 1.0;
        /// The share a peak may be off its scale: the records cut the flight.
        const SCALE_TOLERANCE: f32 = 0.05;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let pad_row: nw_content::generated::StatusEffectData =
            serde_json::from_value(serde_json::json!({
                "status_id": PAD_EFFECT,
                "base_duration": 60.0,
                "stack_max": 1,
                "effect_categories": "JumpPads",
                "jump_mod_type": "High",
                "jump_mod_scalar": PAD_SCALAR,
            }))
            .expect("the jump pad's effect row");
        let pad = nw_sim_core::JumpScale::of(nw_content::status_effects::JumpModifier {
            kind: nw_content::status_effects::JumpKind::High,
            scalar: PAD_SCALAR,
        });
        /// The movement check's saved seconds of the committed config (`burst_seconds` 8): a
        /// pad's rise spends the climb budget, more than the test worlds' 1 s holds.
        const CONFIG_BURST_SECONDS: f32 = 8.0;
        let peak_over_floor = |controls: &ClientControls, on_pad: bool| -> f32 {
            let mut world_settings = settings(MANY, MAX_PLAYERS);
            world_settings.limits = MoveLimits::new(
                SPEED_MPS,
                0.0,
                CONFIG_BURST_SECONDS,
                GROUND_TOLERANCE_M,
                MAX_ABOVE_GROUND_M,
            )
            .expect("limits");
            let mut world = SimWorld::new(
                world_settings,
                WorldIds::random(0).expect("ids"),
                Arc::new(FlatGround(GROUND_M)),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            let content = Arc::make_mut(&mut world.content);
            content.status_effects =
                nw_content::status_effects::StatusEffectRules::from_tables(&nw_content::Tables {
                    status_effect_data: vec![nw_content::table::Table {
                        source_path: String::new(),
                        unique_id: String::new(),
                        rows: vec![pad_row.clone()],
                    }],
                    ..nw_content::Tables::default()
                });
            let mut place = IDENTITY_AFFINE;
            place[0][3] = PLAYER_X + if on_pad { 0.0 } else { BESIDE_M };
            place[1][3] = PLAYER_Y;
            place[2][3] = GROUND_M;
            content.effect_areas.levels.insert(
                String::new(),
                vec![EffectArea {
                    effects: vec![PAD_EFFECT.to_owned()],
                    removes: Vec::new(),
                    volume: Detector {
                        shape: Geometry::Sphere {
                            radius: PAD_RADIUS_M,
                        },
                        place,
                    },
                    rules: AreaRules {
                        remove_on_exit: true,
                        ..AreaRules::default()
                    },
                }],
            );
            join(&mut world, 1, PLAYER_X);
            tick(&mut world, NOW);
            let a = connection(1);
            let entity = world.by_connection[&a];
            let holds = world
                .world
                .get::<Player>(entity)
                .expect("player")
                .status_effects
                .applications(nw_formats::objectstream::lowercase_crc32(PAD_EFFECT))
                .is_some();
            assert_eq!(holds, on_pad, "the pad's area gives its effect");
            let start = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let mut client = nw_sim_core::Character::new(start);
            client.set_jump_pad(on_pad.then_some(pad));
            let mut before = ClientControls::new(controls.device);
            let mut peak = start.z;
            for counter in 1..=LAST_RECORD {
                let input_at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
                let jumps = counter == JUMP_RECORD;
                client.step(
                    CharacterInput {
                        intent: Intent {
                            jump: jumps,
                            ..Intent::default()
                        },
                        yaw: VIEW.yaw,
                        dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                    },
                    &FlatGround(GROUND_M),
                    OCEAN_LEVEL_M,
                );
                let mut record_controls = controls.clone();
                if jumps {
                    record_controls.keys.push(ClientKey::Jump);
                }
                let record = camera_record(
                    counter,
                    client.position(),
                    VIEW,
                    client.velocity(),
                    &record_controls,
                    &before,
                );
                before = record_controls;
                let _ = world.move_from_input(&a, &[record], input_at);
                tick(&mut world, input_at);
                let at = world
                    .world
                    .get::<Player>(entity)
                    .expect("player")
                    .tracked
                    .position();
                peak = peak.max(at.z);
            }
            peak - GROUND_M
        };
        for controls in [standing(), ClientControls::new(InputDevice::Pad)] {
            let device = controls.device;
            let beside = peak_over_floor(&controls, false);
            assert!(
                (beside / PLAIN_PEAK_M - 1.0).abs() < SCALE_TOLERANCE,
                "{device:?}: beside the pad a plain jump: {beside} m"
            );
            let on = peak_over_floor(&controls, true);
            let JumpScale { up, .. } = pad;
            assert!(
                (on / (beside * up) - 1.0).abs() < SCALE_TOLERANCE,
                "{device:?}: on the pad {on} m against {beside} m times {up}"
            );
        }
    }

    /// A run off a ledge falls to the ground below, with the keys and with a pad (fall helper
    /// 2026-12-12: the body flipped `Fall` and `Sprint_Start` at the edge in each record).
    #[test]
    fn a_run_off_a_ledge_falls_to_the_ground_below() {
        use nw_sim_core::{CharacterInput, Intent};
        const LAST_RECORD: u16 = 120;
        /// The ledge top: the test players' height.
        const TOP_M: f32 = 50.0;
        /// The ground under the ledge.
        const BOTTOM_M: f32 = 40.0;
        /// How far north of the spawn the ledge ends.
        const EDGE_M: f32 = 1.5;
        /// The spawn's distance from the test cell's west border: a fall step west of it is out
        /// of the cell.
        const SPAWN_X: f32 = 5.0;
        /// How near the low ground the body lands.
        const LANDED_M: f32 = 0.1;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        /// The ledge: its top south of `edge_y`, the low ground north of it.
        struct Ledge {
            edge_y: f32,
        }
        impl Ground for Ledge {
            fn height_at(&self, _x: f32, y: f32) -> Option<f32> {
                Some(if y <= self.edge_y { TOP_M } else { BOTTOM_M })
            }
        }
        let keys_run = Intent::of_keys(true, false, false, false);
        let pad_run = Intent::default().with_stick(Some(STICK_FORWARD));
        for (device, moving, intent) in [
            ("keys", running(), keys_run),
            ("pad", pad_running(), pad_run),
        ] {
            let spawn = admit_at(1, SPAWN_X, true);
            let ledge = Arc::new(Ledge {
                edge_y: spawn.position.y + EDGE_M,
            });
            let mut world = SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                WorldIds::random(0).expect("ids"),
                ledge.clone(),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            join(&mut world, 1, SPAWN_X);
            let a = connection(1);
            let entity = world.by_connection[&a];
            let start = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let mut client = nw_sim_core::Character::new(start);
            let mut before = ClientControls::new(moving.device);
            for counter in 1..=LAST_RECORD {
                let input_at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
                client.step(
                    CharacterInput {
                        intent,
                        yaw: VIEW.yaw,
                        dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                    },
                    &*ledge,
                    OCEAN_LEVEL_M,
                );
                let record = camera_record(
                    counter,
                    client.position(),
                    VIEW,
                    client.velocity(),
                    &moving,
                    &before,
                );
                before = moving.clone();
                let _ = world.move_from_input(&a, &[record], input_at);
                tick(&mut world, input_at);
            }
            let landed_z = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position()
                .z;
            assert!(
                (landed_z - BOTTOM_M).abs() < LANDED_M,
                "{device}: the body fell to the low ground: {landed_z}"
            );
        }
    }

    /// A falling body the server keeps at its last good place (a refused move) falls on from
    /// there at its fall's speed, with the keys and with a pad: stood on a floor, its fall ended
    /// and began again from rest in each refused record (fall helper 2026-12-12).
    #[test]
    fn a_falling_body_the_server_keeps_back_falls_on_at_its_speed() {
        /// How high over the test ground the body drops in.
        const DROP_M: f32 = 30.0;
        const FALL_RECORDS: u16 = 10;
        /// A fall 0.3 s old steps far more in a record than a fall from rest.
        const KEPT_SPEED_RATIO: f32 = 5.0;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        /// The floor: the test players' height.
        const FLOOR_M: f32 = 50.0;
        struct Floor;
        impl Ground for Floor {
            fn height_at(&self, _x: f32, _y: f32) -> Option<f32> {
                Some(FLOOR_M)
            }
        }
        for at_rest in [standing(), ClientControls::new(InputDevice::Pad)] {
            let device = at_rest.device;
            let mut world = SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                WorldIds::random(0).expect("ids"),
                Arc::new(Floor),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            let a = connection(1);
            join(&mut world, 1, CELL_M / 2.0);
            let entity = world.by_connection[&a];
            let ground = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let high = Position {
                z: ground.z + DROP_M,
                ..ground
            };
            world.place_player(entity, high, None, Placement::Drop, NOW);
            let tracked_at = |world: &SimWorld| {
                world
                    .world
                    .get::<Player>(entity)
                    .expect("player")
                    .tracked
                    .position()
            };
            // One record at rest; how far the body fell in it, m.
            let fall_step = |world: &mut SimWorld, counter: u16| -> f32 {
                let before = tracked_at(world);
                let input_at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
                let record = camera_record(counter, before, VIEW, [0.0; 2], &at_rest, &at_rest);
                let _ = world.move_from_input(&a, &[record], input_at);
                before.z - tracked_at(world).z
            };
            let from_rest_m = fall_step(&mut world, 1);
            let mut last_good = tracked_at(&world);
            for counter in 2..FALL_RECORDS {
                last_good = tracked_at(&world);
                fall_step(&mut world, counter);
            }
            // The server refused the last step: its body is at the place before it.
            let limits = world.settings.limits;
            world.world.get_mut::<Body>(entity).expect("body").motion =
                Motion::new(last_good, NOW, &limits);
            fall_step(&mut world, FALL_RECORDS);
            // How far it fell in the record from the kept place, m.
            let kept_m = last_good.z - tracked_at(&world).z;
            let player = world.world.get::<Player>(entity).expect("player");
            assert!(player.tracked.is_lifted(), "{device:?}: it still falls");
            assert!(
                kept_m > from_rest_m * KEPT_SPEED_RATIO,
                "{device:?}: it falls on at its speed: {kept_m} m, from rest {from_rest_m} m"
            );
        }
    }

    /// Player 1 of `world` sends input record `counter` at `input_at`, between two ticks.
    fn input_between_ticks(world: &mut SimWorld, counter: u16, input_at: u64) {
        const VIEW: LookDir = LookDir {
            yaw: 0.5,
            pitch: 0.2,
        };
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let record = camera_record(counter, at, VIEW, [0.0; 2], &standing(), &standing());
        let _ = world.move_from_input(&a, &[record], input_at);
    }

    /// The low byte of the state numbers of player 1 that `who` got among `outgoing`.
    fn remote_ids(world: &SimWorld, outgoing: &[Outgoing], who: &ConnectionRef) -> Vec<u8> {
        /// The ALC child of the low byte of the state number.
        const ID_REL: usize = 0;
        alc_children(&states_of(world, outgoing, who, 1))
            .into_iter()
            .filter(|(child, _)| *child == ID_REL)
            .map(|(_, bytes)| bytes[0])
            .collect()
    }

    /// The entity of every group that `who` got among `outgoing`.
    fn entities_in_groups(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
    ) -> Vec<u64> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(world, who, &bundle_in(bytes)))
            .map(|(number, _)| number)
            .collect()
    }

    /// Retail sent another player's states on a 16 ms beat, a new one per 30 Hz tick and each
    /// again 16 ms later whether or not its player sent new input (2026-11-18 timing study,
    /// 2026-12-07 capture read). Ours made a new state at the half tick when new input came, and
    /// sent nothing for a player without new input. The player's own state goes again too, the
    /// same bytes (10 retail ledgers, fix plan 2026-12-10 step 1).
    #[test]
    fn the_half_tick_sends_the_ticks_player_state_again_and_makes_no_new_one() {
        const COUNTER: u16 = 40;
        const HALF_TICK_MS: u64 = 16;
        let mut world = two_players();
        let first = tick(&mut world, NOW + 33);
        input_between_ticks(&mut world, COUNTER, NOW + 40);
        let half = world.states_now(NOW + 49).expect("states");
        let [_, low] = own_state_counter(TEST_OWN_STATE_LEAD, COUNTER).to_be_bytes();
        let before_input = remote_ids(&world, &half, &connection(2));
        assert_eq!(before_input.len(), 1, "the copy of the tick's state");
        assert_ne!(before_input, vec![low], "no new state at the half tick");
        let own_alc = |states: Vec<MemberState>| -> Vec<Vec<(usize, Vec<u8>)>> {
            states
                .iter()
                .filter(|state| matches!(state, MemberState::Alc(_)))
                .map(|state| alc_children(std::slice::from_ref(state)))
                .collect()
        };
        let tick_own = own_alc(states_of(&world, &first.messages, &connection(1), 1));
        assert_eq!(tick_own.len(), 1, "one own state at the tick");
        assert_eq!(
            own_alc(states_of(&world, &half, &connection(1), 1)),
            tick_own,
            "the own state of the tick again, the same children and bytes"
        );
        let next = tick(&mut world, NOW + 66);
        let own: Vec<u8> = alc_children(&states_of(&world, &next.messages, &connection(1), 1))
            .into_iter()
            .filter(|(child, _)| *child == 0)
            .map(|(_, bytes)| bytes[0])
            .collect();
        assert_eq!(own, vec![low], "the own state's number");
        assert_eq!(
            remote_ids(&world, &next.messages, &connection(2)),
            vec![low],
            "the tick makes the new state"
        );
        let copy = world.states_now(NOW + 66 + HALF_TICK_MS).expect("states");
        assert_eq!(
            remote_ids(&world, &copy, &connection(2)),
            vec![low],
            "the half tick sends it again without new input"
        );
        assert!(
            world
                .states_now(NOW + 66 + HALF_TICK_MS + 1)
                .expect("states")
                .is_empty(),
            "one copy a tick"
        );
    }

    /// Each state number carries the place of its own record to the players who see it, with
    /// keys and with a pad. Live 2026-11-21 (two moving players, 04:26:36.97 to 37.03): record
    /// 1453 came, the half tick sent its number with place A; record 1454 came before the tick,
    /// and the tick sent the same number with place B, in 24 % and 35 % of the moving states
    /// (retail, `retail-2026-11-19-towns-duels`: 2 of 57,297 moving numbers). The viewer's
    /// client took B for the old stamp, and the other player ran in a saw-tooth. Now the tick
    /// makes the state and the half tick copies it: a record that comes in between changes
    /// neither.
    #[test]
    fn a_states_copy_keeps_its_place_when_the_next_record_comes_before_the_half_tick() {
        use nw_sim_core::{CharacterInput, Intent};
        /// The floor of the test world, at the test players' height.
        const GROUND_M: f32 = 50.0;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        /// Records run before the checked pair, so the body runs at full speed.
        const RUN_UP_RECORDS: u16 = 20;
        /// Milliseconds from the tick's record to the next one, both before the half tick.
        const NEXT_RECORD_MS: u64 = 12;
        /// Milliseconds from the tick to the half tick.
        const HALF_TICK_MS: u64 = 16;
        let keys_run = Intent::of_keys(true, false, false, false);
        let pad_run = Intent::default().with_stick(Some(STICK_FORWARD));
        for (device, moving, intent) in [
            ("keys", running(), keys_run),
            ("pad", pad_running(), pad_run),
        ] {
            let mut world = SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                WorldIds::random(0).expect("ids"),
                Arc::new(FlatGround(GROUND_M)),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            join(&mut world, 1, 0.0);
            join(&mut world, 2, 5.0);
            tick(&mut world, NOW);
            let (a, b) = (connection(1), connection(2));
            let entity = world.by_connection[&a];
            let start = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let mut client = nw_sim_core::Character::new(start);
            let mut before = ClientControls::new(moving.device);
            let mut send = |world: &mut SimWorld, counter: u16, input_at: u64| {
                client.step(
                    CharacterInput {
                        intent,
                        yaw: VIEW.yaw,
                        dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                    },
                    &FlatGround(GROUND_M),
                    OCEAN_LEVEL_M,
                );
                let record = camera_record(
                    counter,
                    client.position(),
                    VIEW,
                    client.velocity(),
                    &moving,
                    &before,
                );
                before = moving.clone();
                let _ = world.move_from_input(&a, &[record], input_at);
            };
            let record_ms = u64::from(attack::INPUT_RECORD_MS);
            for counter in 1..=RUN_UP_RECORDS {
                let input_at = NOW + u64::from(counter) * record_ms;
                send(&mut world, counter, input_at);
                tick(&mut world, input_at);
            }
            // The place a state of player 1 carries: its group's `pos10` (when sent) and its
            // `worldPosRel` offset from it.
            let places = |world: &SimWorld, outgoing: &[Outgoing]| {
                outgoing
                    .iter()
                    .filter(|out| out.connection == b && out.channel == REPLICATION_CHANNEL)
                    .flat_map(|out| &out.envelopes)
                    .flat_map(|bytes| groups_in(world, &b, &bundle_in(bytes)))
                    .filter(|(number, _)| *number == 1)
                    .map(|(_, update)| {
                        let offset = alc_children(
                            &update
                                .members
                                .iter()
                                .map(|member| member.state.clone())
                                .collect::<Vec<_>>(),
                        )
                        .into_iter()
                        .find(|(child, _)| *child == nw_messages::alc::POS_REL_CHILD)
                        .map(|(_, bytes)| bytes);
                        (update.position.map(|at| (at.x, at.y)), offset)
                    })
                    .collect::<Vec<_>>()
            };
            let tick_at = NOW + u64::from(RUN_UP_RECORDS + 1) * record_ms;
            send(&mut world, RUN_UP_RECORDS + 1, tick_at);
            let ticked = tick(&mut world, tick_at).messages;
            let tick_places = places(&world, &ticked);
            assert!(
                tick_places.len() == 1 && tick_places[0].1.is_some(),
                "{device}: the tick's state and its place: {tick_places:?}"
            );
            send(&mut world, RUN_UP_RECORDS + 2, tick_at + NEXT_RECORD_MS);
            let half = world.states_now(tick_at + HALF_TICK_MS).expect("states");
            assert_eq!(
                remote_ids(&world, &half, &b),
                remote_ids(&world, &ticked, &b),
                "{device}: the half tick sends the tick's number again"
            );
            let seq_rel = |world: &SimWorld, outgoing: &[Outgoing]| {
                alc_children(&states_of(world, outgoing, &b, 1))
                    .into_iter()
                    .find(|(child, _)| *child == 2)
                    .map(|(_, bytes)| bytes)
            };
            assert_eq!(
                places(&world, &half),
                tick_places,
                "{device}: the copy keeps its record's place"
            );
            assert_eq!(
                seq_rel(&world, &half),
                seq_rel(&world, &ticked),
                "{device}: the copy keeps its record's sequence time too (no torn state)"
            );
        }
    }

    /// A mob with no timeline has no state to copy: the half tick does no mob work for it. The
    /// players' copies go out, each to its own player too (retail owner stream, 2026-12-10).
    #[test]
    fn at_the_half_tick_a_mob_without_a_timeline_sends_nothing() {
        const MOB_X: f32 = CELL_M / 2.0;
        const COUNTER: u16 = 42;
        const INPUT_AT: u64 = NOW + 40;
        let mob = crate::mobs::mob_entity(0);
        let b = connection(2);
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 2.0);
        join(&mut world, 2, MOB_X + 4.0);
        tick(&mut world, NOW);
        let ticked = tick(&mut world, NOW + 33);
        assert!(
            entities_in_groups(&world, &ticked.messages, &b).contains(&mob),
            "the tick sends the mob"
        );
        input_between_ticks(&mut world, COUNTER, INPUT_AT);
        let half = world.states_now(INPUT_AT).expect("states");
        let mut seen = entities_in_groups(&world, &half, &b);
        seen.sort_unstable();
        assert_eq!(
            seen,
            [1, 2],
            "the two players' state copies alone (its own copy too)"
        );
        assert!(
            !entities_in_groups(&world, &half, &connection(1)).contains(&mob),
            "no mob state"
        );
    }

    /// Retail sends each mob state again on the next 16 ms beats, with the same bytes (2026-12-07:
    /// about 70 % of 330,682 mob arrivals; [`mob_copies`]): the half tick after a mob's new
    /// state sends that state again to its viewer, and a half tick with no copy left sends none.
    #[test]
    fn the_half_tick_sends_the_mobs_newest_state_again() {
        const TICKS: u64 = 30;
        const HALF_TICK_MS: u64 = 16;
        let x = CELL_M / 2.0;
        let at = nw_messages::InputPosition::from_metres(x, 0.0, 0.0).expect("place");
        let first = nw_messages::AlcState::spawn(
            nw_messages::CardPlace { anchor: None, at },
            nw_messages::AlcStamp {
                id: 1,
                anchor_us: 0,
                offset_ms: 0,
            },
        )
        .expect("spawn");
        let mut writer = nw_messages::Writer::new();
        first.write(&mut writer);
        let body: String = writer
            .finish()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let prefab = format!(
            r#"[{{"vitals_id":{},"vitals_name":null,"asset":"{SAILOR_ASSET_HEX}","sub_id":2,
                "alc_component":5,"vitals_component":9,
                "first_members":[{{"component":5,"class":{},"body":"{body}"}}],
                "death_members":[],"seen":1}}]"#,
            nw_formats::objectstream::lowercase_crc32(TEST_MOB),
            nw_messages::ALC_TYPE_INDEX
        );
        let prefabs = nw_content::mob_prefabs::MobPrefabs::parse(&prefab).expect("table");
        let (mob_looks, _) = crate::player_content::MobLooks::of(&prefabs);
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(x)].into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                mob_looks,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        let viewer = connection(1);
        let mob = crate::mobs::mob_entity(0);
        let states_of =
            |world: &SimWorld, outgoing: &[Outgoing]| -> Vec<nw_messages::MemberState> {
                outgoing
                    .iter()
                    .filter(|out| out.connection == viewer && out.channel == REPLICATION_CHANNEL)
                    .flat_map(|out| &out.envelopes)
                    .flat_map(|bytes| groups_in(world, &viewer, &bundle_in(bytes)))
                    .filter(|(number, _)| *number == mob)
                    .flat_map(|(_, update)| update.members)
                    .map(|member| member.state)
                    .filter(|state| matches!(state, nw_messages::MemberState::Alc(_)))
                    .collect()
            };
        tick(&mut world, NOW);
        let mut copied = 0;
        let mut quiet = 0;
        for step in 1..TICKS {
            let now = NOW + 33 * step;
            let ticked = tick(&mut world, now);
            let sent = states_of(&world, &ticked.messages);
            let half = world.states_now(now + HALF_TICK_MS).expect("states");
            let again = states_of(&world, &half);
            if sent.is_empty() && again.is_empty() {
                quiet += 1;
            }
            // A card carries the mob's first state, not the step that its copies repeat.
            let carded = classes_of(&world, &ticked.messages, &viewer, mob)
                .contains(&GDE_METADATA_TYPE_INDEX);
            if let (false, [state]) = (carded, sent.as_slice()) {
                assert_eq!(
                    again,
                    std::slice::from_ref(state),
                    "tick {step}: the same state again"
                );
                copied += 1;
            }
        }
        assert!(copied > 1, "the mob sent new states: {copied}");
        assert!(quiet > 0, "an idle mob's copies end before its next state");
    }

    /// In a crowd the tick sends at most [`replica::REMOTE_GROUPS_PER_TICK`] remote states
    /// without a change, and the half tick copies the same ones: no more and no others.
    #[test]
    fn the_half_tick_copies_the_remote_states_the_tick_sent_in_a_crowd() {
        const CROWD: u64 = 40;
        const HALF_TICK_MS: u64 = 16;
        let mut world = world_of("sim-a", settings(MANY, CROWD as u32));
        for number in 1..=CROWD {
            #[allow(clippy::cast_precision_loss, reason = "a small crowd")]
            join(&mut world, number, number as f32 * 0.2);
        }
        tick(&mut world, NOW);
        tick(&mut world, NOW + 33);
        let viewer = connection(1);
        let others_of = |world: &SimWorld, outgoing: &[Outgoing]| {
            let mut others: Vec<u64> = entities_in_groups(world, outgoing, &viewer)
                .into_iter()
                .filter(|number| *number != 1)
                .collect();
            others.sort_unstable();
            others
        };
        let ticked = tick(&mut world, NOW + 66).messages;
        let sent = others_of(&world, &ticked);
        assert!(
            !sent.is_empty() && sent.len() <= replica::REMOTE_GROUPS_PER_TICK,
            "{} remote states in one tick",
            sent.len()
        );
        let half = world.states_now(NOW + 66 + HALF_TICK_MS).expect("states");
        assert_eq!(
            others_of(&world, &half),
            sent,
            "the copies of the tick's states"
        );
    }

    #[test]
    fn own_states_take_the_number_of_the_newest_input_record_ahead_of_the_client() {
        // Retail newchar capture (243164 to 243197 ms): records 6497 and 6498 went together, and
        // the next own state was `0=62` (6498), skipping 6497; it repeated unchanged until the
        // next record. Ours is that record's number [`TEST_OWN_STATE_LEAD`] ahead.
        const RECORDS: [u16; 2] = [6497, 6498];
        let own_id = own_state_counter(TEST_OWN_STATE_LEAD, RECORDS[1]).to_be_bytes();
        /// The ALC children of the number and time (sailor-movement note).
        const ID_REL: usize = 0;
        const TIME_REL: usize = 1;
        const ID_ABS: usize = 25;
        const TIME_ABS: usize = 26;
        let mut world = two_players();
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let view = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let newest_first: Vec<InputRecord> = RECORDS
            .iter()
            .rev()
            .map(|counter| camera_record(*counter, at, view, [0.0; 2], &standing(), &standing()))
            .collect();
        let _ = world.move_from_input(&a, &newest_first, NOW + 33);
        let stamp_of = |world: &SimWorld, outgoing: &TickOutput| {
            let own = alc_children(&states_of(world, &outgoing.messages, &a, 1));
            let child = |index| {
                own.iter()
                    .find(|(child, _)| *child == index)
                    .map(|(_, bytes)| bytes.clone())
                    .expect("child")
            };
            (
                [child(ID_ABS)[0], child(ID_REL)[0]],
                [child(TIME_ABS)[0], child(TIME_REL)[0]],
            )
        };
        let first = tick(&mut world, NOW + 33);
        let (id, time) = stamp_of(&world, &first);
        assert_eq!(id, own_id, "the newest record's number");
        let again = tick(&mut world, NOW + 66);
        assert_eq!(
            stamp_of(&world, &again),
            (id, time),
            "no new record: the same state"
        );
        let next = camera_record(RECORDS[1] + 1, at, view, [0.0; 2], &standing(), &standing());
        let _ = world.move_from_input(&a, &[next], NOW + 99);
        let later = tick(&mut world, NOW + 99);
        assert_eq!(
            stamp_of(&world, &later).0,
            own_state_counter(TEST_OWN_STATE_LEAD, RECORDS[1] + 1).to_be_bytes(),
            "the next record's"
        );
    }

    #[test]
    fn a_client_that_numbers_no_records_gets_numbers_on_the_clock() {
        // A client that has numbered no record yet (counter 0, no view angles).
        let mut world = two_players();
        let a = connection(1);
        let spawned = NOW + OWN_CARD_DELAY_MS;
        world
            .tick(spawned, SERVER_TIME + OWN_CARD_DELAY_MS)
            .expect("spawn");
        let id_of = |world: &SimWorld, outgoing: &TickOutput| {
            alc_children(&states_of(world, &outgoing.messages, &a, 1))
                .into_iter()
                .find(|(child, _)| *child == 0)
                .map(|(_, bytes)| bytes[0])
                .expect("id")
        };
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let point = nw_messages::ClientInputMsg::position(
            InputPosition::from_metres(at.x, at.y, at.z).expect("finite"),
        );
        let _ = world.move_from_input(&a, &point.records, spawned + 33);
        let first = world
            .tick(spawned + 33, SERVER_TIME + OWN_CARD_DELAY_MS + 33)
            .expect("tick");
        let later = world
            .tick(spawned + 99, SERVER_TIME + OWN_CARD_DELAY_MS + 99)
            .expect("tick");
        assert_eq!(
            id_of(&world, &later).wrapping_sub(id_of(&world, &first)),
            2,
            "one number per 33 ms"
        );
    }

    /// Heavy hold study 2026-11-29: the bundles go unreliable, and a lost clear of the spawn's
    /// input throttle left the client at 20 Hz; the clear goes again until the client reports
    /// the throttle off (998 `00`).
    #[test]
    fn the_throttle_clear_goes_again_until_the_client_reports_it_off() {
        /// The ALC child of `dataBits`.
        const DATA_BITS_CHILD: usize = 41;
        const TICK_MS: u64 = 33;
        let mut world = world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let card_ms = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_ms);
        let clears = |world: &mut SimWorld, at_ms: u64| {
            let out = tick(world, at_ms);
            alc_children(&states_of(world, &out.messages, &a, 1))
                .contains(&(DATA_BITS_CHILD, vec![nw_messages::DATA_BITS_ACTIVE]))
        };
        let first_ms = card_ms + TICK_MS;
        assert!(
            clears(&mut world, first_ms),
            "the first plain state clears it"
        );
        assert!(
            !clears(&mut world, first_ms + TICK_MS),
            "not again within the resend time"
        );
        let again_ms = first_ms + input_throttle::THROTTLE_RESEND_MS;
        assert!(
            clears(&mut world, again_ms),
            "again: the client said nothing"
        );
        let reported_off = ClientFacetMsg::SetInputsThrottled {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            throttled: false,
        };
        world
            .facet_message(&a, reported_off, again_ms)
            .expect("998 00");
        assert!(
            !clears(&mut world, again_ms + input_throttle::THROTTLE_RESEND_MS),
            "the client reported it off"
        );
    }

    /// Fix plan 2026-12-10 step 14: a late tick throttles the players' input for a 5 s window
    /// (retail spans of 5 s; our own trigger, [`input_throttle`]), and the window's end clears
    /// it again.
    #[test]
    fn a_late_tick_sets_the_throttle_bit_and_the_window_s_end_clears_it() {
        const DATA_BITS_CHILD: usize = 41;
        const TICK_MS: u64 = 33;
        const ONE_LATE_TICK: u64 = 1;
        let mut world = world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let card_ms = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_ms);
        let report = |world: &mut SimWorld, throttled: bool, at_ms: u64| {
            let message = ClientFacetMsg::SetInputsThrottled {
                header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
                throttled,
            };
            world.facet_message(&a, message, at_ms).expect("998");
        };
        let bits = |world: &mut SimWorld, at_ms: u64| -> Vec<Vec<u8>> {
            let out = tick(world, at_ms);
            alc_children(&states_of(world, &out.messages, &a, 1))
                .into_iter()
                .filter(|(child, _)| *child == DATA_BITS_CHILD)
                .map(|(_, bytes)| bytes)
                .collect()
        };
        let first_ms = card_ms + TICK_MS;
        assert_eq!(
            bits(&mut world, first_ms),
            [vec![nw_messages::DATA_BITS_ACTIVE]]
        );
        report(&mut world, false, first_ms);
        let late_ms = first_ms + TICK_MS;
        world.note_late_ticks(ONE_LATE_TICK, late_ms);
        assert_eq!(
            bits(&mut world, late_ms),
            [vec![nw_messages::DATA_BITS_THROTTLED]],
            "the late tick sets it"
        );
        report(&mut world, true, late_ms);
        assert!(
            bits(&mut world, late_ms + TICK_MS).is_empty(),
            "the client applies it"
        );
        assert!(
            bits(&mut world, late_ms + 2 * TICK_MS).is_empty(),
            "applied"
        );
        let end_ms = late_ms + input_throttle::THROTTLE_WINDOW_MS;
        assert_eq!(
            bits(&mut world, end_ms),
            [vec![nw_messages::DATA_BITS_ACTIVE]],
            "a quiet window's end clears it"
        );
    }

    #[test]
    fn the_first_own_state_takes_the_input_number_and_the_sequence_time_runs_on() {
        // Retail: every own state is numbered with the client's newest record, the first one
        // too (2 in most logins), and its slayer slots started the state before.
        const BEFORE_SPAWN: [u16; 2] = [41, 40];
        const NEXT: u16 = 42;
        /// The ALC children of the number, the sequence time and the slayer start.
        const ID_REL: usize = 0;
        const SEQUENCE_TIME_REL: usize = 2;
        const STARTED_IN: usize = 14;
        let mut world = world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let view = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let records: Vec<InputRecord> = BEFORE_SPAWN
            .iter()
            .map(|counter| camera_record(*counter, at, view, [0.0; 2], &standing(), &standing()))
            .collect();
        let _ = world.move_from_input(&a, &records, NOW);
        let spawned = NOW + OWN_CARD_DELAY_MS;
        let card = tick(&mut world, spawned);
        let first = alc_children(&states_of(&world, &card.messages, &a, 1));
        let [_, newest] = own_state_counter(TEST_OWN_STATE_LEAD, BEFORE_SPAWN[0]).to_be_bytes();
        assert!(first.contains(&(ID_REL, vec![newest])), "{first:?}");
        assert!(
            first.contains(&(
                STARTED_IN,
                own_state_counter(TEST_OWN_STATE_LEAD, BEFORE_SPAWN[1])
                    .to_be_bytes()
                    .to_vec()
            ))
        );
        let next = camera_record(NEXT, at, view, [0.0; 2], &standing(), &standing());
        let _ = world.move_from_input(&a, &[next], spawned + 33);
        let later = tick(&mut world, spawned + 33);
        let own = alc_children(&states_of(&world, &later.messages, &a, 1));
        let [_, next_id] = own_state_counter(TEST_OWN_STATE_LEAD, NEXT).to_be_bytes();
        assert!(own.contains(&(ID_REL, vec![next_id])), "{own:?}");
        assert!(
            own.contains(&(SEQUENCE_TIME_REL, vec![0x83])),
            "the first state's two steps and one record more: {own:?}"
        );
    }

    /// A world whose players go through the player script runner of the installed tables
    /// (`player-cage`, `player-slayer`, `fragment-states`), with the retail ability table that
    /// names the input bits of the records.
    pub(super) fn runner_world() -> SimWorld {
        runner_world_over(crate::combat::test_support::test_data())
    }

    /// `world` with the combat settings `combat`, and its player script runner over their
    /// tables, as [`SimWorld::new`] builds it.
    pub(super) fn replace_combat(world: &mut SimWorld, combat: CombatSettings) {
        let data = Arc::clone(&combat.data);
        world.combat = combat;
        replace_combat_data(world, data);
    }

    /// `world` with the combat data `data`, and its player script runner over its tables (the
    /// world builds its runner once, from the data it starts with: [`SimWorld::new`]).
    pub(super) fn replace_combat_data(
        world: &mut SimWorld,
        data: Arc<nw_content::combat::CombatData>,
    ) {
        world.cage_runner = Arc::new(super::player_runner(&data));
        world.combat.data = data;
    }

    /// A world of the player script runner over `data`, with the gatherables `gatherables` and
    /// the tool efficiencies of `tables`: player 1 is in the world with the pick in its mining
    /// tool slot and a node of each gatherable of `nodes` at its place. Its connection and
    /// entity.
    #[cfg(feature = "local-data")]
    fn pick_holder_world(
        data: nw_content::combat::CombatData,
        tables: &nw_content::generated::Tables,
        gatherables: nw_content::gathering::Gatherables,
        nodes: &[&str],
    ) -> (SimWorld, ConnectionRef, Entity) {
        let mut world = runner_world_over(data);
        world.content = Arc::new(PlayerContent {
            kits: gear::tests::kits_with(&[(gathering::tests::PICK, "EquippableTool+Axe+PickAxe")]),
            gatherables,
            tools: nw_content::gathering::ToolEfficiencies::from_tables(tables),
            ..PlayerContent::default()
        });
        // A backstory gives the player its gear, so the pick can go in the tool slot.
        let mut admit = admit_at(1, 0.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let a = connection(1);
        let entity = world.by_connection[&a];
        // In the world already, as `join` puts a player.
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        gathering::tests::place_nodes(&mut world, 1, nodes);
        let pick = world
            .content
            .kits
            .item(gathering::tests::PICK)
            .cloned()
            .expect("pick");
        let mining_slot = gathering::tradeskill_tool_slot("Mining").expect("tool slot");
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            player.gear.as_mut().expect("gear").renew(
                &pick,
                (1, mining_slot),
                0,
                ItemReason::GmGive,
            );
        }
        (world, a, entity)
    }

    /// A mining gather of a vein whose `WaitForImpact` is true ends at the first impact of the
    /// pick's swing after its work, not when its work is done: the runner plays the pick's
    /// `Gather` (2H, 1,733 ms, its `GatherMomentOfImpact` from 867 ms, again from 1,700 ms), so
    /// its impacts come one swing apart from 0.867 s after the gather's start (retail
    /// `gathering_S-M-L_orichalcum_nodes`: 7.648 and 9.369 s for 6.587 and 8.525 s of work).
    /// Discord report: an iron pick at 215% stuttered and the player stayed crouched; the
    /// gather ended in the middle of a swing.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_mining_gather_that_waits_for_impact_ends_at_the_swing_s_impact() {
        use nw_messages::ClientActivity;
        use nw_messages::client_input::GATHER_KIND;
        const FIRST: u16 = 40;
        const FRAME_MS: u64 = 33;
        const NODE_TARGET: u8 = 0x5b;
        /// The pick's first impact after the gather's start, its swing's repeat (the
        /// transition's start) and its fragment's length, ms.
        const FIRST_IMPACT_MS: u64 = 867;
        const SWING_MS: u64 = 1_700;
        const FRAGMENT_MS: u64 = 1_733;
        let layout = nw_content::layout::repo_layout();
        let bundle = nw_content::ContentBundle::load(&layout).expect("bundle");
        let rows = crate::config::tests::committed().combat.rows();
        let data = nw_content::combat::CombatData::from_tables(&bundle.tables, &rows)
            .expect("combat")
            .with_player_attacks(crate::combat::test_support::test_player_attacks());
        let gatherables = nw_content::gathering::Gatherables::from_tables(&bundle.tables);
        let vein = gatherables
            .iter()
            .filter(|gatherable| {
                !gatherable.by_hand
                    && gatherable.action.as_deref() == Some("Mining")
                    && gatherable.fragment.is_none()
                    && !gatherable.loot_container
                    && gatherable.game_event.is_none()
                    && gatherables
                        .ends_at_impact(nw_formats::objectstream::lowercase_crc32(&gatherable.id))
            })
            .map(|gatherable| gatherable.id.clone())
            .min()
            .expect("a vein that waits for impact");
        let (mut world, a, entity) = pick_holder_world(data, &bundle.tables, gatherables, &[&vein]);
        let _ = world.ask_interaction(&a, Some(GATHER_KIND));
        let request = InteractionRequest {
            target: [NODE_TARGET; nw_messages::wire::RAW_ID_LEN],
            target_entity: u64::from(NODE_TARGET),
            interaction: u64::from(NODE_TARGET),
            kind: GATHER_KIND,
            gatherable: Some(nw_formats::objectstream::lowercase_crc32(&vein)),
        };
        world.gather_open_world(entity, 1, request, &[], NOW);
        let work_end_ms = world
            .open_gathers
            .first()
            .expect("the gather runs")
            .end_ms();
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let view = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let mut now = NOW;
        let mut before = standing();
        let mut counter = FIRST;
        let mut impacts: Vec<u64> = Vec::new();
        while !world.open_gathers.is_empty() {
            assert!(
                now <= work_end_ms + 2 * FRAGMENT_MS,
                "the gather ends within a swing of its work"
            );
            let activity = if counter == FIRST {
                ClientActivity::Interaction
            } else {
                ClientActivity::Gathering
            };
            let controls = standing().with_activity(activity);
            let record = camera_record(counter, at, view, [0.0; 2], &controls, &before);
            before = controls;
            let _ = world.move_from_input(&a, &[record], now);
            let impact = world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gather_impacts.last_start_ms());
            if let Some(impact) = impact
                && impacts.last() != Some(&impact)
            {
                impacts.push(impact);
            }
            now += FRAME_MS;
            counter += 1;
            let _ = tick(&mut world, now);
        }
        let first = *impacts.first().expect("the swing has impacts");
        assert!(
            (NOW + FIRST_IMPACT_MS - FRAME_MS..=NOW + FIRST_IMPACT_MS + FRAME_MS).contains(&first),
            "first impact at {} ms",
            first - NOW
        );
        assert!(
            impacts
                .windows(2)
                .all(|pair| (SWING_MS..=FRAGMENT_MS + FRAME_MS).contains(&(pair[1] - pair[0]))),
            "one impact a swing: {impacts:?}"
        );
        let impact_after_work = impacts
            .iter()
            .copied()
            .find(|impact| *impact >= work_end_ms)
            .expect("an impact after the work");
        assert!(
            impact_after_work - work_end_ms > FRAME_MS,
            "the vein's work ends between two impacts, so the work alone would end it sooner"
        );
        assert!(
            (impact_after_work..=impact_after_work + FRAME_MS).contains(&now),
            "ended at {} ms, work done at {} ms, impact at {} ms",
            now - NOW,
            work_end_ms - NOW,
            impact_after_work - NOW
        );
    }

    /// [`runner_world`] over the combat data `data` (its weapon and stance rows).
    fn runner_world_over(data: nw_content::combat::CombatData) -> SimWorld {
        let combat = crate::config::tests::committed().combat_settings(
            Arc::new(crate::combat::test_support::with_runner_tables(data)),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        world_with_combat(settings(MANY, MAX_PLAYERS), combat)
    }

    #[test]
    fn the_script_runner_gives_the_own_state_the_client_s_stand_then_its_sprint_start() {
        use nw_content::fragment_states::FragmentStates;
        /// The slayer state child (slayer note).
        const STATE: usize = 13;
        const FIRST: u16 = 40;
        const RECORDS: u16 = 30;
        const FRAME_MS: u64 = 33;
        let layout = nw_content::layout::repo_layout();
        let states = FragmentStates::load(&layout).expect("fragment states");
        let wire_state = |fragment: &str| {
            let (_, state) = states.of(fragment).expect("state");
            vec![state + 1]
        };
        // With the weapon away, the first record of a move key starts `Nav_Start` and then, in
        // the next resolve pass, `Sprint_Start` over it, as the client plays (live try
        // 2026-12-03, record 869).
        let (idle, moving) = (wire_state("Idle"), wire_state("Sprint_Start"));
        let mut world = runner_world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let view = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let mut now = NOW;
        let mut sent = Vec::new();
        let mut before = standing();
        for counter in FIRST..FIRST + RECORDS {
            let controls = if counter < FIRST + RECORDS / 2 {
                standing()
            } else {
                running()
            };
            let record = camera_record(counter, at, view, [0.0; 2], &controls, &before);
            before = controls;
            let _ = world.move_from_input(&a, &[record], now);
            now += FRAME_MS;
            let out = tick(&mut world, now);
            sent.extend(
                alc_children(&states_of(&world, &out.messages, &a, 1))
                    .into_iter()
                    .filter(|(child, _)| *child == STATE)
                    .map(|(_, value)| value),
            );
        }
        let first_move = sent.iter().position(|state| *state == moving);
        let first_stand = sent.iter().position(|state| *state == idle);
        assert!(
            first_stand.is_some() && first_move.is_some() && first_stand < first_move,
            "the stand, then the sprint start: {sent:?}"
        );
    }

    /// A run let go stops: `Nav_Stop` plays its row, and `Idle` follows 0.2 s before the end of
    /// the row, for the `IfFragmentDone` of `Nav_Stop` names no `ExitOffsetSeconds` (the client's
    /// test is then done 0.2 s early). Retail: the commonest end of the 733 ms rows is 6 records
    /// before their length (3,549 of 5,579), of the 1,500 ms rows too (3,309 of 9,066). With the
    /// keyboard (forward key) and with the pad (left stick), the weapon away: the sprint's stop.
    #[test]
    fn a_run_let_go_goes_to_the_idle_two_tenths_before_the_end_of_the_stop() {
        use nw_content::fragment_states::FragmentStates;
        /// The slayer state child (slayer note).
        const STATE: usize = 13;
        const FIRST: u16 = 40;
        const STAND_RECORDS: u16 = 5;
        const RUN_RECORDS: u16 = 75;
        const STOP_RECORDS: u16 = 75;
        const FRAME_MS: u64 = 33;
        /// The unarmed sprint's `Nav_Stop` row (`Stand`, `Sprint`), build 25810808.
        const SPRINT_STOP_MS: u64 = 1_500;
        /// The offset of an `IfFragmentDone` with no `ExitOffsetSeconds`. Observed (client build
        /// 25810808): the test's maker `FUN_142c120c0` sets 0.2 s.
        const UNNAMED_EXIT_OFFSET_MS: u64 = 200;
        let layout = nw_content::layout::repo_layout();
        let states = FragmentStates::load(&layout).expect("fragment states");
        let wire_state = |fragment: &str| {
            let (_, state) = states.of(fragment).expect("state");
            vec![state + 1]
        };
        let (stop, idle) = (wire_state("Nav_Stop"), wire_state("Idle"));
        for (device, moving) in [("keyboard", running()), ("pad", pad_running())] {
            let mut world = runner_world();
            join(&mut world, 1, 0.0);
            let a = connection(1);
            let entity = world.by_connection[&a];
            let at = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let view = LookDir {
                yaw: 0.0,
                pitch: 0.3,
            };
            let mut now = NOW;
            let mut sent: Vec<(u16, Vec<u8>)> = Vec::new();
            let mut before = standing();
            let last = FIRST + STAND_RECORDS + RUN_RECORDS + STOP_RECORDS;
            for counter in FIRST..last {
                let run =
                    (FIRST + STAND_RECORDS..FIRST + STAND_RECORDS + RUN_RECORDS).contains(&counter);
                let controls = if run { moving.clone() } else { standing() };
                let record = camera_record(counter, at, view, [0.0; 2], &controls, &before);
                before = controls;
                let _ = world.move_from_input(&a, &[record], now);
                now += FRAME_MS;
                let out = tick(&mut world, now);
                sent.extend(
                    alc_children(&states_of(&world, &out.messages, &a, 1))
                        .into_iter()
                        .filter(|(child, _)| *child == STATE)
                        .map(|(_, value)| (counter, value)),
                );
            }
            let stopped = sent.iter().position(|(_, state)| *state == stop);
            let rested = stopped.and_then(|from| {
                sent[from..]
                    .iter()
                    .find(|(_, state)| *state == idle)
                    .map(|(counter, _)| *counter)
            });
            let (from, to) = stopped
                .map(|from| sent[from].0)
                .zip(rested)
                .unwrap_or_else(|| panic!("{device}: the stop, then the idle: {sent:?}"));
            let played_ms = u64::from(to - from) * FRAME_MS;
            let done_ms = SPRINT_STOP_MS - UNNAMED_EXIT_OFFSET_MS;
            assert!(
                (done_ms - FRAME_MS..done_ms + FRAME_MS).contains(&played_ms),
                "{device}: the idle 0.2 s before the end of the stop: {played_ms} ms {sent:?}"
            );
        }
    }

    /// A short run let go in its `Sprint_Start` stops with `Nav_Stop`, and the body slides on
    /// in it, as the client's own does: the stop's `Keys` motion brakes the body (12 m/s² with
    /// the weapon away is the `1H`/`2H` row; 40 m/s² by default). Observed (patched client trace
    /// and sim log 2026-12-11, records 15520, 352 and 32 of two plays): the client played
    /// `Nav_Stop` (`2767`) at the key release and went on 0.26 to 0.39 m; ours went from
    /// `Sprint_Start` to `Idle` and held the body still. With the keyboard and with the pad.
    #[test]
    fn a_short_run_let_go_in_its_sprint_start_stops_with_the_stop_and_slides() {
        use nw_content::fragment_states::FragmentStates;
        /// The slayer state child (slayer note).
        const STATE: usize = 13;
        const FIRST: u16 = 40;
        const STAND_RECORDS: u16 = 5;
        /// Within the sprint start (the live releases came 6 to 8 records into it).
        const RUN_RECORDS: u16 = 7;
        const STOP_RECORDS: u16 = 20;
        const FRAME_MS: u64 = 33;
        /// The least slide after the release: the client's own went on 0.26 m and more.
        const LEAST_SLIDE_M: f32 = 0.1;
        let layout = nw_content::layout::repo_layout();
        let states = FragmentStates::load(&layout).expect("fragment states");
        let wire_state = |fragment: &str| {
            let (_, state) = states.of(fragment).expect("state");
            vec![state + 1]
        };
        let (start, stop) = (wire_state("Sprint_Start"), wire_state("Nav_Stop"));
        for (device, moving) in [("keyboard", running()), ("pad", pad_running())] {
            let mut world = runner_world();
            join(&mut world, 1, 0.0);
            let a = connection(1);
            let entity = world.by_connection[&a];
            let position = |world: &SimWorld| {
                world
                    .world
                    .get::<Body>(entity)
                    .expect("body")
                    .motion
                    .position()
            };
            let at = position(&world);
            let view = LookDir {
                yaw: 0.0,
                pitch: 0.3,
            };
            let mut now = NOW;
            let mut sent: Vec<Vec<u8>> = Vec::new();
            let mut before = standing();
            let release = FIRST + STAND_RECORDS + RUN_RECORDS;
            let mut released_at = at;
            for counter in FIRST..release + STOP_RECORDS {
                let run = (FIRST + STAND_RECORDS..release).contains(&counter);
                let controls = if run { moving.clone() } else { standing() };
                let record = camera_record(counter, at, view, [0.0; 2], &controls, &before);
                before = controls;
                if counter == release {
                    released_at = position(&world);
                }
                let _ = world.move_from_input(&a, &[record], now);
                now += FRAME_MS;
                let out = tick(&mut world, now);
                sent.extend(
                    alc_children(&states_of(&world, &out.messages, &a, 1))
                        .into_iter()
                        .filter(|(child, _)| *child == STATE)
                        .map(|(_, value)| value),
                );
            }
            let started = sent.iter().position(|state| *state == start);
            let after_start = started
                .and_then(|from| sent[from..].iter().find(|state| **state != start).cloned());
            assert_eq!(
                after_start.as_ref(),
                Some(&stop),
                "{device}: the sprint start, then the stop: {sent:?}"
            );
            let slide_m = position(&world).horizontal_distance(released_at);
            assert!(
                slide_m >= LEAST_SLIDE_M,
                "{device}: the body slides on in the stop: {slide_m} m"
            );
        }
    }

    /// The gather and crafting station sequences the runner plays from the game data, against
    /// the retail sequences mined from the captures (`player-sequences.json` `gathers` and
    /// `stations`, wire numbers): a tool gather of a `Mining` vein with the pick in the gather
    /// hand plays `2161` (`Gather` entry `2H_Melee,Pick,Mining`), a gather by hand of a
    /// `Handcrafting` gatherable `3810`, one of gathering action `None` (tag `Handpicking`)
    /// `3832`, one whose gatherable names the fragment `Emote_Pondering` `2739`, and a smelter
    /// (`Smelting3`) `3490` (`Smelting_Craft`).
    /// The records hold the inputs of the retail client's activity: the first record of a
    /// gather request and the records at a station an interaction
    /// ([`nw_messages::client_keys::INTERACTION_INPUTS`]), the next ones of a gather
    /// [`nw_messages::client_keys::GATHERING_INPUTS`], the records while a station crafts
    /// [`nw_messages::client_keys::CRAFTING_INPUTS`].
    #[cfg(feature = "local-data")]
    #[test]
    fn the_runner_plays_the_retail_gather_and_station_sequences_from_the_game_data() {
        use nw_messages::ClientActivity;
        use nw_messages::client_input::{CRAFTING_STATION_KIND, GATHER_KIND};
        /// The retail sequences (`player-sequences.json`).
        const MINING_SEQUENCE: u64 = 2161;
        const HANDCRAFTING_SEQUENCE: u64 = 3810;
        const HANDPICKING_SEQUENCE: u64 = 3832;
        const PONDERING_SEQUENCE: u64 = 2739;
        const SMELTING_SEQUENCE: u64 = 3490;
        /// The gathering actions of a vein and of gathers by hand, a gatherable's own fragment,
        /// and the smelter's station entry.
        const MINING: &str = "Mining";
        const HANDCRAFTING: &str = "Handcrafting";
        const NO_ACTION: &str = "None";
        const PONDERING: &str = "Emote_Pondering";
        const SMELTER: &str = "Smelting3";
        /// The first slot's sequence child (slayer note).
        const SEQUENCE_CHILD: usize = 15;
        const FIRST: u16 = 40;
        const RECORDS: u16 = 30;
        const FRAME_MS: u64 = 33;
        const NODE_TARGET: u8 = 0x5b;
        /// The records at the station before its craft starts.
        const STATION_RECORDS: u16 = 5;
        let layout = nw_content::layout::repo_layout();
        let bundle = nw_content::ContentBundle::load(&layout).expect("bundle");
        let rows = crate::config::tests::committed().combat.rows();
        let data = nw_content::combat::CombatData::from_tables(&bundle.tables, &rows)
            .expect("combat")
            .with_player_attacks(crate::combat::test_support::test_player_attacks());
        let gatherables = Gatherables::from_tables(&bundle.tables);
        // The first gatherable of the data that `wanted` takes.
        let first_gatherable = |wanted: &dyn Fn(&nw_content::gathering::Gatherable) -> bool,
                                what: &str| {
            gatherables
                .iter()
                .filter(|gatherable| wanted(gatherable))
                .map(|gatherable| gatherable.id.clone())
                .min()
                .unwrap_or_else(|| panic!("a gatherable {what}"))
        };
        // A plain one (no loot container, no game event) of gathering action `action`, taken by
        // hand or with a tool, playing the gather's own fragment.
        let of_action = |action: &str, by_hand: bool| {
            first_gatherable(
                &|gatherable| {
                    gatherable.by_hand == by_hand
                        && gatherable.action.as_deref() == Some(action)
                        && gatherable.fragment.is_none()
                        && !gatherable.loot_container
                        && gatherable.game_event.is_none()
                },
                &format!("of gathering action {action}"),
            )
        };
        let by_hand = of_action(HANDCRAFTING, true);
        let handpicked = of_action(NO_ACTION, true);
        let vein = of_action(MINING, false);
        // Each gatherable of the fragment is a quest's scroll (a loot container with a game
        // event, taken by hand: 20 of 20 in the data).
        let pondered = first_gatherable(
            &|gatherable| gatherable.by_hand && gatherable.fragment.as_deref() == Some(PONDERING),
            &format!("by hand of gathering fragment {PONDERING}"),
        );
        // Each case runs in a new world: the player asks for `kind`, `open` starts its use, and
        // its records hold the inputs of the activity `activity` gives for their place from the
        // first.
        let sequences = |kind: u8,
                         open: &dyn Fn(&mut SimWorld, Entity),
                         activity: &dyn Fn(u16) -> ClientActivity|
         -> Vec<u64> {
            let (mut world, a, entity) = pick_holder_world(
                data.clone(),
                &bundle.tables,
                gatherables.clone(),
                &[&vein, &by_hand, &handpicked, &pondered],
            );
            let _ = world.ask_interaction(&a, Some(kind));
            open(&mut world, entity);
            let at = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let view = LookDir {
                yaw: 0.0,
                pitch: 0.3,
            };
            let mut now = NOW;
            let mut sent = Vec::new();
            let mut before = standing();
            for counter in FIRST..FIRST + RECORDS {
                let controls = standing().with_activity(activity(counter - FIRST));
                let record = camera_record(counter, at, view, [0.0; 2], &controls, &before);
                before = controls;
                let _ = world.move_from_input(&a, &[record], now);
                now += FRAME_MS;
                let out = tick(&mut world, now);
                sent.extend(
                    alc_children(&states_of(&world, &out.messages, &a, 1))
                        .into_iter()
                        .filter(|(child, _)| *child == SEQUENCE_CHILD)
                        .filter_map(|(_, value)| {
                            nw_messages::wire::Reader::new(&value).prefixed().ok()
                        }),
                );
            }
            sent
        };
        let gather = |gatherable: &str| {
            let gatherable = gatherable.to_owned();
            move |world: &mut SimWorld, entity: Entity| {
                let request = InteractionRequest {
                    target: [NODE_TARGET; nw_messages::wire::RAW_ID_LEN],
                    target_entity: u64::from(NODE_TARGET),
                    interaction: u64::from(NODE_TARGET),
                    kind: GATHER_KIND,
                    gatherable: Some(nw_formats::objectstream::lowercase_crc32(&gatherable)),
                };
                world.gather_open_world(entity, 1, request, &[], NOW);
                assert!(
                    gathering::cage_gather(&world.open_gathers, 1).is_some(),
                    "the gather of {gatherable} runs"
                );
            }
        };
        let gathering = |place: u16| {
            if place == 0 {
                ClientActivity::Interaction
            } else {
                ClientActivity::Gathering
            }
        };
        let mining = sequences(GATHER_KIND, &gather(&vein), &gathering);
        assert!(
            mining.contains(&MINING_SEQUENCE),
            "{vein} mined: {mining:?}"
        );
        let by_hand_sent = sequences(GATHER_KIND, &gather(&by_hand), &gathering);
        assert!(
            by_hand_sent.contains(&HANDCRAFTING_SEQUENCE),
            "{by_hand} by hand: {by_hand_sent:?}"
        );
        let handpicked_sent = sequences(GATHER_KIND, &gather(&handpicked), &gathering);
        assert!(
            handpicked_sent.contains(&HANDPICKING_SEQUENCE),
            "{handpicked} picked by hand: {handpicked_sent:?}"
        );
        let pondered_sent = sequences(GATHER_KIND, &gather(&pondered), &gathering);
        assert!(
            pondered_sent.contains(&PONDERING_SEQUENCE),
            "{pondered} with its own fragment: {pondered_sent:?}"
        );
        let smelting = sequences(
            CRAFTING_STATION_KIND,
            &|world, entity| {
                world
                    .world
                    .get_mut::<Player>(entity)
                    .expect("player")
                    .station = Some(SMELTER.to_owned());
            },
            &|place| {
                if place < STATION_RECORDS {
                    ClientActivity::Interaction
                } else {
                    ClientActivity::Crafting
                }
            },
        );
        assert!(
            smelting.contains(&SMELTING_SEQUENCE),
            "smelter: {smelting:?}"
        );
    }

    #[test]
    fn another_player_sees_the_hit_and_the_death_in_the_same_tick() {
        const HIT: u32 = 100;
        const LETHAL: u32 = 100_000;
        let mut world = two_players();
        let b = connection(2);
        let entity = world.player_by_number(1).expect("player");
        let max = world
            .world
            .get::<Vitals>(entity)
            .expect("vitals")
            .health
            .max();
        world.apply_hit(1, crate::mobs::mob_entity(0), HIT, 0, NOW + 1);
        let hit = tick(&mut world, NOW + 33);
        let health = |states: &[MemberState]| {
            states.iter().find_map(|state| match state {
                MemberState::Vitals(vitals) => Some(vitals.slot_0?),
                _ => None,
            })
        };
        let after = health(&states_of(&world, &hit.messages, &b, 1)).expect("the hit");
        assert_eq!(after.health_amount, Some(attack::amount_of(max - HIT)));
        world.apply_hit(1, crate::mobs::mob_entity(0), LETHAL, 0, NOW + 34);
        let death = tick(&mut world, NOW + 66);
        let dead = health(&states_of(&world, &death.messages, &b, 1)).expect("the death");
        assert_eq!(dead.health_amount, Some(0.0));
        assert!(dead.vitals_data.is_some_and(|data| data.is_dead()));
    }

    #[test]
    fn another_player_sees_a_weapon_drawn() {
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        for (number, x) in [(1, CELL_M / 2.0), (2, CELL_M / 2.0 + 5.0)] {
            let mut admit = admit_at(number, x, true);
            admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
            world.admit(&admit, NOW, SERVER_TIME).expect("admit");
            let entity = world.player_by_number(number).expect("player");
            world
                .world
                .get_mut::<Vitals>(entity)
                .expect("vitals")
                .spawned = true;
        }
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .and_then(|mut player| Some(player.gear.as_mut()?.draw(0, NOW, 0)))
            .expect("drawn");
        let outgoing = tick(&mut world, NOW + OWN_CARD_DELAY_MS + 33);
        let seen = states_of(&world, &outgoing.messages, &connection(2), 1);
        assert!(
            seen.iter()
                .any(|state| matches!(state, MemberState::Paperdoll(_))),
            "the paperdoll with the drawn weapon: {seen:?}"
        );
    }

    #[test]
    fn a_player_of_the_sim_next_door_is_seen_whole() {
        const GHOST: u64 = 9;
        let mut world = world_of("sim-a", settings(MANY, MAX_PLAYERS));
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 2.0);
        let ghost = Ghost {
            entity: GHOST,
            position: Point {
                x: BORDER_X + 1.0,
                y: 10.0,
                z: 50.0,
            },
            mob: None,
            player: Some(PlayerGhost {
                look: Some(SAVED_LOOK),
                action: Some(nw_bus::GhostSlayer {
                    state: Some(0x1a),
                    started: Some(0x28c5),
                    sequence: 2794,
                    second_started: None,
                    second_playing: None,
                    second_stopped: false,
                }),
                ..replica::tests::source().ghost()
            }),
        };
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW);
        let card = tick(&mut world, NOW);
        let carded = states_of(&world, &card.messages, &connection(1), GHOST);
        assert!(
            carded.iter().any(|state| matches!(
                state,
                MemberState::Appearance(look) if look.look() == Some(PlayerLook::of_choices(SAVED_LOOK))
            )),
            "its look: {carded:?}"
        );
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW + 33);
        let next = tick(&mut world, NOW + 33);
        let alc = alc_children(&states_of(&world, &next.messages, &connection(1), GHOST));
        assert!(
            alc.iter().any(|(child, _)| *child == 13),
            "its stance: {alc:?}"
        );
    }

    #[test]
    fn a_crowd_goes_out_by_priority_within_the_budget() {
        const CROWD: u64 = 80;
        let mut world = world_of("sim-a", settings(MANY, CROWD as u32));
        for number in 1..=CROWD {
            #[allow(clippy::cast_precision_loss, reason = "a small crowd")]
            join(&mut world, number, number as f32 * 0.2);
        }
        tick(&mut world, NOW);
        // Past the cards: the viewer gets at most the budget of others in one tick, the ones it
        // waited longest for next.
        let viewer = connection(1);
        let others_in = |world: &SimWorld, outgoing: &[Outgoing]| -> HashSet<u64> {
            outgoing
                .iter()
                .filter(|out| out.connection == viewer && out.channel == REPLICATION_CHANNEL)
                .flat_map(|out| &out.envelopes)
                .flat_map(|bytes| groups_in(world, &viewer, &bundle_in(bytes)))
                .map(|(number, _)| number)
                .filter(|number| *number != 1)
                .collect()
        };
        let mut seen = HashSet::new();
        for step in 1..=4_u64 {
            let outgoing = tick(&mut world, NOW + 33 * step).messages;
            let others = others_in(&world, &outgoing);
            assert!(
                others.len() <= replica::REMOTE_GROUPS_PER_TICK,
                "{} others in one tick",
                others.len()
            );
            seen.extend(others);
        }
        assert!(
            seen.len() > replica::REMOTE_GROUPS_PER_TICK,
            "everyone in turn"
        );
    }

    #[test]
    fn the_own_card_wears_the_starter_kit_and_a_handoff_keeps_it() {
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let expected = Gear::starter(
            &gear::tests::kits(),
            admit.character,
            Some(gear::tests::BACKSTORY),
        )
        .expect("gear")
        .states();
        let paperdoll = own
            .members
            .iter()
            .find(|member| member.state.type_index() == PAPERDOLL_TYPE_INDEX)
            .map(|member| member.state.clone());
        assert_eq!(
            paperdoll,
            Some(MemberState::Paperdoll(Box::new(expected.paperdoll)))
        );
        let player = world
            .world
            .query::<&Player>()
            .iter(&world.world)
            .next()
            .expect("player");
        assert_eq!(
            player.backstory.as_deref(),
            Some(gear::tests::BACKSTORY),
            "a handoff offer carries it on"
        );
    }

    /// A world of `level` with the test kits and one player wearing its starter kit.
    fn world_with_kit_player(level: LevelSpec, x: f32) -> SimWorld {
        kit_world_with(level, admit_at(1, x, true))
    }

    /// A world of `level` with the test kits and the player of `admit`, of [`gear::tests::BACKSTORY`].
    fn kit_world_with(level: LevelSpec, mut admit: Admit) -> SimWorld {
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut level_settings = settings(MANY, MAX_PLAYERS);
        level_settings.level = level;
        let mut world = SimWorld::new(
            level_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        world
    }

    /// A new character (shown level 1) may not equip into quick slot 4, which opens at 25: the
    /// equip fails with its slot (3626) and the potions stay in the bag; quick slot 1 takes them.
    #[test]
    fn an_equip_into_a_locked_quick_slot_is_refused() {
        use nw_messages::FacetHeader;
        use nw_messages::paperdoll::slot::QUICK_SLOTS;
        const POTIONS: u32 = 2;
        let mut world = world_with_kit_player(settings(MANY, MAX_PLAYERS).level, CELL_M / 2.0);
        let entity = world.by_connection[&connection(1)];
        let header = FacetHeader::of(0, 1);
        let (bag_slot, instance) = {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let gear = player.gear.as_mut().expect("gear");
            let potion = gear::tests::kits()
                .item(gear::tests::POTION)
                .expect("potion")
                .clone();
            assert!(gear.add(&potion, POTIONS, ItemReason::GmGive));
            gear.carried()
                .into_iter()
                .find_map(|stack| match stack.place {
                    ItemPlace::Bag(bag_slot) if stack.item_id == gear::tests::POTION => {
                        Some((u32::from(bag_slot), stack.state.instance?))
                    }
                    _ => None,
                })
                .expect("the potions in the bag")
        };
        let equip = |equip_slot| ClientFacetMsg::EquipItem {
            header,
            bag_slot,
            equip_slot,
            quantity: POTIONS,
            instance,
            flag: 0,
        };
        let locked = QUICK_SLOTS[3];
        world.take_messages();
        world
            .facet_message(&connection(1), equip(locked), NOW)
            .expect("equip");
        assert!(
            messages_to(&world.take_messages(), 1).contains(&ServerMessage::EquipItemFail(
                nw_messages::EquipItemFailMsg {
                    header,
                    equip_slot: locked,
                }
            )),
            "a locked slot refuses the equip"
        );
        let worn = |world: &SimWorld, slot_id| {
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .and_then(|gear| gear.worn_item(slot_id).map(str::to_owned))
        };
        assert_eq!(worn(&world, locked), None);
        world
            .facet_message(&connection(1), equip(QUICK_SLOTS[0]), NOW)
            .expect("equip");
        assert_eq!(
            worn(&world, QUICK_SLOTS[0]).as_deref(),
            Some(gear::tests::POTION)
        );
    }

    #[test]
    fn a_player_leaves_the_tutorial_without_the_sword_and_with_its_class_bag() {
        let mut at_exit = admit_at(1, TUTORIAL_EXIT.x, true);
        at_exit.position = Point::from(TUTORIAL_EXIT);
        let mut world = kit_world_with(TUTORIAL_LEVEL, at_exit);
        let carries = |world: &mut SimWorld, item_id: &str| {
            world
                .world
                .query::<&Player>()
                .iter(&world.world)
                .next()
                .and_then(|player| player.gear.as_ref())
                .expect("gear")
                .carried()
                .iter()
                .filter(|item| item.item_id == item_id)
                .count()
        };
        assert_eq!(
            carries(&mut world, gear::tests::SWORD),
            1,
            "the login kit's sword"
        );
        assert_eq!(carries(&mut world, gear::tests::STAFF), 0);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        world.heard_from(&connection(1));
        assert_eq!(
            tick(&mut world, card_at + 33).handoffs.len(),
            1,
            "a player at the exit without the tutorial quest (a skip) leaves"
        );
        assert_eq!(
            carries(&mut world, gear::tests::SWORD),
            0,
            "the sword stays behind"
        );
        assert_eq!(
            carries(&mut world, gear::tests::STAFF),
            1,
            "the beach bag it never opened gives the class weapon"
        );
    }

    fn give_flint(world: &mut SimWorld) {
        let flint = gear::tests::kits()
            .item(gear::tests::FLINT)
            .expect("flint")
            .clone();
        let mut query = world.world.query::<&mut Player>();
        let mut player = query.iter_mut(&mut world.world).next().expect("player");
        assert!(
            player
                .gear
                .as_mut()
                .expect("gear")
                .add(&flint, 1, ItemReason::GmGive)
        );
    }

    #[test]
    fn items_are_saved_when_they_change_and_at_a_leave() {
        let mut world = world_with_kit_player(settings(MANY, MAX_PLAYERS).level, CELL_M / 2.0);
        assert_eq!(world.positions()[0].items, None, "nothing changed yet");
        give_flint(&mut world);
        let saved = world.positions()[0].items.clone().expect("changed items");
        assert!(saved.iter().any(|item| item.item_id == gear::tests::FLINT));
        assert_eq!(world.positions()[0].items, None, "taken once");
        let departure = world.leave(&connection(1)).expect("left");
        assert_eq!(departure.items, Some(saved), "a leave saves every item");
    }

    #[test]
    fn the_tutorial_saves_no_items() {
        let mut world = world_with_kit_player(TUTORIAL_LEVEL, nw_sim_core::TUTORIAL_START.x);
        give_flint(&mut world);
        assert_eq!(world.positions()[0].items, None);
        assert_eq!(world.leave(&connection(1)).expect("left").items, None);
    }

    /// A loot table `id` whose entries `cells` (item, threshold of 100,000) drop alone.
    fn loot_rows(id: &str, cells: &[(&str, &str)]) -> Vec<LootRow> {
        const MAX_ROLL: i64 = 100_000;
        let row = |id: String, cells: Vec<(u32, String)>, and_or: Option<&str>, max_roll| LootRow {
            id,
            and_or: and_or.map(str::to_owned),
            conditions: None,
            max_roll,
            trigger_limit_on_visit: false,
            cells: cells.into_iter().collect(),
            ..LootRow::default()
        };
        let column = |value: &dyn Fn(&(&str, &str)) -> String| -> Vec<(u32, String)> {
            (1..).zip(cells.iter().map(value)).collect()
        };
        vec![
            row(
                id.to_owned(),
                column(&|(item, _)| (*item).to_owned()),
                Some("AND"),
                None,
            ),
            row(format!("{id}_Qty"), column(&|_| "1".to_owned()), None, None),
            row(
                format!("{id}_Probs"),
                column(&|(_, threshold)| (*threshold).to_owned()),
                None,
                Some(MAX_ROLL),
            ),
        ]
    }

    /// A world whose test mob type drops loot table `loot_table` of `tables`, with player 1 (the
    /// test kits) at the mob.
    fn loot_world(loot_table: &str, tables: LootTables) -> SimWorld {
        loot_world_at(loot_table, tables, None)
    }

    /// [`loot_world`] with the test mob type's `LootDropChance` `chance`.
    fn loot_world_at(loot_table: &str, tables: LootTables, chance: Option<f64>) -> SimWorld {
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(CELL_M / 2.0)].into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                loot: tables,
                mob_loot: MobLoot::build([MobLootRow {
                    vitals_id: TEST_MOB.to_owned(),
                    table: Some(loot_table.to_owned()),
                    tags: None,
                    chance,
                }]),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        world
    }

    /// The loot table of [`limited_flint_world`].
    const FLINT_TABLE: &str = "BoarLoot";
    /// A weekly reset, `LimitExpireSeconds` and `MaxLimitMult` of the flint's limit.
    const WEEKLY_EXPIRE_S: i64 = 604_800;

    /// A [`loot_world`] whose table always drops the flint, which a weekly loot limit of 1
    /// holds (retail clock: Tuesday 09:00 UTC).
    fn limited_flint_world() -> SimWorld {
        use nw_content::loot_limits::{LimitRow, LootLimitRules, LootLimits};
        use nw_content::resets::{ResetClock, ServerRegion};
        let tables = LootTables::build(LootSource {
            rows: loot_rows(FLINT_TABLE, &[(gear::tests::FLINT, "0")]),
            bucket_items: Vec::new(),
        });
        let mut world = loot_world(FLINT_TABLE, tables);
        Arc::make_mut(&mut world.content).loot_limits = Some(LootLimitRules {
            limits: LootLimits::build([LimitRow {
                id: gear::tests::FLINT,
                count_limit: 1,
                expire_seconds: WEEKLY_EXPIRE_S,
                max_limit_mult: WEEKLY_EXPIRE_S,
                replicated: true,
            }]),
            clock: ResetClock {
                region: ServerRegion::UsEast,
            },
        });
        world
    }

    /// The loot limit counts of the loot tracker members waiting for player `number`.
    fn limit_members(
        world: &mut SimWorld,
        number: u64,
    ) -> Vec<Vec<nw_messages::loot::LootLimitEntry>> {
        let entity = world.player_by_number(number).expect("player");
        world
            .world
            .get::<Player>(entity)
            .expect("player")
            .extra_members
            .iter()
            .filter_map(|member| match &member.state {
                MemberState::LootTracker(state) => {
                    state.limits.as_ref().map(|limits| limits.elements.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The quest of [`dust_world`].
    const DUST_QUEST: &str = "02A_Side02_01_Secrets";
    /// The item a kill of the test mob drops for [`DUST_QUEST`].
    const DUST: &str = "02A_Side02_BoneDust";

    /// A [`loot_world`] whose test mob, a Lost with no loot table, drops [`DUST`] for each
    /// player on [`DUST_QUEST`].
    fn dust_world() -> SimWorld {
        use crate::objectives::{KillTypes, TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        const QUEST: &str = DUST_QUEST;
        let mut world = loot_world(FLINT_TABLE, LootTables::default());
        let mut content = (*world.content).clone();
        content.mob_loot = MobLoot::default();
        content.kill_types = KillTypes::build([(TEST_MOB.to_owned(), format!("{TEST_MOB},Lost"))]);
        content.kits = gear::tests::kits_with(&[(DUST, "Resource+Quest")]);
        content.quests = QuestBook::build(
            [ObjectiveRow {
                id: QUEST.to_owned(),
                root: "Dust".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![TaskRow {
                task_id: "Dust".to_owned(),
                kind: "TaskHaveAndReturnItems".to_owned(),
                item_name: Some(DUST.to_owned()),
                item_drop_vc: Some("Lost".to_owned()),
                item_drop_probability: Some(100),
                target_qty: Some(5),
                ..TaskRow::default()
            }]),
        );
        world.content = Arc::new(content);
        world
    }

    #[test]
    fn a_kill_drops_the_quest_item_of_a_have_and_return_task_into_its_loot_bag() {
        // Retail Secrets of the Earth (2026-10-02): each `02A_Side02_BoneDust` came with a loot
        // bag use (kind 28) of a killed Lost, 30 to 50 ms before its task counted.
        let mut world = dust_world();
        let mob = crate::mobs::mob_entity(0);
        world.drop_loot(mob, 1, NOW);
        assert_eq!(
            world.bags.counts(),
            (0, 0),
            "a mob type without a table and no quest drops nothing"
        );
        world.start_quest(1, DUST_QUEST, NOW).expect("quest");
        world.drop_loot(mob, 1, NOW);
        assert_eq!(world.bags.items_for(1), [vec![(DUST.to_owned(), 1)]]);
    }

    /// Retail `EXP-The-Dynasty-Shipyard`: a group member that hit the summoner without the
    /// killing hit got its own bag with its quest item. A kill drops a bag for the killer and
    /// each hitting player, none for a player with no hits.
    #[test]
    fn a_kill_drops_a_quest_bag_for_each_hitting_player() {
        const HELPER: u64 = 2;
        const IDLE: u64 = 3;
        let mut world = dust_world();
        for number in [HELPER, IDLE] {
            world
                .admit(&admit_at(number, CELL_M / 2.0, true), NOW, SERVER_TIME)
                .expect("admit");
        }
        for number in [1, HELPER, IDLE] {
            world.start_quest(number, DUST_QUEST, NOW).expect("quest");
        }
        let mob = crate::mobs::mob_entity(0);
        let credit = world.mobs.get(mob).expect("mob").health.max().div_ceil(100);
        for number in [1, HELPER] {
            world.note_mob_damage(mob, number, credit);
        }
        let dust = [vec![(DUST.to_owned(), 1)]];
        world.drop_loot(mob, 1, NOW);
        assert_eq!(world.bags.items_for(1), dust, "the killer's bag");
        assert_eq!(
            world.bags.items_for(HELPER),
            dust,
            "the hitting player's own bag"
        );
        assert!(
            world.bags.items_for(IDLE).is_empty(),
            "no bag for a player with no hits"
        );
    }

    #[test]
    fn a_loot_limit_holds_back_an_item_after_its_count() {
        let mut world = limited_flint_world();
        let mob = crate::mobs::mob_entity(0);
        world.drop_loot(mob, 1, NOW);
        assert_eq!(
            world.bags.counts(),
            (1, 1),
            "the first kill drops the flint"
        );
        let shown = limit_members(&mut world, 1);
        assert_eq!(shown.len(), 1, "the bag and the count go in one member");
        assert_eq!(
            (shown[0][0].key, shown[0][0].count),
            (
                nw_formats::objectstream::lowercase_crc32(gear::tests::FLINT),
                1
            )
        );
        assert_eq!(
            shown[0][0].first_ns, shown[0][0].ends_ns,
            "at its limit the count shows its end (retail newchar entry)"
        );
        world.drop_loot(mob, 1, NOW);
        assert_eq!(
            world.bags.counts(),
            (2, 1),
            "the limit of 1 is reached: the second roll gives nothing to loot"
        );
        assert_eq!(
            limit_members(&mut world, 1).len(),
            1,
            "a roll that counted nothing sends no new count"
        );
    }

    /// The progression of a character that saved one: experience, coins, an achievement bit
    /// and the flint's count, which ends a week after the test's server time.
    fn saved_progression() -> PlayerProgression {
        const ACHIEVEMENT_BIT: u32 = 15_317;
        let counted_ns = gear::unix_ns(SERVER_TIME);
        let week_ns = u64::try_from(WEEKLY_EXPIRE_S).expect("week") * NS_PER_SECOND;
        // Still ahead of this server time, so arrival keeps the saved refresh.
        let refresh_ns = counted_ns + week_ns;
        PlayerProgression {
            experience: 1_250,
            coins: 375,
            achievements: vec![ACHIEVEMENT_BIT],
            loot_limits: vec![nw_bus::LootLimitCount {
                limit_id: gear::tests::FLINT.to_lowercase(),
                count: 1,
                counted_ns,
                ends_ns: refresh_ns,
            }],
            arena: nw_bus::PlayerArena {
                next_base_refresh_ns: refresh_ns,
                next_mutated_refresh_ns: refresh_ns,
                next_group_trial_refresh_ns: refresh_ns,
                ..nw_bus::PlayerArena::default()
            },
            masteries: BTreeMap::new(),
            attributes: Vec::new(),
            weapon_points: Vec::new(),
            travel: nw_bus::PlayerTravel::default(),
            ..PlayerProgression::default()
        }
    }

    /// Nanoseconds in one second.
    const NS_PER_SECOND: u64 = 1_000_000_000;

    #[test]
    fn a_login_keeps_the_saved_progression_and_a_save_round_takes_its_changes() {
        const JOINER: u64 = 2;
        const MORE_COINS: u64 = 25;
        let mut world = limited_flint_world();
        world.server_ms = SERVER_TIME;
        let mut admit = admit_at(JOINER, CELL_M / 2.0, true);
        admit.progression = saved_progression();
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let entity = world.player_by_number(JOINER).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!((player.experience, player.coins), (1_250, 375));
        assert_eq!(player.progression(), saved_progression());
        assert_eq!(
            limit_members(&mut world, JOINER).len(),
            1,
            "the login state lists the counts"
        );
        let unsaved = |world: &mut SimWorld| {
            world
                .positions()
                .into_iter()
                .find(|departure| departure.character == admit.character)
                .expect("departure")
                .progression
        };
        assert_eq!(unsaved(&mut world), None, "the database has it");
        world.drop_loot(crate::mobs::mob_entity(0), JOINER, NOW);
        assert_eq!(
            world.bags.counts(),
            (1, 0),
            "the saved count holds the flint back after the login"
        );
        world.world.get_mut::<Player>(entity).expect("player").coins += MORE_COINS;
        let changed = unsaved(&mut world).expect("a change");
        assert_eq!(changed.coins, 375 + MORE_COINS);
        assert_eq!(unsaved(&mut world), None, "taken once");
        let departure = world.leave(&admit.connection).expect("left");
        assert_eq!(
            departure.progression,
            Some(changed),
            "a logout saves the whole progression"
        );
    }

    /// Retail login states list the loot tracker entries of before the login
    /// (`arvaysa_empyrean_m1_first_time_4`: a bag rolled 33.3 s before it), and a looted
    /// object's lock holds while its looter is away (finding D9): a login and a handoff
    /// (both [`Player::progression`]) keep both kinds.
    #[test]
    fn a_login_keeps_the_loot_tracker_entries_and_their_locks() {
        const JOINER: u64 = 2;
        const LISTED: [u8; 16] = [0x3c; 16];
        const AWAY: [u8; 16] = [0xf7; 16];
        /// The `m_lootType` of an instanced gather object (retail `master_quest_instanced`).
        const QUEST_INSTANCED: u32 = 4;
        /// Its slice's `m_aoiRadius`.
        const RANGE_M: f32 = 100.0;
        const AHEAD_NS: u64 = 3_600 * NS_PER_SECOND;
        let looted_ns = gear::unix_ns(SERVER_TIME);
        let entry = |bag, away| nw_bus::CarriedLoot {
            bag,
            state: nw_messages::loot::LOOT_TAKEN,
            kind: QUEST_INSTANCED,
            reset_ns: looted_ns + AHEAD_NS,
            looted_ns,
            privileged: false,
            position: nw_bus::StoredPoint::of(nw_bus::Point {
                x: CELL_M / 2.0,
                y: 0.0,
                z: 0.0,
            }),
            interact_tag: 0,
            rarity: 0,
            away,
            range: Some(nw_bus::CarriedLootRange {
                radius_bits: RANGE_M.to_bits(),
                daily_reset: true,
            }),
        };
        let tracker = vec![entry(LISTED, false), entry(AWAY, true)];
        let mut world = limited_flint_world();
        world.server_ms = SERVER_TIME;
        let mut admit = admit_at(JOINER, CELL_M / 2.0, true);
        admit.progression = PlayerProgression {
            loot_tracker: tracker.clone(),
            ..saved_progression()
        };
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let entity = world.player_by_number(JOINER).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        assert!(player.loot.opened(&LISTED), "the listed lock holds");
        assert!(player.loot.opened(&AWAY), "the lock off the list holds");
        assert_eq!(player.progression().loot_tracker, tracker);
        let listed: Vec<_> = player
            .extra_members
            .iter()
            .filter_map(|member| match &member.state {
                MemberState::LootTracker(state) => state.loot.as_ref(),
                _ => None,
            })
            .flat_map(|list| list.elements.iter().map(|loot| loot.bag))
            .collect();
        assert_eq!(listed, [LISTED], "the login state lists the listed entry");
    }

    #[test]
    fn a_login_within_a_minute_selects_the_saved_option_sheathed_and_a_later_one_the_first() {
        use nw_messages::paperdoll::slot::{MAIN_HAND_OPTION_1, MAIN_HAND_OPTION_2};
        const SOON_NS: u64 = 59 * NS_PER_SECOND;
        const LATE_NS: u64 = 61 * NS_PER_SECOND;
        let kits = gear::tests::kits();
        let items = Gear::starter(&kits, gear::tests::CHARACTER, Some(gear::tests::BACKSTORY))
            .expect("starter gear")
            .carried();
        let logged_in = |away_ns: u64| {
            let mut admit = admit_at(1, CELL_M / 2.0, true);
            admit.items = Some(items.clone());
            admit.progression = PlayerProgression {
                held_weapon_option: Some(MAIN_HAND_OPTION_2),
                away_ns,
                ..saved_progression()
            };
            let world = kit_world_with(settings(MANY, MAX_PLAYERS).level, admit);
            let player = world
                .world
                .get::<Player>(world.by_connection[&connection(1)]);
            let player = player.expect("player");
            let gear = player.gear.as_ref().expect("gear");
            (
                gear.active(),
                gear.drawn(),
                player.progression().held_weapon_option,
            )
        };
        assert_eq!(
            logged_in(SOON_NS),
            (MAIN_HAND_OPTION_2, None, Some(MAIN_HAND_OPTION_2)),
            "within a minute: the option of the log out, sheathed, and saved again"
        );
        assert_eq!(
            logged_in(LATE_NS),
            (MAIN_HAND_OPTION_1, None, Some(MAIN_HAND_OPTION_1)),
            "after a minute: the first option"
        );
    }

    #[test]
    fn a_login_comes_back_with_its_saved_vitals_cooldowns_pvp_wish_turns_and_bait() {
        const JOINER: u64 = 2;
        const MANA_MILLI: u32 = 42_500;
        const STAMINA_MILLI: u32 = 30_000;
        const ABILITY: u32 = 0x5e1c_77a0;
        const ENDED_ABILITY: u32 = 0x0bad_f00d;
        const KEY: u8 = 1;
        const LEFT_MS: u64 = 12_000;
        const STONE: &str = "puzzlestone_a";
        const BAIT: &str = "FishingBaitT2";
        // A server clock some days after 2000-01-01, so the saved times before it are valid.
        const SERVER_MS: u64 = 846_118_000_000;
        let server_us = SERVER_MS * 1_000;
        let mut world = limited_flint_world();
        world.server_ms = SERVER_MS;
        world.last_now_ms = NOW;
        let mut admit = admit_at(JOINER, CELL_M / 2.0, true);
        admit.progression = PlayerProgression {
            vitals: Some(nw_bus::VitalsAtSave {
                health: 0,
                mana_milli: MANA_MILLI,
                stamina_milli: STAMINA_MILLI,
            }),
            ability_cooldowns: vec![
                nw_bus::PlayerAbilityCooldown {
                    ability: ABILITY,
                    key: KEY,
                    start_us: server_us - 3_000_000,
                    end_us: server_us + LEFT_MS * 1_000,
                },
                nw_bus::PlayerAbilityCooldown {
                    ability: ENDED_ABILITY,
                    key: 0,
                    start_us: server_us - 9_000_000,
                    end_us: server_us - 1_000_000,
                },
            ],
            pvp_wanted: true,
            cyclic_turns: BTreeMap::from([(STONE.to_owned(), 3)]),
            fishing_bait: Some(BAIT.to_owned()),
            ..saved_progression()
        };
        world.admit(&admit, NOW, SERVER_MS).expect("admit");
        let entity = world.player_by_number(JOINER).expect("player");
        let vitals = world.world.get::<Vitals>(entity).expect("vitals");
        assert_eq!(
            vitals.health.current(),
            0,
            "a player saved dead comes back dead"
        );
        assert!(vitals.fallen(), "and may respawn");
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        assert_eq!(to_milli(player.abilities.mana.current), MANA_MILLI);
        assert_eq!(to_milli(player.stamina.current()), STAMINA_MILLI);
        assert!(player.pvp_wait.is_pending() && !player.pvp_flagged);
        assert_eq!(player.cyclic_turns.get(STONE), Some(&3));
        assert_eq!(player.fishing.bait(), Some(BAIT));
        let changes = player.abilities.take_cooldown_changes();
        assert_eq!(
            changes.len(),
            1,
            "only the running cooldown comes back: {changes:?}"
        );
        assert_eq!(changes[0].0, usize::from(KEY));
        assert_eq!(changes[0].1.end_us, server_us + LEFT_MS * 1_000);
        // Once the client has the health, the save holds the same state again.
        player.health_sent = Some(0);
        let carried = player.progression();
        assert_eq!(
            carried.vitals,
            Some(nw_bus::VitalsAtSave {
                health: 0,
                mana_milli: MANA_MILLI,
                stamina_milli: STAMINA_MILLI,
            })
        );
        assert_eq!(
            carried.ability_cooldowns,
            admit.progression.ability_cooldowns[..1]
        );
        assert!(carried.pvp_wanted);
        assert_eq!(carried.cyclic_turns, admit.progression.cyclic_turns);
        assert_eq!(carried.fishing_bait.as_deref(), Some(BAIT));
    }

    #[test]
    fn a_handoff_carries_the_progression_and_the_taker_saves_it() {
        let mut old = world();
        old.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, BORDER_X + 50.0, true);
        admit.progression = saved_progression();
        old.admit(&admit, NOW, SERVER_TIME).expect("admit");
        tick(&mut old, NOW);
        let offer = tick_offer(&mut old);
        assert_eq!(
            offer.progression,
            saved_progression(),
            "the offer carries it"
        );
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let taken = new.player_by_number(1).expect("player");
        assert_eq!(
            new.world
                .get::<Player>(taken)
                .expect("player")
                .progression(),
            saved_progression(),
            "without a level change the taker keeps the carried achievements"
        );
        assert_eq!(
            new.positions()[0].progression,
            Some(saved_progression()),
            "the sender may not have saved it: the taker's first round does"
        );
        assert_eq!(new.positions()[0].progression, None);
    }

    #[test]
    fn a_handoff_s_items_and_quests_are_saved_by_the_taker_and_its_flags_stay() {
        // The sender saves nothing at a handoff: a change of the last seconds before it (the
        // tutorial's whole kit, which the tutorial never saves) is in the database only when the
        // taker's first round saves it. The client sends its PvP toggle and auto-pin setting
        // once; the taker keeps them.
        let mut old = world();
        old.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        old.admit(&admit_at(1, BORDER_X + 50.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = old.player_by_number(1).expect("player");
        {
            let mut player = old.world.get_mut::<Player>(entity).expect("player");
            player.pvp_flagged = true;
            player.auto_pin = false;
        }
        tick(&mut old, NOW);
        let offer = tick_offer(&mut old);
        assert!(
            offer.pvp_flagged && !offer.auto_pin,
            "the offer carries both"
        );
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let taken = new.player_by_number(1).expect("player");
        let player = new.world.get::<Player>(taken).expect("player");
        assert!(player.pvp_flagged, "still flagged");
        assert!(!player.auto_pin, "still no auto-pin");
        let first = new.positions().remove(0);
        assert_eq!(
            first.items, offer.items,
            "the taker's first round saves the items"
        );
        assert_eq!(first.quests, Some(offer.quests.clone()), "and the quests");
        let second = new.positions().remove(0);
        assert_eq!(
            (second.items, second.quests),
            (None, None),
            "once, until they change"
        );
    }

    #[test]
    fn the_remote_config_multiplies_experience_and_caps_the_wallet() {
        use super::encounter::Order;
        use nw_content::gameplay_config::{GameplayConfig, XpMultipliers};
        use nw_content::rewards::KillExperience;
        /// `RewardData` level 1 `KillExperience` (content bundle 25810808).
        const LEVEL_ONE_KILL: u32 = 10;
        /// Retail: 20 per tutorial kill (tutorial note, section 8).
        const RETAIL_KILL: u32 = 20;
        /// Below two quest rewards of 225 coins.
        const CAP: u64 = 300;
        let mut world = beach_world();
        let content = Arc::make_mut(&mut world.content);
        content.gameplay = GameplayConfig {
            xp: XpMultipliers {
                character: 2.0,
                progression: HashMap::new(),
            },
            wallet_cap: Some(CAP),
            ..GameplayConfig::default()
        };
        content.kill_experience = KillExperience::build([(1, i64::from(LEVEL_ONE_KILL))]);
        let wallet = |world: &SimWorld| {
            let entity = world.by_connection[&connection(1)];
            let player = world.world.get::<Player>(entity).expect("player");
            (player.coins, player.experience)
        };
        let (coins, experience) = wallet(&world);
        world.carry_out(1, vec![Order::KillExperience(1)], NOW);
        assert_eq!(wallet(&world), (coins, experience + RETAIL_KILL));
        world.fire_game_event(1, "01_skinningknife_success", NOW);
        assert_eq!(
            wallet(&world),
            ((coins + 225).min(CAP), experience + RETAIL_KILL + 2 * 275),
            "a quest reward's experience is doubled too"
        );
        world.fire_game_event(1, "01_skinningknife_success", NOW);
        assert_eq!(wallet(&world).0, CAP, "the wallet stops at its cap");
    }

    #[test]
    fn ten_thousand_kills_drop_a_bag_each_with_the_simulated_loot() {
        const KILLS: u32 = 10_000;
        const TABLE: &str = "WolfLoot";
        /// An AND entry drops when the roll reaches it: 30 % of the rolls.
        const POTION_CHANCE: f64 = 0.3;
        /// One percentage point.
        const MAX_GAP: f64 = 0.01;
        let tables = LootTables::build(LootSource {
            rows: loot_rows(TABLE, &[(gear::tests::POTION, "70000")]),
            bucket_items: Vec::new(),
        });
        let mut world = loot_world(TABLE, tables.clone());
        let entity = world.by_connection[&connection(1)];
        for _ in 0..KILLS {
            world.drop_loot(crate::mobs::mob_entity(0), 1, NOW);
            if let Some(mut player) = world.world.get_mut::<Player>(entity) {
                player.extra_members.clear();
            }
        }
        let (bags, owned) = world.bags.counts();
        assert_eq!(bags, KILLS as usize, "every kill drops a bag");
        let kill_rate = owned as f64 / f64::from(KILLS);
        // The simulator with the sim's own dice: the kills roll the same numbers.
        let mut dice = Dice::new(test_combat().seed);
        let levels = LootContext {
            enemy: Some(nw_content::loot::loot_level(TEST_LEVEL)),
            content: Some(nw_content::loot::loot_level(TEST_LEVEL)),
            player: None,
            poi: None,
            tags: &[],
            reached_limits: &[],
        };
        let simulated = (0..KILLS)
            .filter(|_| {
                !tables
                    .roll(TABLE, levels, &mut |below| dice.below(below))
                    .items
                    .is_empty()
            })
            .count();
        assert_eq!(owned, simulated, "the kills roll as the simulator does");
        assert!((kill_rate - POTION_CHANCE).abs() <= MAX_GAP, "{kill_rate}");
    }

    #[test]
    fn a_kill_rolls_its_table_at_its_types_loot_drop_chance() {
        const KILLS: u32 = 10_000;
        const TABLE: &str = "SailorLoot";
        /// The corrupted sailors' `LootDropChance` (retail: 11.1 % of 3,020 kills rolled loot).
        const DROP_CHANCE: f64 = 0.1;
        const MAX_GAP: f64 = 0.01;
        let tables = LootTables::build(LootSource {
            rows: loot_rows(TABLE, &[(gear::tests::POTION, "0")]),
            bucket_items: Vec::new(),
        });
        // The config's loot drop multiplier: 1.0 keeps the data's chance, 2.0 doubles it.
        for multiplier in [1.0, 2.0] {
            let mut world = loot_world_at(TABLE, tables.clone(), Some(DROP_CHANCE));
            world.combat.loot_drop_multiplier = multiplier;
            let entity = world.by_connection[&connection(1)];
            for _ in 0..KILLS {
                world.drop_loot(crate::mobs::mob_entity(0), 1, NOW);
                if let Some(mut player) = world.world.get_mut::<Player>(entity) {
                    player.extra_members.clear();
                }
            }
            let (bags, owned) = world.bags.counts();
            assert_eq!(bags, KILLS as usize, "every kill still drops a bag");
            let rate = owned as f64 / f64::from(KILLS);
            assert!(
                (rate - DROP_CHANCE * multiplier).abs() <= MAX_GAP,
                "multiplier {multiplier}: {rate}"
            );
        }
    }

    #[test]
    fn a_killed_mobs_bag_lists_shows_and_gives_its_items() {
        const TABLE: &str = "BoarLoot";
        const INTERACTION: u64 = 9;
        const ACCEPTED: u8 = 1;
        const REFUSED: u8 = 2;
        const TICK_MS: u64 = 33;
        let tables = LootTables::build(LootSource {
            rows: loot_rows(TABLE, &[(gear::tests::FLINT, "0")]),
            bucket_items: Vec::new(),
        });
        let mut world = loot_world(TABLE, tables);
        let who = connection(1);
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let own_states = |world: &SimWorld, messages: &[Outgoing]| -> Vec<MemberState> {
            bundle_of(messages, &who)
                .map(|bundle| groups_in(world, &who, &bundle))
                .unwrap_or_default()
                .into_iter()
                .filter(|(number, _)| *number == 1)
                .flat_map(|(_, update)| update.members)
                .map(|member| member.state)
                .collect()
        };
        let tracked = |states: &[MemberState]| -> Vec<nw_messages::TrackedLoot> {
            states
                .iter()
                .filter_map(|state| match state {
                    MemberState::LootTracker(tracker) => tracker.loot.clone(),
                    _ => None,
                })
                .flat_map(|list| list.elements)
                .collect()
        };
        let flint_in_bag = |world: &SimWorld| -> u32 {
            world
                .world
                .get::<Player>(world.by_connection[&who])
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|item| item.item_id == gear::tests::FLINT)
                .map(|item| item.quantity)
                .sum()
        };

        let killed_at = spawn_at + TICK_MS;
        world.drop_loot(crate::mobs::mob_entity(0), 1, killed_at);
        let dropped = tick(&mut world, killed_at).messages;
        let entries = tracked(&own_states(&world, &dropped));
        assert_eq!(entries.len(), 1, "the tracker lists the bag");
        assert_eq!(entries[0].state, nw_messages::LOOT_ROLLED);
        let bag = entries[0].bag;
        let cards: Vec<nw_messages::GdeMetadataReplicatedState> = bundle_of(&dropped, &who)
            .map(|bundle| groups_in(&world, &who, &bundle))
            .unwrap_or_default()
            .into_iter()
            .flat_map(|(_, update)| update.members)
            .filter_map(|member| match member.state {
                MemberState::GdeMetadata(card) => Some(card),
                _ => None,
            })
            .filter(|card| card.gde_ref == Some(bag))
            .collect();
        assert_eq!(cards.len(), 1, "the bag's card goes with the kill");

        world
            .facet_message(
                &who,
                ClientFacetMsg::SetReplicateStorage {
                    header: nw_messages::FacetHeader::of(0, 1),
                    storage: bag,
                },
                killed_at + TICK_MS,
            )
            .expect("storage");
        let shown = tick(&mut world, killed_at + TICK_MS).messages;
        let storages: Vec<([u8; nw_messages::RAW_ID_LEN], Vec<nw_messages::ItemRecord>)> =
            own_states(&world, &shown)
                .into_iter()
                .filter_map(|state| match state {
                    MemberState::GlobalStorage(storage) => storage.storages,
                    _ => None,
                })
                .flat_map(|map| match map {
                    nw_messages::keyed_list::KeyedList::Full(list) => list.elements,
                    nw_messages::keyed_list::KeyedList::Changes(changes) => {
                        panic!("the answer is whole: {changes:?}")
                    }
                })
                .collect();
        assert_eq!(storages.len(), 1);
        assert_eq!(storages[0].0, bag);
        let flint_index = gear::tests::kits()
            .item(gear::tests::FLINT)
            .expect("flint")
            .item_index;
        assert_eq!(
            storages[0]
                .1
                .iter()
                .map(|item| (item.item_index, item.quantity))
                .collect::<Vec<_>>(),
            [(flint_index, 1)]
        );

        let request = InteractionRequest {
            target: bag,
            target_entity: statics::facet_of(&bag[..8].try_into().expect("prefix")),
            interaction: INTERACTION,
            kind: LOOT_KIND,
            gatherable: None,
        };
        let opened_at = killed_at + 2 * TICK_MS;
        world.interact(&who, request, b"@ui_loot", opened_at);
        let taken = tick(&mut world, opened_at).messages;
        let answers: Vec<(u8, Vec<u8>)> = messages_to(&taken, 1)
            .into_iter()
            .filter_map(|message| match message {
                ServerMessage::InteractionValidated(answer) => Some((answer.status, answer.name)),
                _ => None,
            })
            .collect();
        assert_eq!(answers, [(ACCEPTED, b"@inv_DroppedItems".to_vec())]);
        assert_eq!(flint_in_bag(&world), 1, "the item went into the bag");
        let states = own_states(&world, &taken);
        assert_eq!(
            tracked(&states)
                .iter()
                .map(|loot| loot.state)
                .collect::<Vec<_>>(),
            [nw_messages::LOOT_TAKEN]
        );
        assert!(states.iter().any(|state| matches!(
            state,
            MemberState::GlobalStorage(storage)
                if matches!(
                    &storage.storages,
                    Some(nw_messages::keyed_list::KeyedList::Full(list)) if list.elements.is_empty()
                )
        )));

        world.interact(
            &who,
            InteractionRequest {
                interaction: INTERACTION + 1,
                ..request
            },
            &[],
            opened_at + TICK_MS,
        );
        let again = tick(&mut world, opened_at + TICK_MS).messages;
        assert!(
            messages_to(&again, 1).iter().any(|message| matches!(
                message,
                ServerMessage::InteractionValidated(answer) if answer.status == REFUSED
            )),
            "a taken bag is refused"
        );
        assert_eq!(flint_in_bag(&world), 1, "taken once");
    }

    const QUEST: &str = "Q_FetchFlint";
    const REPEATABLE_QUEST: &str = "Q_Daily";
    /// The timer of the test quests' one task, in seconds.
    const QUEST_SECONDS: f64 = 1.0;
    const QUEST_TIMER_MS: u64 = 1_000;
    /// Side quests (`Type` `Journey`).
    const SIDE_QUEST: &str = "Q_Truffles";
    const OTHER_SIDE_QUEST: &str = "Q_Honey";
    const JOURNEY: &str = "Journey";
    /// A quest whose only task is a storage interact (the vault step of `12A_MSQ_03`).
    const VAULT_QUEST: &str = "Q_Vault";
    /// A quest whose one step tracks [`QUEST`] (`TaskObjective`, as the weapon quest chains).
    const TRACKER_QUEST: &str = "Q_Tracker";
    const STORAGE_TAG: &str = "SettlementStorage";
    /// The retail Monarch's Bluffs settlement capital and the facet entity its storage
    /// interaction names (vault capture 2026-09-27).
    const SETTLEMENT_GUID: &str = "f7763200-249e-87c4-1784-526151dd3c56";
    const SETTLEMENT_FACET: u64 = 0xE0F2_6061_7543_BB93;
    const STORAGE_INTERACTION: u64 = 0x4007_a812_6cc6_f492;
    /// A town board mission (retail 3819 of `CookingProjectId_1_FishingSalmonLargeT1_1`) on the
    /// template `CM_procurer_acquire_X_items`, here with flint.
    const MISSION: &str = "CookingProjectId_1_FishingSalmonLargeT1_1";
    const MISSION_CRC: u32 = 0x469e_c58c;
    const MISSION_TEMPLATE: &str = "CM_procurer_acquire_X_items";
    /// The claim of the retail town board (territory 6): the origin of the missions taken there
    /// (retail `Hivetownboardmissions` 24.142 s).
    const MISSION_TERRITORY: u16 = 6;
    /// Another claim (territory 12).
    const OTHER_CLAIM: u16 = 12;
    /// The mission row's `AvailableTerritoryID` (territory 16).
    const ROW_TERRITORY: u16 = 16;
    const MISSION_FLINT: u32 = 3;
    /// The retail town board's raw id (board capture 2026-06-13).
    const BOARD: [u8; nw_messages::wire::RAW_ID_LEN] =
        [75, 101, 126, 26, 104, 224, 108, 159, 0, 0, 0, 0, 0, 0, 0, 0];

    /// A world with the test kits, two one-timer quests (one repeatable, both giving flint) and
    /// one player wearing its kit.
    fn quest_world() -> SimWorld {
        quest_world_with(nw_content::gameplay_config::GameplayConfig::default())
    }

    /// The quest world with the remote config keys `gameplay`.
    fn quest_world_with(gameplay: nw_content::gameplay_config::GameplayConfig) -> SimWorld {
        quest_world_of(gameplay, nw_content::interact_tags::InteractTags::default())
    }

    /// The quest world with the remote config keys `gameplay` and the level objects' interact
    /// tags `interact_tags`.
    fn quest_world_of(
        gameplay: nw_content::gameplay_config::GameplayConfig,
        interact_tags: nw_content::interact_tags::InteractTags,
    ) -> SimWorld {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        let task = |id: &str, kind: &str, children: &[&str]| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            duration: (kind == "TaskTimer").then_some(QUEST_SECONDS),
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..TaskRow::default()
        };
        let objective = |id: &str, root: &str, repeatable: bool| ObjectiveRow {
            id: id.to_owned(),
            root: root.to_owned(),
            reward_item: Some(gear::tests::FLINT.to_owned()),
            reward_quantity: Some(2),
            repeatable,
            ..ObjectiveRow::default()
        };
        let side = |id: &str| ObjectiveRow {
            kind: JOURNEY.to_owned(),
            ..objective(id, "q_root", false)
        };
        let quests = QuestBook::build(
            [
                objective(QUEST, "q_root", false),
                objective(REPEATABLE_QUEST, "q_root", true),
                side(SIDE_QUEST),
                side(OTHER_SIDE_QUEST),
                objective(VAULT_QUEST, "q_vault_root", false),
                objective(TRACKER_QUEST, "q_track_root", false),
                ObjectiveRow {
                    id: MISSION_TEMPLATE.to_owned(),
                    root: "m_root".to_owned(),
                    kind: "Mission".to_owned(),
                    ..ObjectiveRow::default()
                },
            ],
            TaskBook::new(vec![
                task("q_root", "ConsecutiveTaskContainer", &["q_wait"]),
                task("q_wait", "TaskTimer", &[]),
                task("q_vault_root", "ConsecutiveTaskContainer", &["q_vault"]),
                task("q_track_root", "ConsecutiveTaskContainer", &["q_track"]),
                TaskRow {
                    item_name: Some(QUEST.to_owned()),
                    ..task("q_track", "TaskObjective", &[])
                },
                TaskRow {
                    interact_tag: Some(STORAGE_TAG.to_owned()),
                    ..task("q_vault", "TaskInteract", &[])
                },
                task(
                    "m_root",
                    "ConsecutiveTaskContainer",
                    &["m_have", "m_return"],
                ),
                TaskRow {
                    target_qty: Some(1),
                    ..task("m_have", "TaskHaveAndReturnItems", &[])
                },
                TaskRow {
                    interact_tag: Some("ReturnToGiver".to_owned()),
                    ..task("m_return", "TaskInteract", &[])
                },
            ]),
        )
        .with_missions([crate::player_content::MissionRow {
            id: MISSION.to_owned(),
            objective: MISSION_TEMPLATE.to_owned(),
            territory: ROW_TERRITORY,
            items: Some(gear::tests::FLINT.to_owned()),
            items_count: Some(i64::from(MISSION_FLINT)),
            ..crate::player_content::MissionRow::default()
        }]);
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                quests,
                gameplay,
                interact_tags,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        tick(&mut world, NOW);
        world
    }

    /// Retail `Hivefactionquests` at 40.974 s: a faction board offers missions of the player's
    /// faction and of the board's territory, keeps them until they expire, and a take sends the
    /// element taken and starts the mission.
    #[test]
    fn a_faction_board_offers_its_missions_and_a_take_starts_one() {
        use crate::player_content::MissionRow;
        use nw_content::mission_weights::{FACTION_PVE_BUCKET, MissionWeights};
        use nw_messages::list_delta::ReplicatedList;
        const COVENANT: u8 = 3;
        const TERRITORY: u16 = 6;
        const HUNT: &str = "FM_C_Hunt_0607";
        const PROVIDER: [u8; nw_bus::MISSION_BOARD_ID_LEN] = [7; nw_bus::MISSION_BOARD_ID_LEN];
        const EXPIRATION_MS: u64 = 300_000;
        let mut world = quest_world();
        let hunt = |id: &str, faction: &str| MissionRow {
            id: id.to_owned(),
            objective: MISSION_TEMPLATE.to_owned(),
            required_faction: Some(faction.to_owned()),
            items: Some(gear::tests::FLINT.to_owned()),
            items_count: Some(1),
            goal_type: "hunt".to_owned(),
            ..MissionRow::default()
        };
        {
            let content = Arc::make_mut(&mut world.content);
            content.quests = std::mem::take(&mut content.quests).with_missions([
                hunt(HUNT, "Covenant"),
                hunt("FM_C_Hunt_0801", "Covenant"),
                hunt("FM_M_Hunt_0607", "Marauder"),
                MissionRow {
                    levels: (Some(60), None),
                    ..hunt("FM_C_Hunt_0660", "Covenant")
                },
            ]);
            content.mission_weights = MissionWeights::new([(FACTION_PVE_BUCKET, 1, "Hunt", 1)]);
        }
        let entity = world.player_by_number(1).expect("player");
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            player.faction.faction = COVENANT;
            player.territories = vec![TERRITORY];
        }
        let (expiration_ns, offers) = world.faction_offers(entity, PROVIDER, NOW);
        assert_eq!(offers.len(), 1, "its faction, its territory, its level");
        assert_eq!(
            offers[0].mission,
            nw_formats::objectstream::lowercase_crc32(HUNT)
        );
        assert!(offers[0].available);
        assert_eq!(
            world.faction_offers(entity, PROVIDER, NOW + EXPIRATION_MS - 1),
            (expiration_ns, offers.clone()),
            "the same offers until they expire"
        );
        world.take_faction_mission(1, faction_board::Taken::Index(0), NOW + 1);
        assert!(
            world
                .quests_of_player(1)
                .iter()
                .any(|quest| quest.def.id == HUNT),
            "the mission runs"
        );
        let player = world.world.get::<Player>(entity).expect("player");
        let change = player
            .extra_members
            .iter()
            .rev()
            .find_map(|member| match &member.state {
                MemberState::ObjectiveInteractor(state) => state.missions.clone(),
                _ => None,
            })
            .expect("the board's change");
        let ReplicatedList::Changes(changes) = change else {
            panic!("the taken element alone: {change:?}");
        };
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].index, 0);
        assert!(!changes[0].value.available && changes[0].value.taken_at_ns > 0);
        assert_eq!(changes[0].value.instance, offers[0].instance);
        let (_, later) = world.faction_offers(entity, PROVIDER, NOW + EXPIRATION_MS);
        assert_ne!(
            later.first().map(|offer| offer.instance),
            Some(offers[0].instance),
            "new offers after the expiration"
        );
    }

    fn flint_of(world: &mut SimWorld) -> u32 {
        world
            .departures()
            .pop()
            .and_then(|departure| departure.items)
            .unwrap_or_default()
            .iter()
            .filter(|stack| stack.item_id == gear::tests::FLINT)
            .map(|stack| stack.quantity)
            .sum()
    }

    #[test]
    fn a_quest_object_s_detection_sphere_sets_off_its_event_for_a_player_on_the_quest() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook, QuestObjects};
        use nw_content::gathering::DetectionSpheres;
        use nw_formats::objectstream::lowercase_crc32;
        use nw_world::records::GatherablePoint;
        /// Retail `9401_befriendhorse`: the torch, its game event and its sphere (build 25810808).
        const TORCH: &str = "94_BeastTorch";
        const TORCH_EVENT: &str = "94_BeastTorch_interact";
        const TORCH_RADIUS_M: f32 = 9.0;
        const TORCH_QUEST: &str = "q_torch";
        /// The torch stands 20 m east of the player's admit place.
        const TORCH_X: f32 = CELL_M / 2.0 + 20.0;
        /// 8.9 m from the torch, as the retail player at 133.69 s.
        const INSIDE_X: f32 = TORCH_X - 8.9;
        const TICK_MS: u64 = 33;
        let task = |id: &str, kind: &str, children: &[&str]| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..TaskRow::default()
        };
        let quests = QuestBook::build(
            [ObjectiveRow {
                id: TORCH_QUEST.to_owned(),
                root: "t_root".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                task("t_root", "ConsecutiveTaskContainer", &["t_torch"]),
                TaskRow {
                    kill_enemy_type: Some("94_BeastTorch_Interact".to_owned()),
                    target_qty: Some(1),
                    ..task("t_torch", "TaskGameEvent", &[])
                },
            ]),
        );
        let gatherables = Gatherables::build([Gatherable {
            id: TORCH.to_owned(),
            gather_ms: 4_000,
            respawn_ms: (10_000, 15_000),
            loot_table: None,
            loot_container: true,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: Some(TORCH_EVENT.to_owned()),
            action: None,
            fragment: None,
        }]);
        let quest_objects = QuestObjects::build(
            &[GatherablePoint {
                gatherable_id: lowercase_crc32(TORCH),
                position: [TORCH_X, 10.0, 50.0],
                ..GatherablePoint::default()
            }],
            &gatherables,
            &DetectionSpheres::build([(TORCH.to_owned(), TORCH_RADIUS_M)]),
            &HashSet::from([TORCH_EVENT.to_lowercase()]),
            &[],
        );
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                quests,
                gatherables,
                quest_objects,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        tick(&mut world, NOW);
        world.start_quest(1, TORCH_QUEST, NOW).expect("start");
        tick(&mut world, NOW + TICK_MS);
        let torch_done = |world: &SimWorld| world.quests_of_player(1)[0].run.is_done("t_torch");
        assert!(!torch_done(&world), "20 m away: outside the sphere");
        let entity = world.by_connection[&connection(1)];
        let inside = Position {
            x: INSIDE_X,
            y: 10.0,
            z: 50.0,
        };
        world.place_player(entity, inside, None, Placement::Stand, NOW + TICK_MS);
        tick(&mut world, NOW + 2 * TICK_MS);
        assert!(
            torch_done(&world),
            "the way into the sphere set off the torch's event"
        );
    }

    #[test]
    fn a_quest_s_success_event_counts_for_another_quest() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        /// Retail `09A_S5_SavePrivateer` waits for the success event of the quest before it.
        const SUCCESS: &str = "09A_S5_Success";
        let task = |id: &str, kind: &str, children: &[&str]| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..TaskRow::default()
        };
        let quests = QuestBook::build(
            [
                ObjectiveRow {
                    id: "q_first".to_owned(),
                    root: "t_first".to_owned(),
                    success_event: Some(SUCCESS.to_owned()),
                    ..ObjectiveRow::default()
                },
                ObjectiveRow {
                    id: "q_after".to_owned(),
                    root: "t_after".to_owned(),
                    ..ObjectiveRow::default()
                },
            ],
            TaskBook::new(vec![
                task("t_first", "ConsecutiveTaskContainer", &[]),
                task("t_after", "ConsecutiveTaskContainer", &["t_wait"]),
                TaskRow {
                    kill_enemy_type: Some(SUCCESS.to_owned()),
                    target_qty: Some(1),
                    ..task("t_wait", "TaskGameEvent", &[])
                },
            ]),
        );
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                quests,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        tick(&mut world, NOW);
        world.start_quest(1, "q_after", NOW).expect("start");
        world.start_quest(1, "q_first", NOW).expect("start");
        world.complete_quest(1, "q_first");
        let after = world
            .quests_of_player(1)
            .iter()
            .find(|quest| quest.def.id == "q_after")
            .expect("the quest after");
        assert!(after.run.is_done("t_wait"), "the success event counted");
    }

    /// A made-up hollow: its territory, its POI tag and the half side of its square shape, and
    /// the x of a login inside it.
    const HOLLOW: u16 = 40_913;
    const HOLLOW_POI: &str = "mossy_hollow";
    const HOLLOW_HALF_M: f32 = 30.0;
    const HOLLOW_X: f32 = CELL_M / 2.0;

    /// A sim whose quest `q_hollow` waits for a wolf killed in the hollow, with player 1 logged
    /// in at `login_x` and the quest started; no area call is sent.
    fn hollow_quest_world(login_x: f32) -> SimWorld {
        use nw_content::poi_tags::PoiTags;

        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use crate::territory_map::TerritoryMap;
        use crate::territory_map::tests::square;
        const TICK_MS: u64 = 33;
        let task = |id: &str, kind: &str, children: &[&str]| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..TaskRow::default()
        };
        let quests = QuestBook::build(
            [ObjectiveRow {
                id: "q_hollow".to_owned(),
                root: "t_hollow".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                task("t_hollow", "ConsecutiveTaskContainer", &["t_wolf"]),
                TaskRow {
                    kill_enemy_type: Some("Wolf".to_owned()),
                    target_qty: Some(1),
                    poi_tag: Some(HOLLOW_POI.to_owned()),
                    enforce_location: true,
                    ..task("t_wolf", "TaskKillContribution", &[])
                },
            ]),
        );
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                quests,
                poi_tags: PoiTags::build([(u32::from(HOLLOW), HOLLOW_POI.to_owned())]),
                territory_map: TerritoryMap::build(
                    vec![square(HOLLOW, [HOLLOW_X, 10.0, 50.0], HOLLOW_HALF_M)],
                    [],
                ),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        world
            .admit(&admit_at(1, login_x, true), NOW, SERVER_TIME)
            .expect("admit");
        tick(&mut world, NOW);
        world.start_quest(1, "q_hollow", NOW).expect("start");
        tick(&mut world, NOW + TICK_MS);
        let wolf = crate::objectives::Event::Killed {
            vitals_id: "Wolf_Grey",
            categories: &[],
            spawn_categories: &[],
        };
        world.quest_event(1, wolf, NOW + 2 * TICK_MS);
        world
    }

    /// The territories of player 1 and whether its hollow kill counted.
    fn hollow_kill(world: &mut SimWorld) -> (Vec<u16>, bool) {
        let territories = world
            .player_by_number(1)
            .and_then(|entity| world.world.get::<Player>(entity))
            .map(|player| player.territories.clone())
            .expect("player");
        (
            territories,
            world.quests_of_player(1)[0].run.is_done("t_wolf"),
        )
    }

    #[test]
    fn an_area_bound_kill_counts_after_a_login_inside_the_area_with_no_entry_call() {
        let mut world = hollow_quest_world(HOLLOW_X);
        assert_eq!(hollow_kill(&mut world), (vec![HOLLOW], true));
    }

    #[test]
    fn an_area_bound_kill_outside_the_polygon_does_not_count() {
        let mut world = hollow_quest_world(HOLLOW_X + HOLLOW_HALF_M + 1.0);
        assert_eq!(hollow_kill(&mut world), (Vec::new(), false));
    }

    #[test]
    fn a_food_s_status_effect_fires_its_game_event_for_the_quest() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::item_rules::Consumable;
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        use nw_formats::objectstream::lowercase_crc32;
        /// Retail mount food (build 25810808): `MountConsum_GruelT0` adds this effect, whose
        /// `GameEventID` the step `9401_TutorialFood` counts.
        const FOOD_EFFECT: &str = "Status_Mount_GrantRidingXP_Small";
        const FOOD_EVENT: &str = "Mount_GrantRidingXP_Small";
        const FOOD_QUEST: &str = "q_feed";
        let task = |id: &str, kind: &str, children: &[&str]| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..TaskRow::default()
        };
        let quests = QuestBook::build(
            [ObjectiveRow {
                id: FOOD_QUEST.to_owned(),
                root: "t_root".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                task("t_root", "ConsecutiveTaskContainer", &["t_feed"]),
                TaskRow {
                    kill_enemy_type: Some(FOOD_EVENT.to_owned()),
                    target_qty: Some(1),
                    ..task("t_feed", "TaskGameEvent", &[])
                },
            ]),
        );
        let status_effects = StatusEffectRules::build(StatusEffectSource {
            effects: vec![EffectSourceRow {
                status_id: FOOD_EFFECT.to_owned(),
                game_event: Some(FOOD_EVENT.to_owned()),
                ..EffectSourceRow::default()
            }],
            ..StatusEffectSource::default()
        });
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                quests,
                status_effects,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        tick(&mut world, NOW);
        world.start_quest(1, FOOD_QUEST, NOW).expect("start");
        let entity = world.by_connection[&connection(1)];
        let food = Consumable {
            id: "MountConsum_GruelT0".to_owned(),
            cooldown: None,
            effects: Vec::new(),
            disabled_in_combat: false,
            status_effects: vec![lowercase_crc32(FOOD_EFFECT)],
            potency: 1.0,
            duration_override_ms: None,
            use_tag: None,
            mount_only: false,
            required_inactive_limit: None,
            remove_categories: Vec::new(),
        };
        world.add_consumable_effects(entity, &food, NOW);
        assert!(
            world.quests_of_player(1)[0].run.is_done("t_feed"),
            "the food's effect fired its game event"
        );
    }

    /// Retail held effects at the top level (zero-based 69): the food effect with a
    /// `PotencyPerLevel` (`SpringtideBloom_SpringtideCrumble`, 0.7385, `MODConstitution` 1) held
    /// 51.96875 (1 + 69 x 0.7385 as a half float), the `FoodRecoveryT3` of the same food 1.
    #[test]
    fn a_food_effect_with_a_potency_per_level_scales_with_its_user() {
        use nw_content::character_points::{ATTRIBUTE_COUNT, CONSTITUTION};
        use nw_content::item_rules::Consumable;
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        use nw_formats::objectstream::lowercase_crc32;
        const SCALED: &str = "SpringtideBloom_SpringtideCrumble";
        const PLAIN: &str = "FoodRecoveryT3";
        const PER_LEVEL: f64 = 0.7385;
        const ONE_POINT: i64 = 1;
        const PLAIN_ATTRIBUTE: usize = 1;
        const TOP_LEVEL: i64 = 69;
        /// 1 + 69 x 0.7385 = 51.96, rounded.
        const SCALED_POINTS: u32 = 52;
        const PLAIN_POINTS: u32 = 1;
        /// The food's `StatusEffectMod` (none: plain).
        const FOOD_POTENCY: f64 = 1.0;
        let attribute = |index: usize| {
            let mut mods = [None; ATTRIBUTE_COUNT];
            mods[index] = Some(ONE_POINT);
            mods
        };
        let constitution = CONSTITUTION as usize;
        let status_effects = StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                EffectSourceRow {
                    status_id: SCALED.to_owned(),
                    potency_per_level: Some(PER_LEVEL),
                    attribute_mods: attribute(constitution),
                    ..EffectSourceRow::default()
                },
                EffectSourceRow {
                    status_id: PLAIN.to_owned(),
                    attribute_mods: attribute(PLAIN_ATTRIBUTE),
                    ..EffectSourceRow::default()
                },
            ],
            ..StatusEffectSource::default()
        });
        let progression = Progression::build(
            (0..=TOP_LEVEL).map(|level| (level, level)),
            std::iter::empty(),
            std::iter::empty::<(&str, i64)>(),
        );
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                status_effects,
                progression,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        tick(&mut world, NOW);
        let entity = world.by_connection[&connection(1)];
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .experience = u32::try_from(TOP_LEVEL).expect("experience");
        let food = Consumable {
            id: "SBConsumable_SpringtideCrumble".to_owned(),
            cooldown: None,
            effects: Vec::new(),
            disabled_in_combat: false,
            status_effects: vec![lowercase_crc32(SCALED), lowercase_crc32(PLAIN)],
            potency: FOOD_POTENCY,
            duration_override_ms: None,
            use_tag: None,
            mount_only: false,
            required_inactive_limit: None,
            remove_categories: Vec::new(),
        };
        world.add_consumable_effects(entity, &food, NOW);
        let player = world.world.get::<Player>(entity).expect("player");
        let rules = &world.content.status_effects;
        assert_eq!(
            player.status_effects.attribute_bonus(rules, constitution),
            SCALED_POINTS
        );
        assert_eq!(
            player
                .status_effects
                .attribute_bonus(rules, PLAIN_ATTRIBUTE),
            PLAIN_POINTS,
            "an effect without a potency per level keeps the food's potency"
        );
    }

    #[test]
    fn a_quest_starts_runs_out_gives_its_reward_and_is_done() {
        let mut world = quest_world();
        assert_eq!(
            world.start_quest(1, "NoSuchQuest", NOW),
            Err(QuestRefusal::NoQuest)
        );
        assert_eq!(world.start_quest(1, "q_fetchflint", NOW), Ok(()));
        assert_eq!(
            world.start_quest(1, QUEST, NOW),
            Err(QuestRefusal::Active),
            "not twice at once"
        );
        let saved = world.positions()[0]
            .quests
            .clone()
            .expect("a start is saved");
        assert_eq!(saved.active.first().map(|(id, _)| id.as_str()), Some(QUEST));
        assert_eq!(world.positions()[0].quests, None, "taken once");
        world.tick_quests(NOW + QUEST_TIMER_MS);
        assert_eq!(flint_of(&mut world), 2, "the reward is in the bag");
        let done = world.positions()[0]
            .quests
            .clone()
            .expect("the end is saved");
        assert!(done.active.is_empty());
        assert_eq!(done.done, [QUEST]);
        assert_eq!(world.start_quest(1, QUEST, NOW), Err(QuestRefusal::Done));
        assert_eq!(world.start_quest(1, REPEATABLE_QUEST, NOW), Ok(()));
    }

    /// A `Daily` repeatable quest finished at the retail time of `0699_0101_Barkimedes_v2`
    /// (2026-06-13 16:49:22 UTC, an EU Central server) cools down until the daily reset
    /// (2026-06-14 03:00 UTC): it is refused before, its `AchievementId` clears at the reset, and
    /// the cooldown goes with a save and a handoff ([`quest_cooldowns`]).
    #[test]
    fn a_daily_repeatable_quest_cools_down_until_the_daily_reset() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::achievements::AchievementIndexes;
        use nw_content::generated::ScheduleData;
        use nw_content::loot_limits::{LootLimitRules, LootLimits};
        use nw_content::resets::{ResetClock, ServerRegion};
        use nw_content::schedules::Schedules;
        const DAILY: &str = "Daily";
        const DONE_MARK: &str = "Q_Daily_Done";
        const DONE_BIT: u32 = 100;
        /// The server times (ms since 2000-01-01) of the completion and of the reset.
        const DONE_SERVER_MS: u64 = 834_684_562_000;
        const RESET_SERVER_MS: u64 = 834_721_200_000;
        const RESET_UNIX_MS: u64 = 1_781_406_000_000;
        let mut world = quest_world();
        let content = Arc::make_mut(&mut world.content);
        content.achievements = AchievementIndexes::build([(DONE_MARK.to_owned(), DONE_BIT)]);
        content.quests = QuestBook::build(
            [ObjectiveRow {
                id: REPEATABLE_QUEST.to_owned(),
                root: "d_root".to_owned(),
                repeatable: true,
                achievement: Some(DONE_MARK.to_owned()),
                schedule: Some(DAILY.to_owned()),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                TaskRow {
                    task_id: "d_root".to_owned(),
                    kind: "ConsecutiveTaskContainer".to_owned(),
                    sub_tasks: vec!["d_wait".to_owned()],
                    ..TaskRow::default()
                },
                TaskRow {
                    task_id: "d_wait".to_owned(),
                    kind: "TaskTimer".to_owned(),
                    duration: Some(QUEST_SECONDS),
                    ..TaskRow::default()
                },
            ]),
        );
        content.schedules = Schedules::build(
            &[ScheduleData {
                comments: None,
                end_date: None,
                end_weekday: None,
                main_menu_coat_override: None,
                main_menu_override: None,
                schedule_id: DAILY.to_owned(),
                scheduled_quest_description: None,
                start_date: Some("*-*-*TDailyCooldown".to_owned()),
                start_weekday: None,
                utc: None,
            }],
            &[],
        );
        content.loot_limits = Some(LootLimitRules {
            limits: LootLimits::default(),
            clock: ResetClock {
                region: ServerRegion::EuCentral,
            },
        });
        world.achievement_rules = AchievementRules::of(
            &world.content.achievements,
            &world.content.archetype_unlocks,
        );
        world.server_ms = DONE_SERVER_MS;
        let entity = world.player_by_number(1).expect("player");
        let has_mark = |world: &SimWorld| {
            world.world.get::<Player>(entity).is_some_and(|player| {
                player
                    .flow
                    .has_achievement(&world.achievement_rules, DONE_MARK)
            })
        };
        world.start_quest(1, REPEATABLE_QUEST, NOW).expect("start");
        world.tick_quests(NOW + QUEST_TIMER_MS);
        assert!(has_mark(&world), "set at the completion");
        let saved = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests)
            .expect("quests");
        assert_eq!(
            saved.cooldowns,
            [(REPEATABLE_QUEST.to_owned(), RESET_UNIX_MS)],
            "a save and a handoff carry it"
        );
        world.server_ms = RESET_SERVER_MS - 1;
        world.quest_cooldowns_due();
        assert_eq!(
            world.start_quest(1, REPEATABLE_QUEST, NOW),
            Err(QuestRefusal::Cooldown)
        );
        assert!(has_mark(&world), "kept until the reset");
        world.server_ms = RESET_SERVER_MS;
        world.quest_cooldowns_due();
        assert!(!has_mark(&world), "clear at the reset");
        assert_eq!(world.start_quest(1, REPEATABLE_QUEST, NOW), Ok(()));
    }

    /// A GM reset (`!questreset`) takes a done quest off the done list and clears the
    /// achievements of the quest and of its unlock step, so the quest starts again from its
    /// first step; a running quest leaves the running quests; a quest never taken is refused.
    #[test]
    fn a_reset_quest_starts_again_without_its_achievements() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::achievements::AchievementIndexes;
        const RESET_QUEST: &str = "Q_Reset";
        const DONE_MARK: &str = "Q_Reset_Done";
        const STEP_MARK: &str = "Q_Reset_Step";
        const FIRST_BIT: u32 = 100;
        let mut world = quest_world();
        let content = Arc::make_mut(&mut world.content);
        content.achievements = AchievementIndexes::build(
            (FIRST_BIT..)
                .zip([DONE_MARK, STEP_MARK])
                .map(|(bit, id)| (id.to_owned(), bit)),
        );
        let task = |id: &str, kind: &str| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            ..TaskRow::default()
        };
        content.quests = QuestBook::build(
            [ObjectiveRow {
                id: RESET_QUEST.to_owned(),
                root: "r_root".to_owned(),
                achievement: Some(DONE_MARK.to_owned()),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                TaskRow {
                    sub_tasks: vec!["r_unlock".to_owned(), "r_wait".to_owned()],
                    ..task("r_root", "ConsecutiveTaskContainer")
                },
                TaskRow {
                    item_name: Some(STEP_MARK.to_owned()),
                    ..task("r_unlock", "TaskUnlockAchievement")
                },
                TaskRow {
                    duration: Some(QUEST_SECONDS),
                    ..task("r_wait", "TaskTimer")
                },
            ]),
        );
        world.achievement_rules = AchievementRules::of(
            &world.content.achievements,
            &world.content.archetype_unlocks,
        );
        let entity = world.player_by_number(1).expect("player");
        let has = |world: &SimWorld, achievement: &str| {
            world.world.get::<Player>(entity).is_some_and(|player| {
                player
                    .flow
                    .has_achievement(&world.achievement_rules, achievement)
            })
        };
        let done = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .map(|player| player.done_quests.clone())
                .unwrap_or_default()
        };
        assert_eq!(
            world.reset_quest(1, RESET_QUEST),
            Err(QuestRefusal::NotTaken)
        );
        assert_eq!(
            world.reset_quest(1, "NoSuchQuest"),
            Err(QuestRefusal::NoQuest)
        );
        world.start_quest(1, RESET_QUEST, NOW).expect("start");
        assert!(has(&world, STEP_MARK), "the unlock step ran");
        world.tick_quests(NOW + QUEST_TIMER_MS);
        assert!(has(&world, DONE_MARK));
        assert_eq!(done(&world), [RESET_QUEST]);
        assert_eq!(
            world.start_quest(1, RESET_QUEST, NOW + QUEST_TIMER_MS),
            Err(QuestRefusal::Done)
        );
        assert_eq!(world.reset_quest(1, RESET_QUEST), Ok(()));
        assert!(done(&world).is_empty());
        assert!(!has(&world, DONE_MARK) && !has(&world, STEP_MARK));
        let saved = world.positions()[0]
            .quests
            .clone()
            .expect("the reset is saved");
        assert!(saved.done.is_empty() && saved.active.is_empty());
        world
            .start_quest(1, RESET_QUEST, NOW + QUEST_TIMER_MS)
            .expect("taken again");
        assert_eq!(world.reset_quest(1, RESET_QUEST), Ok(()), "a running one");
        assert!(world.quests_of_player(1).is_empty());
        assert!(!has(&world, STEP_MARK));
        assert_eq!(
            world.start_quest(1, RESET_QUEST, NOW + QUEST_TIMER_MS),
            Ok(())
        );
    }

    #[test]
    fn an_objective_task_starts_its_quest_and_ends_with_it() {
        let mut world = quest_world();
        world.start_quest(1, TRACKER_QUEST, NOW).expect("tracker");
        let saved = world.positions()[0].quests.clone().expect("saved");
        let running: Vec<&str> = saved.active.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            running,
            [TRACKER_QUEST, QUEST],
            "the step started its quest"
        );
        world.tick_quests(NOW + QUEST_TIMER_MS);
        world.tick_quests(NOW + QUEST_TIMER_MS + 1);
        let done = world.positions()[0].quests.clone().expect("the ends");
        assert!(done.active.is_empty(), "both ended: {:?}", done.active);
        assert_eq!(done.done, [QUEST, TRACKER_QUEST]);
    }

    #[test]
    fn an_objective_task_of_a_quest_done_before_is_done_at_once() {
        let mut world = quest_world();
        world.start_quest(1, QUEST, NOW).expect("main");
        world.tick_quests(NOW + QUEST_TIMER_MS);
        world
            .start_quest(1, TRACKER_QUEST, NOW + QUEST_TIMER_MS)
            .expect("tracker");
        world.tick_quests(NOW + QUEST_TIMER_MS + 1);
        let done = world.positions()[0].quests.clone().expect("the ends");
        assert!(done.active.is_empty(), "{:?}", done.active);
        assert_eq!(done.done, [QUEST, TRACKER_QUEST]);
    }

    #[test]
    fn a_player_runs_many_quests_and_each_ends_on_its_own() {
        let mut world = quest_world();
        world.start_quest(1, QUEST, NOW).expect("main");
        world.accept_quest(1, SIDE_QUEST, None, NOW).expect("side");
        world
            .accept_quest(1, OTHER_SIDE_QUEST, None, NOW)
            .expect("other side");
        let saved = world.positions()[0].quests.clone().expect("saved");
        let running: Vec<&str> = saved.active.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(running, [QUEST, SIDE_QUEST, OTHER_SIDE_QUEST]);
        world.tick_quests(NOW + QUEST_TIMER_MS);
        assert_eq!(flint_of(&mut world), 6, "three rewards");
        let done = world.positions()[0].quests.clone().expect("the ends");
        assert!(done.active.is_empty());
        assert_eq!(done.done.len(), 3);
    }

    #[test]
    fn a_full_journal_refuses_an_accept_but_never_a_chain_start() {
        let layer = serde_json::json!({"javelin": {"objectives-max-journey": 1}});
        let stack =
            nw_content::gameplay_config::KeyStack::merge([layer.as_object().expect("object")]);
        let mut world = quest_world_with(
            nw_content::gameplay_config::GameplayConfig::from_stack(&stack).expect("keys"),
        );
        world
            .accept_quest(1, SIDE_QUEST, None, NOW)
            .expect("the first side quest");
        assert_eq!(
            world.accept_quest(1, OTHER_SIDE_QUEST, None, NOW),
            Err(QuestRefusal::Full),
            "a second Journey is over the limit of 1"
        );
        assert_eq!(
            world.accept_quest(1, QUEST, None, NOW),
            Ok(()),
            "a quest of another kind has its own limit"
        );
        assert_eq!(
            world.start_quest(1, OTHER_SIDE_QUEST, NOW),
            Ok(()),
            "the next step of a chain starts even with a full journal"
        );
    }

    #[test]
    fn an_inn_check_in_on_the_open_s_interaction_id_is_answered_once() {
        use travel::kind::{OPEN_INN, SET_SPAWN_POINT};
        /// Retail `12a_msq_02_inntutorial`: the inn's open and its check in carry one id.
        const INN_INTERACTION: u64 = 16_624_921_653_968_059_714;
        const INN: [u8; nw_messages::wire::RAW_ID_LEN] = [0x23; nw_messages::wire::RAW_ID_LEN];
        let mut world = world();
        let who = connection(1);
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let request = |kind| InteractionRequest {
            target: INN,
            target_entity: nw_messages::facet_of_raw_id(&INN),
            interaction: INN_INTERACTION,
            kind,
            gatherable: None,
        };
        for kind in [OPEN_INN, OPEN_INN, SET_SPAWN_POINT, SET_SPAWN_POINT] {
            world.interact(&who, request(kind), b"@inn", spawn_at);
        }
        let answered: Vec<u8> = messages_to(&tick(&mut world, spawn_at + 1).messages, 1)
            .into_iter()
            .filter_map(|message| match message {
                ServerMessage::InteractionValidated(answer) => Some(answer.kind),
                _ => None,
            })
            .collect();
        assert_eq!(answered, [OPEN_INN, SET_SPAWN_POINT]);
    }

    #[test]
    fn a_storage_interact_ends_the_vault_step_when_the_interaction_ends() {
        let storage = [STORAGE_TAG.to_owned()];
        let tags = nw_content::interact_tags::InteractTags::build(
            &HashMap::new(),
            [(SETTLEMENT_GUID, None, storage.as_slice())],
            [],
        );
        let mut world =
            quest_world_of(nw_content::gameplay_config::GameplayConfig::default(), tags);
        world.start_quest(1, VAULT_QUEST, NOW).expect("start");
        let who = connection(1);
        let request = InteractionRequest {
            target: [0; nw_messages::wire::RAW_ID_LEN],
            target_entity: SETTLEMENT_FACET,
            interaction: STORAGE_INTERACTION,
            kind: item_calls::OPEN_STORAGE_KIND,
            gatherable: None,
        };
        world.interact(&who, request, b"@ui_global_storage", NOW);
        assert_eq!(
            world.quests_of_player(1).len(),
            1,
            "the step waits for the interaction's end"
        );
        let cancel = ClientFacetMsg::CancelInteraction {
            header: nw_messages::FacetHeader::of(0, 1),
            target: [0; nw_messages::wire::RAW_ID_LEN],
            target_entity: SETTLEMENT_FACET,
            interaction: STORAGE_INTERACTION,
        };
        world.facet_message(&who, cancel, NOW).expect("cancel");
        assert!(
            world.quests_of_player(1).is_empty(),
            "the vault step ended the quest"
        );
        assert_eq!(flint_of(&mut world), 2, "its reward");
    }

    #[test]
    fn a_video_interact_is_taken_and_its_tag_counts_when_the_video_ends() {
        /// A spawned object with the tag (retail: the Galahad journal of `99B_MSQ_02`).
        const JOURNAL: u64 = 0x64bb_0ef5_075c_f8fb;
        let journal = [STORAGE_TAG.to_owned()];
        let tags = nw_content::interact_tags::InteractTags::build(
            &HashMap::new(),
            [],
            [(JOURNAL, "", journal.as_slice())],
        );
        let mut world =
            quest_world_of(nw_content::gameplay_config::GameplayConfig::default(), tags);
        world.start_quest(1, VAULT_QUEST, NOW).expect("start");
        let who = connection(1);
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        let request = InteractionRequest {
            target: [0; nw_messages::wire::RAW_ID_LEN],
            target_entity: JOURNAL,
            interaction: STORAGE_INTERACTION,
            kind: PLAY_CINEMATIC_VIDEO_KIND,
            gatherable: None,
        };
        world.interact(&who, request, b"", NOW + OWN_CARD_DELAY_MS);
        let answered: Vec<(u8, u8)> =
            messages_to(&tick(&mut world, NOW + OWN_CARD_DELAY_MS + 1).messages, 1)
                .into_iter()
                .filter_map(|message| match message {
                    ServerMessage::InteractionValidated(answer) => {
                        Some((answer.kind, answer.status))
                    }
                    _ => None,
                })
                .collect();
        assert_eq!(
            answered,
            [(PLAY_CINEMATIC_VIDEO_KIND, INTERACTION_ACCEPTED)],
            "retail takes the video interaction at once"
        );
        assert_eq!(world.quests_of_player(1).len(), 1, "the video plays");
        let cancel = ClientFacetMsg::CancelInteraction {
            header: nw_messages::FacetHeader::of(0, 1),
            target: [0; nw_messages::wire::RAW_ID_LEN],
            target_entity: JOURNAL,
            interaction: STORAGE_INTERACTION,
        };
        world
            .facet_message(&who, cancel, NOW + OWN_CARD_DELAY_MS + 2)
            .expect("cancel");
        assert!(
            world.quests_of_player(1).is_empty(),
            "the step ends at the video's end"
        );
    }

    #[test]
    fn the_plan_of_a_storage_step_names_the_storage_and_its_place() {
        use nw_content::gathering::FACET_FREE_BITS;
        let storage = [STORAGE_TAG.to_owned()];
        let tags = nw_content::interact_tags::InteractTags::build(
            &HashMap::new(),
            [(SETTLEMENT_GUID, None, storage.as_slice())],
            [],
        )
        .with_places([(SETTLEMENT_GUID, [9024.0, 4102.0, 101.0])], []);
        let mut world =
            quest_world_of(nw_content::gameplay_config::GameplayConfig::default(), tags);
        world.start_quest(1, VAULT_QUEST, NOW).expect("start");
        assert_eq!(
            world.quest_plan_lines(1, VAULT_QUEST),
            [format!(
                "plan q_vault use {STORAGE_TAG} {:016x} 1 at 9024.0 4102.0 101.0",
                SETTLEMENT_FACET & !FACET_FREE_BITS
            )],
            "a player opens the nearest storage and closes it"
        );
    }

    /// Player 1, in claim `claim`, opens the town board and takes [`MISSION`]: its journal
    /// record.
    fn take_town_mission(world: &mut SimWorld, claim: u16) -> nw_messages::ObjectiveRecord {
        use nw_messages::{FacetHeader, ObjectiveInteractorClientMsg};
        let who = connection(1);
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .territories = vec![claim];
        let board = InteractionRequest {
            target: BOARD,
            target_entity: nw_messages::facet_of_raw_id(&BOARD),
            interaction: STORAGE_INTERACTION,
            kind: nw_messages::client_input::TOWN_BOARD_KIND,
            gatherable: None,
        };
        world.interact(&who, board, nw_messages::client_input::TOWN_BOARD_NAME, NOW);
        let take = ObjectiveInteractorClientMsg::SelectCommunityGoal {
            header: FacetHeader::of(0, 1),
            mission: MISSION_CRC,
            project: 0,
        };
        world.board_call(&who, take, NOW);
        world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.quest.as_ref().map(QuestTracker::first_state))
            .and_then(|state| state.active)
            .and_then(|active| active.elements.first().cloned())
            .expect("the record")
    }

    #[test]
    fn a_town_board_mission_runs_its_template_and_ends_at_its_turn_in() {
        use nw_messages::{FacetHeader, ObjectiveInteractorClientMsg};
        let mut world = quest_world();
        let who = connection(1);
        let record = take_town_mission(&mut world, MISSION_TERRITORY);
        let running: Vec<&str> = world
            .quests_of_player(1)
            .iter()
            .map(|quest| quest.def.id.as_str())
            .collect();
        assert_eq!(running, [MISSION], "the mission runs under its own id");
        let entity = world.player_by_number(1).expect("player");
        assert_eq!(
            record.objective,
            nw_formats::objectstream::lowercase_crc32(MISSION_TEMPLATE)
        );
        assert_eq!(record.mission, MISSION_CRC);
        assert_eq!(record.destination, BOARD);
        assert_eq!(record.origin_territory, MISSION_TERRITORY);
        assert!(record.accept_time > 0);
        world.give_loot(
            1,
            vec![(gear::tests::FLINT.to_owned(), MISSION_FLINT)],
            ItemReason::GmGive,
            NOW,
        );
        world.tick_quests(NOW);
        let instance = world
            .world
            .get::<Player>(entity)
            .and_then(|player| {
                player
                    .quest
                    .as_ref()
                    .map(|journal| journal.instance(MISSION))
            })
            .expect("instance");
        let turn_in = ObjectiveInteractorClientMsg::CompleteObjective {
            header: FacetHeader::of(0, 1),
            instance,
        };
        world.board_call(&who, turn_in, NOW);
        assert!(world.quests_of_player(1).is_empty(), "the turn-in ends it");
        assert_eq!(flint_of(&mut world), 0, "its items go back");
    }

    #[test]
    fn a_town_mission_names_the_claim_of_its_board_as_origin() {
        let mut world = quest_world();
        let record = take_town_mission(&mut world, OTHER_CLAIM);
        assert_eq!(record.mission, MISSION_CRC);
        assert_eq!(
            record.origin_territory, OTHER_CLAIM,
            "the board's claim, whatever claim the row names"
        );
    }

    #[test]
    fn a_repeated_quest_is_not_active_and_done_at_once() {
        let mut world = quest_world();
        world.start_quest(1, REPEATABLE_QUEST, NOW).expect("start");
        world.tick_quests(NOW + QUEST_TIMER_MS);
        world.start_quest(1, REPEATABLE_QUEST, NOW).expect("again");
        let saved = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests)
            .expect("quests");
        assert_eq!(
            saved.active.first().map(|(id, _)| id.as_str()),
            Some(REPEATABLE_QUEST)
        );
        assert!(
            !saved.done.iter().any(|id| id == REPEATABLE_QUEST),
            "the database keeps one row per objective"
        );
    }

    #[test]
    fn a_saved_quest_resumes_at_login_and_a_changed_tree_drops_it() {
        let mut world = quest_world();
        world.start_quest(1, QUEST, NOW).expect("start");
        let saved = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests);
        let saved = saved.expect("quests");
        world.leave(&connection(1)).expect("left");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        admit.quests = saved.clone();
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let resumed = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests)
            .and_then(|quests| quests.active.into_iter().next())
            .expect("the run goes on");
        let (id, run) = saved.active.first().cloned().expect("active");
        assert_eq!((resumed.0, resumed.1.tasks), (id, run.tasks));
        world.leave(&connection(1)).expect("left");
        let (_, run) = saved.active.first().cloned().expect("active");
        admit.quests = PlayerQuests {
            active: vec![(
                QUEST.to_owned(),
                QuestRun {
                    tasks: Vec::new(),
                    ..run
                },
            )],
            ..PlayerQuests::default()
        };
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let dropped = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests);
        assert!(dropped.is_none_or(|quests| quests.active.is_empty()));
    }

    #[test]
    fn a_new_quest_lists_above_the_tracker_versions_of_the_sim_before() {
        /// The tracker version the tutorial sim left (live run 10: 0x2c).
        const TUTORIAL_TRACKER_VERSION: u64 = 0x2c;
        let mut world = quest_world();
        world.leave(&connection(1)).expect("left");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        admit.quests = PlayerQuests {
            tracker_version: TUTORIAL_TRACKER_VERSION,
            ..PlayerQuests::default()
        };
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let handed = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests)
            .expect("quests");
        assert_eq!(
            handed.tracker_version, TUTORIAL_TRACKER_VERSION,
            "a handoff with no quest keeps the version"
        );
        world.start_quest(1, QUEST, NOW).expect("start");
        let shown: Vec<u64> = world
            .world
            .query::<&Player>()
            .iter(&world.world)
            .filter_map(|player| player.quest.as_ref().map(QuestTracker::version))
            .collect();
        assert!(
            shown
                .iter()
                .all(|version| *version > TUTORIAL_TRACKER_VERSION)
                && !shown.is_empty(),
            "the client drops lists below the ones it has: {shown:?}"
        );
    }

    #[test]
    fn a_taken_players_own_lists_go_on_above_those_of_the_sim_before() {
        const TICK_MS: u64 = 33;
        let (mut old, _, _) = border_world();
        tick(&mut old, NOW);
        tick(&mut old, NOW + TICK_MS);
        let mut offer = tick_offer(&mut old);
        assert!(
            offer.list_versions.homes >= FIRST_VERSION
                && offer.list_versions.houses >= FIRST_VERSION
                && offer.list_versions.lists >= FIRST_VERSION,
            "the offer carries the sender's versions: {:?}",
            offer.list_versions
        );
        // Versions a client holds after a while on the sim before.
        let carried = ListVersions {
            houses: 20,
            homes: 24,
            lists: 300,
            board: 12,
            items: 45,
            mount: 7,
            fishing: 30,
        };
        offer.list_versions = carried;
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let held: Vec<ListVersions> = new
            .world
            .query::<&Player>()
            .iter(&new.world)
            .map(Player::list_versions)
            .collect();
        // A list sent as it is must be newer now; a list whose send adds one may equal it. This
        // player has no items: `gear::tests` proves the item states.
        assert!(
            !held.is_empty()
                && held.iter().all(|versions| versions.mount > carried.mount
                    && versions.lists >= carried.lists
                    && versions.board >= carried.board
                    && versions.fishing >= carried.fishing),
            "the client drops a list that is not newer than its own: {held:?}"
        );
        for step in 1..=3 {
            tick(&mut new, NOW + step * TICK_MS);
        }
        let sent: Vec<ListVersions> = new
            .world
            .query::<&Player>()
            .iter(&new.world)
            .map(Player::list_versions)
            .collect();
        assert!(
            sent.iter()
                .all(|versions| versions.homes > carried.homes && versions.houses > carried.houses),
            "the client drops a home point list that is not newer than its own: {sent:?}"
        );
    }

    /// Live 2026-12-11 (border x 7168, both ways): each take's first own state carried the
    /// spawn's throttle bit; the client acked it (998 `01`) and sent a 20 Hz record before the
    /// next state cleared it, and the run jerked. A taken player whose client has own states of
    /// the sim before keeps its input at 30 Hz.
    #[test]
    fn a_taken_player_s_first_own_state_does_not_throttle_its_input() {
        /// The ALC child of `dataBits`.
        const DATA_BITS_CHILD: usize = 41;
        const TICK_MS: u64 = 33;
        let (mut old, _, _) = border_world();
        tick(&mut old, NOW);
        let mut offer = tick_offer(&mut old);
        if let Some(motion) = offer.motion.as_mut() {
            motion.own = Some(OwnStream {
                spawn_ms: SERVER_TIME,
                number: None,
                teleports: 0,
                migrations: 0,
                view: None,
            });
        }
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let out = tick(&mut new, NOW + TICK_MS);
        let children = alc_children(&states_of(
            &new,
            &out.messages,
            &offer.connection,
            offer.entity,
        ));
        let data_bits: Vec<&Vec<u8>> = children
            .iter()
            .filter(|(child, _)| *child == DATA_BITS_CHILD)
            .map(|(_, value)| value)
            .collect();
        assert_eq!(
            data_bits,
            [&vec![nw_messages::DATA_BITS_ACTIVE]],
            "the take's first own state: {children:?}"
        );
    }

    #[test]
    fn a_taken_player_keeps_its_god_mode() {
        let (mut old, _, _) = border_world();
        let players: Vec<Entity> = old
            .world
            .query_filtered::<Entity, bevy_ecs::query::With<Player>>()
            .iter(&old.world)
            .collect();
        for entity in players {
            old.world.entity_mut(entity).insert(admin::GodMode);
        }
        tick(&mut old, NOW);
        let offer = tick_offer(&mut old);
        assert!(offer.god_mode, "the offer carries god mode");
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let gods = new
            .world
            .query_filtered::<Entity, (
                bevy_ecs::query::With<Player>,
                bevy_ecs::query::With<admin::GodMode>,
            )>()
            .iter(&new.world)
            .count();
        assert_eq!(gods, 1, "god mode ends only at a logout or when turned off");
    }

    #[test]
    fn a_taken_player_keeps_its_look() {
        let (mut old, _, _) = border_world();
        tick(&mut old, NOW);
        let mut offer = tick_offer(&mut old);
        offer.look = Some(SAVED_LOOK);
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let looks: Vec<Option<PlayerLook>> = new
            .world
            .query::<&Player>()
            .iter(&new.world)
            .map(|player| player.look)
            .collect();
        assert_eq!(looks, vec![Some(PlayerLook::of_choices(SAVED_LOOK))]);
    }

    #[test]
    fn a_login_gets_no_bundle_before_its_own_card_and_then_the_card() {
        let mut world = world_of("sim-a", settings(MANY, MAX_PLAYERS));
        world
            .admit(&admit_at(1, 0.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let early = tick(&mut world, NOW).messages;
        assert!(
            bundle_of(&early, &connection(1)).is_none(),
            "a bundle before LevelInfoChanged is dropped as one of a previous ClientContext"
        );
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own_cards = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .filter(SlotUpdate::is_local_player)
            .filter(|update| update.card.is_some())
            .count();
        assert_eq!(
            own_cards, 1,
            "without the own card the client waits at WaitingForPlayerSpawn"
        );
    }

    #[test]
    fn a_lost_card_comes_again_within_a_second() {
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        let mob = crate::mobs::mob_entity(0);
        tick(&mut world, NOW);
        let cards = (1..=CARD_REFRESH_BUNDLES)
            .filter(|step| {
                next_classes_of(&mut world, NOW + 33 * step, &connection(1), mob)
                    .contains(&GDE_METADATA_TYPE_INDEX)
            })
            .count();
        assert_eq!(cards, 1, "once more in the next second of bundles");
    }

    #[test]
    fn a_dead_mob_leaves_the_bundles_and_returns_with_a_new_card() {
        const LETHAL: u32 = 100_000;
        const MOB_RESPAWN_MS: u64 = crate::config::DEFAULT_MOB_RESPAWN_MS;
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 50.0);
        let mob = crate::mobs::mob_entity(0);
        tick(&mut world, NOW);
        world.apply_hit(mob, 1, LETHAL, 0, NOW);
        assert!(next_classes_of(&mut world, NOW + 33, &connection(1), mob).is_empty());
        let back = tick(&mut world, NOW + MOB_RESPAWN_MS).messages;
        assert_eq!(classes_of(&world, &back, &connection(1), mob), CARD_CLASSES);
    }

    #[test]
    fn a_mob_that_returns_to_view_gets_a_new_spawn_card() {
        let x = CELL_M / 2.0;
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(x)].into();
        let mut world = SimWorld::new(
            settings(1, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::default(),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        join(&mut world, 2, x + 4.0);
        let mob = crate::mobs::mob_entity(0);
        assert!(
            next_classes_of(&mut world, NOW, &connection(1), mob).is_empty(),
            "the nearer player takes the one place"
        );
        world.leave(&connection(2));
        assert_eq!(
            next_classes_of(&mut world, NOW + 33, &connection(1), mob),
            CARD_CLASSES
        );
        join(&mut world, 2, x + 4.0);
        assert!(next_classes_of(&mut world, NOW + 66, &connection(1), mob).is_empty());
        world.leave(&connection(2));
        assert_eq!(
            next_classes_of(&mut world, NOW + 99, &connection(1), mob),
            CARD_CLASSES,
            "a new card after it was out of view"
        );
    }

    #[test]
    fn a_ghost_mob_is_in_the_bundles() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 5.0);
        let mob = crate::mobs::mob_entity(3);
        let ghost = Ghost {
            entity: mob,
            position: Point {
                x: BORDER_X + 5.0,
                y: 10.0,
                z: 50.0,
            },
            mob: Some(MobGhost {
                health: 900,
                max_health: 1000,
                returning: false,
                vitals_id: 1,
                category_id: 2,
                level: 3,
                asset: None,
            }),
            player: None,
        };
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW);
        assert_eq!(
            next_classes_of(&mut world, NOW, &connection(1), mob),
            CARD_CLASSES
        );
    }

    #[test]
    fn a_player_wakes_the_mobs_near_it() {
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world.tick(NOW, SERVER_TIME).expect("tick");
        assert_eq!(world.mob_counts()[0], (MobState::Asleep, 1));
        join(&mut world, 1, x + 5.0);
        world.tick(NOW + 33, SERVER_TIME).expect("tick");
        assert_eq!(world.mob_counts()[0], (MobState::Asleep, 0));
    }

    /// The controls of a keyboard player that holds no key: its records hold the at-rest inputs
    /// ([`nw_messages::client_keys::AT_REST`]).
    pub(super) fn standing() -> ClientControls {
        ClientControls::new(InputDevice::Keys)
    }

    /// The controls of a keyboard player that holds forward.
    pub(super) fn running() -> ClientControls {
        standing().with_keys(&[ClientKey::Forward])
    }

    /// The controls of a pad player whose left stick is pushed all the way forward.
    fn pad_running() -> ClientControls {
        ClientControls::new(InputDevice::Pad).with_stick(STICK_FORWARD)
    }

    /// The left stick pushed all the way forward (right, forward).
    const STICK_FORWARD: [f32; 2] = [0.0, 1.0];
    /// The boom of the tests' client camera.
    const TEST_BOOM_M: f32 = 4.0;

    /// Input record `counter` of a client whose controls are `controls` after its record
    /// `before` ([`InputRecord::frame`]: the device's flags and the client's key sets), whose
    /// camera looks along `view` from [`TEST_BOOM_M`] behind its body at `body`, which moves at
    /// `velocity`.
    pub(super) fn camera_record(
        counter: u16,
        body: Position,
        view: LookDir,
        velocity: [f32; 2],
        controls: &ClientControls,
        before: &ClientControls,
    ) -> InputRecord {
        use nw_sim_core::camera_check::{CAMERA_LAG_S, CAMERA_RISE_M, SHOULDER_RIGHT_M};
        let (sin, cos) = view.yaw.sin_cos();
        let level = TEST_BOOM_M * view.pitch.cos();
        let camera = InputPosition::from_metres(
            body.x + level * sin + SHOULDER_RIGHT_M * cos - CAMERA_LAG_S * velocity[0],
            body.y - level * cos + SHOULDER_RIGHT_M * sin - CAMERA_LAG_S * velocity[1],
            body.z + CAMERA_RISE_M + TEST_BOOM_M * view.pitch.sin(),
        )
        .expect("finite");
        InputRecord::frame(
            counter,
            f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
            [view.yaw, view.pitch],
            camera,
            controls,
            before,
        )
    }

    #[test]
    fn the_input_clock_steps_by_the_client_frame_times() {
        // Retail: 33.3 or 50.0 ms per state number. Live 2026-11-18: records in bursts left
        // stamps up to 1,132 ms old.
        const FRAME_S: f32 = 1.0 / 30.0;
        const FRAME_MS: u64 = 33;
        const ARRIVED_MS: u64 = 10_000;
        const BURST_MS: u64 = 1_200;
        let first = input_clock_after(None, FRAME_S, ARRIVED_MS);
        assert_eq!(first, ARRIVED_MS);
        // Three records arrive together: they keep most of the client's spacing, not the
        // arrival time.
        let second = input_clock_after(Some(first - 3 * FRAME_MS), FRAME_S, ARRIVED_MS);
        assert_eq!(
            second,
            ARRIVED_MS - 2 * FRAME_MS + 2 * FRAME_MS / INPUT_CLOCK_CATCH_UP_RECORDS
        );
        // The clock never runs ahead of the sim's.
        assert_eq!(
            input_clock_after(Some(first), FRAME_S, ARRIVED_MS),
            ARRIVED_MS
        );
        // After a long gap it catches up to within the lag.
        assert_eq!(
            input_clock_after(Some(first), FRAME_S, ARRIVED_MS + BURST_MS),
            ARRIVED_MS + BURST_MS - MAX_INPUT_CLOCK_LAG_MS
        );
    }

    #[test]
    fn an_input_clock_behind_the_records_catches_up() {
        // Live 2026-11-19c, player 184 after 17:36:26 UTC: records every 33 ms, stamps 65 to
        // 115 ms before their states went out for the rest of the session; retail's stamp age
        // at the viewer was -23 ms at the median.
        const FRAME_S: f32 = 1.0 / 30.0;
        const ARRIVAL_MS: [u64; 3] = [33, 33, 34];
        const SECOND_RECORDS: usize = 30;
        const MINUTE_RECORDS: usize = 1_800;
        const CAUGHT_UP_MS: u64 = 10;
        let run = |mut clock: u64, mut now_ms: u64, records: usize| {
            for record in 0..records {
                now_ms += ARRIVAL_MS[record % ARRIVAL_MS.len()];
                clock = input_clock_after(Some(clock), FRAME_S, now_ms);
            }
            now_ms - clock
        };
        let start_ms = 10_000;
        let behind = run(start_ms - MAX_INPUT_CLOCK_LAG_MS, start_ms, SECOND_RECORDS);
        assert!(behind < CAUGHT_UP_MS, "{behind} ms behind after 1 s");
        // 1/30 s frames in whole ms count 33 ms for 33.3: the clock no longer drifts to the floor.
        let behind = run(start_ms, start_ms, MINUTE_RECORDS);
        assert!(behind < CAUGHT_UP_MS, "{behind} ms behind after a minute");
    }

    #[test]
    fn records_that_arrive_together_each_move_the_body_by_their_keys() {
        // A client runs east (yaw -90°), two records per input, newest first, as live: the
        // server's body follows the client's own run record by record.
        const EAST: LookDir = LookDir {
            yaw: -std::f32::consts::FRAC_PI_2,
            pitch: 0.2,
        };
        const RECORDS: u16 = 16;
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, CELL_M / 2.0);
        let entity = world.by_connection[&a];
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let mut client = nw_sim_core::Character::new(start);
        let mut sent = Vec::new();
        let mut last = start;
        for counter in 1..=RECORDS {
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(true, false, false, false),
                    yaw: EAST.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &NoGround,
                OCEAN_LEVEL_M,
            );
            let before = if counter == 1 { standing() } else { running() };
            sent.insert(
                0,
                camera_record(
                    counter,
                    client.position(),
                    EAST,
                    client.velocity(),
                    &running(),
                    &before,
                ),
            );
            if counter % 2 == 1 {
                continue;
            }
            let arrived =
                NOW + ONE_SECOND_MS + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let (result, body) = world
                .move_from_input(&a, &sent[..2], arrived)
                .expect("new records");
            assert!(result.is_ok(), "record {counter}: {result:?}");
            assert!(
                body.horizontal_distance(client.position()) < 0.05,
                "record {counter}: {body:?} vs {:?}",
                client.position()
            );
            last = body;
        }
        assert!(last.x > start.x + 1.0, "it ran east: {last:?}");
        // An old copy moves nothing.
        assert_eq!(
            world.move_from_input(&a, &sent[2..4], NOW + 2 * ONE_SECOND_MS),
            None
        );
    }

    /// The camera is the client's data: a client that moves its camera to the side does not
    /// carry its body there. The body goes by its keys alone, and its moves pass the movement
    /// checks.
    #[test]
    fn a_moved_camera_does_not_carry_the_body() {
        const EAST: LookDir = LookDir {
            yaw: -std::f32::consts::FRAC_PI_2,
            pitch: 0.2,
        };
        const RECORDS: u16 = 40;
        /// The records before the camera leaves the body.
        const STEADY_RECORDS: u16 = 10;
        /// The camera's step to the north in each record after that, m.
        const CAMERA_STEP_M: f32 = 0.3;
        /// The most the body may stand north of its keys' place, m.
        const KEYS_PLACE_SLACK_M: f32 = 0.05;
        let mut world = world_of("sim-a", settings(MANY, MAX_PLAYERS));
        let a = connection(1);
        join(&mut world, 1, CELL_M / 2.0);
        let entity = world.by_connection[&a];
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let mut client = nw_sim_core::Character::new(start);
        let mut camera_north_m = 0.0;
        let mut last = start;
        for counter in 1..=RECORDS {
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(true, false, false, false),
                    yaw: EAST.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &NoGround,
                OCEAN_LEVEL_M,
            );
            if counter > STEADY_RECORDS {
                camera_north_m += CAMERA_STEP_M;
            }
            let shown = Position {
                y: client.position().y + camera_north_m,
                ..client.position()
            };
            let before = if counter == 1 { standing() } else { running() };
            let record =
                camera_record(counter, shown, EAST, client.velocity(), &running(), &before);
            let arrived =
                NOW + ONE_SECOND_MS + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let (result, body) = world
                .move_from_input(&a, &[record], arrived)
                .expect("a new record");
            assert!(result.is_ok(), "record {counter}: {result:?}");
            last = body;
        }
        assert!(last.x > start.x + 1.0, "it ran east: {last:?}");
        let north_m = last.y - client.position().y;
        assert!(
            north_m.abs() < KEYS_PLACE_SLACK_M,
            "{north_m} m north of its keys"
        );
    }

    #[test]
    fn a_body_that_comes_to_rest_after_a_move_is_synced_once() {
        let at = |x: f32| Position { x, y: 0.0, z: 0.0 };
        let mut sync = StopSync::default();
        // It stands where it came in: nothing to give.
        assert!((0..10).all(|_| !sync.came_to_rest(at(0.0))));
        // It runs: nothing while it moves.
        assert!((1..=20_u8).all(|step| !sync.came_to_rest(at(f32::from(step) * 0.1))));
        // It stops: its place goes out once, after the rest records.
        let given: Vec<bool> = (0..10).map(|_| sync.came_to_rest(at(2.0))).collect();
        assert_eq!(given.iter().filter(|given| **given).count(), 1, "{given:?}");
        assert!(!given[0], "not in the record it stopped in: {given:?}");
    }

    #[test]
    fn input_frames_are_paid_from_the_server_s_time() {
        const MOST_S: f32 = 1.0;
        const FRAME_S: f32 = 0.05;
        const FRAME_MS: u64 = 50;
        let mut time = InputTime::default();
        // An honest client: a frame for each frame of server time, for a minute.
        for record in 0..1_200 {
            assert!(
                time.spend(FRAME_S, NOW + record * FRAME_MS, MOST_S),
                "{record}"
            );
        }
        // The records of a network delay of half a second come together and all count.
        let after_delay = NOW + 1_200 * FRAME_MS + 500;
        for record in 0..10 {
            assert!(time.spend(FRAME_S, after_delay, MOST_S), "{record}");
        }
        // A client that sends frames with no time between them is paid the kept time only.
        let mut cheat = InputTime::default();
        let paid = (0..200)
            .filter(|_| cheat.spend(FRAME_S, NOW, MOST_S))
            .count();
        assert!((20..=21).contains(&paid), "{paid} frames of 1 s kept");
    }

    /// The x of the test mob of [`run_at_a_mob`].
    const RUN_MOB_X: f32 = CELL_M / 2.0;
    /// How far the push-out may leave the capsules of a run at a mob overlapped, m.
    const OVERLAP_SLACK_M: f32 = 0.05;
    /// The input records of a run past a mob: 3.5 m and more.
    const RUN_PAST_RECORDS: u16 = 40;
    /// A time after every record of a run at a mob ([`run_at_a_mob`]).
    pub(super) const RUN_DONE_MS: u64 = NOW + 10 * ONE_SECOND_MS;

    /// The test world of a run at a mob: one test mob at [`RUN_MOB_X`], `north_m` north of the
    /// line that player 1 runs along ([`run_at_a_mob`]).
    pub(super) fn world_for_a_run(north_m: f32) -> SimWorld {
        let mut spawn = test_spawn(RUN_MOB_X);
        spawn.position[1] += north_m;
        let mut world = world_with_spawns(vec![spawn]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
    }

    /// Player 1 joins 3 m east of the mob of `world` ([`world_for_a_run`]) and runs west on its
    /// keys for `records` input records ([`run_at_a_mob_on`]).
    pub(super) fn run_at_a_mob(world: &mut SimWorld, records: u16) -> (f32, f32) {
        run_at_a_mob_on(world, records, false)
    }

    /// Player 1 joins 3 m east of the mob of `world` ([`world_for_a_run`]) and runs west for
    /// `records` input records, on its keys or its pad's stick (`pad`), as a client whose camera
    /// follows its own run and that nothing stops. The nearest the server's body came to the
    /// mob's centre, and the least gap between the capsules of the two bodies (below 0:
    /// overlapped; the mob's capsule along its middle line when it lies along its body).
    pub(super) fn run_at_a_mob_on(world: &mut SimWorld, records: u16, pad: bool) -> (f32, f32) {
        const WEST: LookDir = LookDir {
            yaw: std::f32::consts::FRAC_PI_2,
            pitch: 0.2,
        };
        join(world, 1, RUN_MOB_X + 3.0);
        tick(world, NOW);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let mob = crate::mobs::mob_entity(0);
        let mob_at = world.mobs.get(mob).expect("the mob").position;
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let mut client = nw_sim_core::Character::new(start);
        let mut closest = f32::INFINITY;
        let mut least_gap = f32::INFINITY;
        let (still, run) = if pad {
            (ClientControls::new(InputDevice::Pad), pad_running())
        } else {
            (standing(), running())
        };
        for counter in 1..=records {
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(true, false, false, false),
                    yaw: WEST.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &NoGround,
                OCEAN_LEVEL_M,
            );
            let before = if counter == 1 { &still } else { &run };
            let record = camera_record(
                counter,
                client.position(),
                WEST,
                client.velocity(),
                &run,
                before,
            );
            let arrived =
                NOW + ONE_SECOND_MS + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let _ = world.move_from_input(&a, &[record], arrived);
            let body = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            closest = closest.min(body.horizontal_distance(mob_at));
            let capsule = world.mobs.capsule(mob);
            let mob_body = capsule.body_at(world.mobs.body_centre(mob, mob_at));
            least_gap = least_gap.min(
                mob_body.middle_distance_m(body.x, body.y)
                    - capsule.radius_m
                    - nw_sim_core::character::PLAYER_RADIUS_M,
            );
        }
        (closest, least_gap)
    }

    #[test]
    fn a_player_running_into_a_mob_stops_at_its_capsule() {
        // Live 2026-11-12 16:52:28: the server's body ran through a standing pistoleer to
        // 0.14 m of its centre and stayed beyond it. Retail (443 melee hits of four ledgers,
        // `swingaim`): the own place stood 0.88 m or more from the mob in 95% of them.
        let (closest, gap) = run_at_a_mob(&mut world_for_a_run(0.0), RUN_PAST_RECORDS);
        assert!(gap > -OVERLAP_SLACK_M, "closest {closest} m, gap {gap} m");
    }

    /// A run that passes a mob's side within both radii: the player's capsule meets the mob's
    /// and slides round it, as the client's (`AICharacterCollider_*` filters block the
    /// player's). Before, only the end of each step counted, inside the mob's own radius: the
    /// body walked through the side of the mob to 0.6 m of its centre, the client stopped at
    /// the touch and was pulled to the server's place (the warp of the players' reports).
    #[test]
    fn a_player_running_past_a_mob_s_side_stops_at_its_capsule() {
        for north_m in [0.3, 0.6, 0.8] {
            let (closest, gap) = run_at_a_mob(&mut world_for_a_run(north_m), RUN_PAST_RECORDS);
            assert!(
                gap > -OVERLAP_SLACK_M,
                "{north_m} m off: closest {closest} m, gap {gap} m"
            );
        }
    }

    /// A creature's own capsule stops the player: a big one far out. Before, every mob had the
    /// 0.5 m body of [`crate::mobs::DEFAULT_MOB_CAPSULE`], and the player stood a metre inside a
    /// 1.5 m one (retail creature slices: 1.5 m for a large Angry Earth, an invasion brute).
    #[test]
    fn a_player_running_into_a_big_creature_stops_at_its_capsule() {
        const BIG_RADIUS_M: f32 = 1.5;
        let mut world = world_for_a_run(0.0);
        world.mobs.set_bodies(Arc::new(crate::mobs::MobBodies::new(
            [],
            [(
                nw_formats::objectstream::lowercase_crc32(TEST_MOB),
                crate::mobs::MobBody {
                    radius_m: BIG_RADIUS_M,
                    offset_m: [0.0; 2],
                    half_line_m: crate::mobs::UPRIGHT,
                },
            )],
        )));
        assert_eq!(
            world.mobs.capsule(crate::mobs::mob_entity(0)).radius_m,
            BIG_RADIUS_M
        );
        let (closest, gap) = run_at_a_mob(&mut world, RUN_PAST_RECORDS);
        assert!(gap > -OVERLAP_SLACK_M, "closest {closest} m, gap {gap} m");
    }

    /// A creature whose capsule lies along its body stops the player along its whole middle
    /// line, on the keys and on the pad: head on at the end of its line, from the side at its
    /// radius. Live 2026-12-12 03:09:33.6: the client stopped a player's mount 1.91 m from the
    /// place of a standing earth wolf that faced it (radius 0.7 m, `m_height` 0.9 m along its
    /// body, scale 1.25: head on 1.97 m), and the server's body, which met only its circle,
    /// went on to 1.47 m and pulled the client back up to 1.5 m.
    #[test]
    fn a_player_running_at_a_lying_creature_stops_at_its_line() {
        /// The earth wolf's body (`slices/characters/wolf_elemental_earth.dynamicslice`).
        const RADIUS_M: f32 = 0.7;
        const HALF_LINE_M: f32 = 0.45;
        const STOP_SLACK_M: f32 = 0.1;
        let touch_m = RADIUS_M + nw_sim_core::character::PLAYER_RADIUS_M;
        // The player runs west along the mob's line (head on) or across it.
        for (way, at_m) in [([1.0, 0.0], HALF_LINE_M + touch_m), ([0.0, 1.0], touch_m)] {
            for pad in [false, true] {
                let mut world = world_for_a_run(0.0);
                let mob = crate::mobs::mob_entity(0);
                let yaw = world.mobs.facing(mob).expect("a tree");
                let half_line_m = crate::mobs::to_world(-yaw, way.map(|part| part * HALF_LINE_M));
                world.mobs.set_bodies(Arc::new(crate::mobs::MobBodies::new(
                    [],
                    [(
                        nw_formats::objectstream::lowercase_crc32(TEST_MOB),
                        crate::mobs::MobBody {
                            radius_m: RADIUS_M,
                            offset_m: [0.0; 2],
                            half_line_m,
                        },
                    )],
                )));
                let (closest, gap) = run_at_a_mob_on(&mut world, RUN_PAST_RECORDS, pad);
                let case = format!("way {way:?} pad {pad}: closest {closest} m, gap {gap} m");
                assert!(gap > -OVERLAP_SLACK_M, "{case}");
                assert!(
                    (closest - at_m).abs() < STOP_SLACK_M,
                    "{case}, want {at_m} m"
                );
            }
        }
    }

    #[test]
    fn a_running_player_gets_its_place_in_every_own_state_and_a_still_one_none() {
        // Live 2026-09-18: with no own place while running, Thorpe's intro never started (no
        // 6703); retail sends the place in every state of a run (clean running capture).
        const NORTH: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.2,
        };
        const RUN_STATES: u16 = 20;
        const STILL_STATES: u16 = 30;
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, CELL_M / 2.0);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        world.heard_from(&a);
        let entity = world.by_connection[&a];
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let mut client = nw_sim_core::Character::new(start);
        let has_place = |states: &[MemberState]| {
            alc_children(states)
                .iter()
                .any(|(child, _)| *child == POS_REL_CHILD)
        };
        let mut placed = Vec::new();
        let mut before = standing();
        for counter in 1..=RUN_STATES + STILL_STATES {
            let run = counter <= RUN_STATES;
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(run, false, false, false),
                    yaw: NORTH.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &NoGround,
                OCEAN_LEVEL_M,
            );
            let controls = if run { running() } else { standing() };
            let now = card_at + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let record = camera_record(
                counter,
                client.position(),
                NORTH,
                client.velocity(),
                &controls,
                &before,
            );
            before = controls;
            let _ = world.move_from_input(&a, &[record], now);
            let outgoing = tick(&mut world, now);
            placed.push(has_place(&states_of(&world, &outgoing.messages, &a, 1)));
        }
        // The body stands still in the record of the press (the start lag of
        // `nw_sim_core::Character`, retail 0.02 m): its run's places start one state later.
        const FIRST_MOVED_STATE: usize = 1;
        assert!(
            placed[FIRST_MOVED_STATE..usize::from(RUN_STATES)]
                .iter()
                .all(|placed| *placed),
            "every state of the run: {placed:?}"
        );
        assert!(
            placed[placed.len() - 10..].iter().all(|placed| !placed),
            "none once it stands: {placed:?}"
        );
    }

    /// The `ftue_v2` terrain under the tutorial ship (the deck is in no height map), m.
    const SHIP_TERRAIN_M: f32 = 50.0;
    /// The tutorial start standing on the test deck.
    const TUTORIAL_START_ON_SHIP: Position = nw_sim_core::TUTORIAL_START_FLOOR;
    /// Half the side of the test deck, m.
    const DECK_HALF_M: f32 = 20.0;
    /// Half the thickness of the test deck, m.
    const DECK_HALF_THICKNESS_M: f32 = 0.2;
    /// The `ftue_v2` terrain under the tutorial's move into the water, m.
    const WATER_SEABED_M: f32 = 10.82;
    /// The view of the tutorial tests' client.
    const TUTORIAL_VIEW: LookDir = LookDir {
        yaw: 0.0,
        pitch: 0.2,
    };
    /// Records that the tutorial tests' client shows the server's own place late.
    const CLIENT_LAG_RECORDS: usize = 3;
    /// Input records of the tutorial tests: the start video, a run, a rest.
    const VIDEO_RECORDS: u16 = 30;
    const RUN_RECORDS: u16 = 40;
    const REST_RECORDS: u16 = 60;

    /// The tutorial ship as the level collision gives it: a deck around the tutorial start with
    /// its top at the retail start floor, over the `ftue_v2` terrain.
    fn ship_ground() -> Arc<dyn Ground + Send + Sync> {
        use nw_world::collision::{Body, Geometry, IDENTITY_AFFINE, LevelCollision};
        use nw_world::collision_index::CollisionIndex;
        let mut place = IDENTITY_AFFINE;
        place[0][3] = TUTORIAL_START.x;
        place[1][3] = TUTORIAL_START.y;
        place[2][3] = nw_sim_core::TUTORIAL_START_FLOOR.z - DECK_HALF_THICKNESS_M;
        let collision = CollisionIndex::new(LevelCollision {
            level: TUTORIAL_LEVEL.folder.to_owned(),
            geometries: vec![Geometry::Box {
                half_extents: [DECK_HALF_M, DECK_HALF_M, DECK_HALF_THICKNESS_M],
            }],
            bodies: vec![Body { geometry: 0, place }],
            ..LevelCollision::default()
        });
        Arc::new(nw_sim_core::LevelGround::new(
            FlatGround(SHIP_TERRAIN_M),
            Arc::new(collision),
        ))
    }

    /// A tutorial world on `ground` with player 1 at the tutorial start.
    fn tutorial_world_on(ground: Arc<dyn Ground + Send + Sync>) -> SimWorld {
        tutorial_world_with(ground, Arc::default())
    }

    /// A tutorial world on `ground` with `content` and player 1 at the tutorial start.
    fn tutorial_world_with(
        ground: Arc<dyn Ground + Send + Sync>,
        content: Arc<PlayerContent>,
    ) -> SimWorld {
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            ground,
            slot("tut-1"),
            combat,
            content,
        );
        world.set_table(&table(&["tut-1"])).expect("table");
        let mut admit = admit_at(1, TUTORIAL_START.x, true);
        admit.position = Point::from(TUTORIAL_START);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        world
    }

    /// The body of player 1.
    fn body_of_first(world: &SimWorld) -> Position {
        world
            .world
            .get::<Body>(world.by_connection[&connection(1)])
            .expect("body")
            .motion
            .position()
    }

    /// The server's body of player 1 after `record` of `counter`, received at its own time.
    fn after_record(world: &mut SimWorld, counter: u16, record: InputRecord) -> Position {
        let now = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
        let (result, body) = world
            .move_from_input(&connection(1), &[record], now)
            .expect("a new record");
        assert!(result.is_ok(), "record {counter}: {result:?}");
        body
    }

    #[test]
    fn a_new_player_stands_on_the_ship_s_deck_not_above_it() {
        // Run 13: the start 1.67 m above the deck (the client's camera point) held the player in
        // the air over the deck for the whole ship fight.
        let mut world = tutorial_world_on(ship_ground());
        let deck = nw_sim_core::TUTORIAL_START_FLOOR.z;
        // The start video: no camera follows the body.
        for counter in 1..=VIDEO_RECORDS {
            let record = InputRecord {
                bit_7: None,
                ..camera_record(
                    counter,
                    TUTORIAL_START,
                    TUTORIAL_VIEW,
                    [0.0; 2],
                    &standing(),
                    &standing(),
                )
            };
            let body = after_record(&mut world, counter, record);
            assert!(
                (body.z - deck).abs() < CLOSE_M,
                "record {counter}: {body:?}"
            );
        }
        // A run over the deck of the level collision: the client's own body runs on the deck,
        // its camera trailing it.
        let mut body = body_of_first(&world);
        let ground = ship_ground();
        let mut client = nw_sim_core::Character::new(body);
        for counter in VIDEO_RECORDS + 1..=VIDEO_RECORDS + RUN_RECORDS {
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(true, false, false, false),
                    yaw: TUTORIAL_VIEW.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &*ground,
                OCEAN_LEVEL_M,
            );
            let before = if counter == VIDEO_RECORDS + 1 {
                standing()
            } else {
                running()
            };
            let record = camera_record(
                counter,
                client.position(),
                TUTORIAL_VIEW,
                client.velocity(),
                &running(),
                &before,
            );
            body = after_record(&mut world, counter, record);
            assert!(
                (body.z - deck).abs() < CLOSE_M,
                "record {counter}: {body:?}"
            );
        }
        assert!(body.y > TUTORIAL_START.y + 1.0, "it ran: {body:?}");
    }

    #[test]
    fn a_shown_fog_wall_stops_a_push_and_a_hidden_one_does_not() {
        use nw_content::ftue_entities::AssetEntity;
        use nw_world::collision::{Body, DeferredSlice, Geometry, IDENTITY_AFFINE, LevelCollision};
        /// The fog wall 3 m east of the start, 0.5 m thick and 10 m long, 4 m high.
        const WALL_EAST_M: f32 = 3.0;
        let start = TUTORIAL_START_ON_SHIP;
        let wall = [start.x + WALL_EAST_M, start.y, start.z];
        let mut place = IDENTITY_AFFINE;
        place[0][3] = wall[0];
        place[1][3] = wall[1];
        place[2][3] = wall[2] + 2.0;
        let collision = LevelCollision {
            level: TUTORIAL_LEVEL.folder.to_owned(),
            geometries: vec![Geometry::Box {
                half_extents: [0.25, 5.0, 2.0],
            }],
            bodies: Vec::new(),
            deferred: vec![DeferredSlice {
                slice: [7; 16],
                sub_id: 2,
                origin: wall,
                bodies: vec![Body { geometry: 0, place }],
                healthy: Vec::new(),
                depleted: Vec::new(),
            }],
            volumes: Vec::new(),
            ..LevelCollision::default()
        };
        let mut content = PlayerContent::default();
        content.tutorial_level.assets = vec![AssetEntity {
            asset: [7; 16],
            asset_sub_id: 2,
            retail_gde_ref: [0; 16],
            position: Some(wall),
            spawns: Vec::new(),
            changes: Vec::new(),
            despawns: Vec::new(),
        }];
        content.asset_solids = crate::asset_solids::AssetSolids::of(
            &collision,
            &Arc::new(CollisionIndex::new(collision.clone())),
            &content.tutorial_level.assets,
        );
        let mut world = tutorial_world_with(ship_ground(), Arc::new(content));
        let entity = world.player_by_number(1).expect("player");
        let mut metres = 0.0;
        while metres <= 2.0 * WALL_EAST_M {
            world.walked_floor.walked(Position {
                x: start.x + metres,
                ..start
            });
            metres += 0.25;
        }
        let to = Position {
            x: start.x + 2.0 * WALL_EAST_M,
            ..start
        };
        world.carry_out(1, vec![Order::Asset(0, Step::Show)], NOW);
        let stopped = world.push_reach(entity, start, to);
        assert!(stopped.x < wall[0], "the wall stops it: {stopped:?}");
        world.carry_out(1, vec![Order::Asset(0, Step::Hide)], NOW);
        assert!(
            (world.push_reach(entity, start, to).x - to.x).abs() < 1e-3,
            "no wall once hidden"
        );
    }

    #[test]
    fn the_move_into_the_water_drops_the_player_into_the_sea() {
        // Run 13: after the move the server's body stayed at the place 7.6 m above the sea, the
        // client hung there with it, and the walked floor kept it there.
        let mut world = tutorial_world_on(Arc::new(FlatGround(WATER_SEABED_M)));
        let water = encounter::WATER_AT;
        world.carry_out(1, vec![Order::MoveTo(water, encounter::WATER_FACING)], NOW);
        assert_eq!(body_of_first(&world), water);
        let swim = nw_sim_core::character::swim_floor(OCEAN_LEVEL_M);
        let mut shown: std::collections::VecDeque<Position> =
            std::iter::repeat_n(water, CLIENT_LAG_RECORDS).collect();
        let mut body = water;
        let mut landed = None;
        for counter in 1..=REST_RECORDS {
            shown.push_back(body);
            let client = shown.pop_front().expect("lagged places");
            let record = camera_record(
                counter,
                client,
                TUTORIAL_VIEW,
                [0.0; 2],
                &standing(),
                &standing(),
            );
            let next = after_record(&mut world, counter, record);
            assert!(next.z <= body.z, "record {counter}: it rose to {next:?}");
            body = next;
            if landed.is_none() && (body.z - swim).abs() < CLOSE_M {
                landed = Some(counter);
            }
        }
        assert!(landed.is_some(), "never in the water: {body:?}");
        assert!((body.z - swim).abs() < CLOSE_M, "it swims: {body:?}");
        assert_eq!(
            world.walked_floor.floor_at(water),
            None,
            "the place in the air is no floor"
        );
        // Run 15: the client stood at the swim height until its own state said deep water.
        let entity = world.player_by_number(1).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!(
            player.footing.water,
            nw_sim_core::WaterDepth::Shallow,
            "the next own state tells its client to swim"
        );
        assert_ne!(player.footing, player.footing_sent, "a change to send");
    }

    #[test]
    fn a_move_inside_the_limits_is_seen_and_a_fast_one_is_refused() {
        let mut world = world();
        let (a, b) = (connection(1), connection(2));
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 10.0);
        assert_eq!(
            world.move_to(&a, at(SPEED_MPS), NOW + ONE_SECOND_MS),
            Ok(GroundCheck::NoGround)
        );
        let outgoing = tick(&mut world, NOW + ONE_SECOND_MS).messages;
        let (_, seen_x) = positions_seen_by(&world, &outgoing, &b)[1];
        assert!((seen_x - SPEED_MPS).abs() < CLOSE_M);
        let far = at(SPEED_MPS * 10.0);
        let later = NOW + ONE_SECOND_MS + A_BIT_LATER_MS;
        assert_eq!(
            world.move_to(&a, far, later),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        let outgoing = tick(&mut world, later).messages;
        assert!(
            positions_seen_by(&world, &outgoing, &a)
                .iter()
                .all(|(entity, _)| *entity != 1),
            "no own position while its moves are refused"
        );
        let seen_by_b: Vec<_> = outgoing
            .iter()
            .filter(|out| out.connection == b && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(&world, &b, &bundle_in(bytes)))
            .filter(|(entity, _)| *entity == 1)
            .collect();
        assert!(!seen_by_b.is_empty(), "b sees a");
        // An unmoved player is an offset from the anchor b has (the last good move), with no new
        // pos10; a new one would be that move.
        assert!(
            seen_by_b
                .iter()
                .filter_map(|(_, update)| update.position)
                .all(|position| (position.x - SPEED_MPS).abs() < CLOSE_M),
            "others see the last good move"
        );
        assert_eq!(
            world.move_to(&connection(9), at(1.0), later),
            Err(MoveError::NotInWorld)
        );
        let departure = world.leave(&a).expect("left");
        assert!((departure.position.x - SPEED_MPS).abs() < CLOSE_M);
    }

    #[test]
    fn a_departure_carries_the_time_of_the_last_good_move() {
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        assert_eq!(world.positions()[0].moved_at_ms, NOW);
        world
            .move_to(&a, at(SPEED_MPS), NOW + ONE_SECOND_MS)
            .expect("move");
        let refused = world.move_to(&a, at(SPEED_MPS * 10.0), NOW + ONE_SECOND_MS + 1);
        assert!(refused.is_err());
        let departure = world.leave(&a).expect("left");
        assert_eq!(departure.moved_at_ms, NOW + ONE_SECOND_MS);
    }

    #[test]
    fn a_server_move_goes_out_in_three_states_in_a_row() {
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        world.heard_from(&a);
        let entity = world.player_by_number(1).expect("player");
        let step = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .teleport_step
        };
        world.world.get_mut::<Player>(entity).expect("player").moved = true;
        let mut steps = Vec::new();
        for n in 1..=4 {
            tick(&mut world, card_at + 33 * n);
            steps.push(step(&world));
        }
        assert_eq!(
            steps,
            [
                Some(TeleportStep::Confirm),
                Some(TeleportStep::Hold),
                None,
                None
            ],
            "Place, then Confirm, then Hold, one per bundle"
        );
    }

    #[test]
    fn a_point_only_input_moves_a_test_body_to_each_point() {
        // A test build moves a body to the camera point of a point-only input (counter 0, no
        // view angles); the live server moves nothing by it.
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        for (step, x) in [1.0, 2.0, 3.0_f32].into_iter().enumerate() {
            let target = at(x);
            let input = nw_messages::ClientInputMsg::position(
                InputPosition::from_metres(target.x, target.y, target.z).expect("finite"),
            );
            let arrived = NOW + ONE_SECOND_MS * (1 + u64::try_from(step).expect("small"));
            let (result, body) = world
                .move_from_input(&a, &input.records, arrived)
                .expect("a point");
            assert!(result.is_ok(), "{result:?}");
            assert!(body.horizontal_distance(target) < CLOSE_M, "{body:?}");
        }
    }

    #[test]
    fn the_inventory_open_and_close_go_back_to_the_client_as_looking_through_loadout() {
        const TICK_MS: u64 = 33;
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        tick(&mut world, NOW);
        let loadout = |looking| ClientFacetMsg::LookingThroughLoadout {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            looking,
        };
        let looking_of = |states: Vec<MemberState>| -> Vec<bool> {
            states
                .into_iter()
                .filter_map(|state| match state {
                    MemberState::PlayerComponent(state) => state.looking_through_loadout,
                    _ => None,
                })
                .collect()
        };
        // Retail newchar 2026-09-18: `04 10 01` 37 ms after the open, `04 10 00` 36 ms after
        // the close; the client closed an inventory the server never answered (live run 15).
        let mut at = NOW;
        for (looking, sent) in [(true, vec![true]), (false, vec![false]), (false, vec![])] {
            at += TICK_MS;
            world
                .facet_message(&a, loadout(looking), at)
                .expect("loadout");
            let out = tick(&mut world, at);
            assert_eq!(
                looking_of(states_of(&world, &out.messages, &a, 1)),
                sent,
                "after {looking}"
            );
        }
        let out = tick(&mut world, at + TICK_MS);
        assert!(
            looking_of(states_of(&world, &out.messages, &a, 1)).is_empty(),
            "once per change"
        );
    }

    /// Local live 2026-12-10 15:26:29 to 15:26:31 UTC: with the inventory open the client kept
    /// its forward key and ran; ours stepped no record for 2.05 s and pulled it back. Every
    /// record moves the body by its keys; the hold keeps only the view.
    #[test]
    fn a_player_with_the_inventory_open_still_moves_by_its_keys() {
        const EAST: LookDir = LookDir {
            yaw: -std::f32::consts::FRAC_PI_2,
            pitch: 0.2,
        };
        const RECORDS: u16 = 30;
        /// The least distance the keys carry the body in the records, m.
        const LEAST_RUN_M: f32 = 1.0;
        let mut world = world_of("sim-a", settings(MANY, MAX_PLAYERS));
        let a = connection(1);
        join(&mut world, 1, CELL_M / 2.0);
        let entity = world.by_connection[&a];
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let opened = NOW + ONE_SECOND_MS;
        world
            .facet_message(
                &a,
                ClientFacetMsg::LookingThroughLoadout {
                    header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
                    looking: true,
                },
                opened,
            )
            .expect("opened");
        let mut client = nw_sim_core::Character::new(start);
        let mut last = start;
        for counter in 1..=RECORDS {
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(true, false, false, false),
                    yaw: EAST.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &NoGround,
                OCEAN_LEVEL_M,
            );
            let before = if counter == 1 { standing() } else { running() };
            let record = camera_record(
                counter,
                client.position(),
                EAST,
                client.velocity(),
                &running(),
                &before,
            );
            let arrived = opened + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let (result, body) = world
                .move_from_input(&a, &[record], arrived)
                .expect("a new record");
            assert!(result.is_ok(), "record {counter}: {result:?}");
            last = body;
        }
        assert!(
            last.x > start.x + LEAST_RUN_M,
            "it ran east with the inventory open: {last:?}"
        );
    }

    /// Fix plan 2026-12-11 (lead probe): in the 700 ms the closed inventory's camera glides back
    /// ([`LOADOUT_CAMERA_SETTLE_MS`]) ours stood for 21 records and then ran, 21 records behind
    /// the client. The hold kept the whole input from the body, not only the view. Each record of
    /// the glide moves the body with the client's, for the keys and for a pad's stick, within
    /// the retail correction threshold.
    #[test]
    fn a_player_whose_inventory_just_closed_moves_with_its_client() {
        const EAST: LookDir = LookDir {
            yaw: -std::f32::consts::FRAC_PI_2,
            pitch: 0.2,
        };
        const RECORDS: u16 = 30;
        let limit_m = nw_messages::correction::CorrectionLimits::RETAIL.threshold_m;
        let keyboard = (
            nw_sim_core::Intent::of_keys(true, false, false, false),
            EAST.yaw,
            running(),
            standing(),
        );
        let (stick, stick_yaw) = nw_sim_core::Intent::default()
            .with_stick(Some(STICK_FORWARD))
            .toward_stick(EAST.yaw);
        let pad = (
            stick,
            stick_yaw,
            pad_running(),
            ClientControls::new(InputDevice::Pad),
        );
        for (device, (intent, yaw, moving, at_rest)) in [("keyboard", keyboard), ("pad", pad)] {
            let mut world = world_of("sim-a", settings(MANY, MAX_PLAYERS));
            let a = connection(1);
            join(&mut world, 1, CELL_M / 2.0);
            let entity = world.by_connection[&a];
            let start = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let loadout = |looking| ClientFacetMsg::LookingThroughLoadout {
                header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
                looking,
            };
            let closed = NOW + ONE_SECOND_MS;
            for (looking, at_ms) in [(true, NOW), (false, closed)] {
                world
                    .facet_message(&a, loadout(looking), at_ms)
                    .expect("loadout");
            }
            let mut client = nw_sim_core::Character::new(start);
            for counter in 1..=RECORDS {
                client.step(
                    nw_sim_core::CharacterInput {
                        intent,
                        yaw,
                        dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                    },
                    &NoGround,
                    OCEAN_LEVEL_M,
                );
                let before = if counter == 1 { &at_rest } else { &moving };
                let record = camera_record(
                    counter,
                    client.position(),
                    EAST,
                    client.velocity(),
                    &moving,
                    before,
                );
                let arrived = closed + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
                let (result, body) = world
                    .move_from_input(&a, &[record], arrived)
                    .expect("a new record");
                assert!(result.is_ok(), "{device} record {counter}: {result:?}");
                let gap_m = body.horizontal_distance(client.position());
                assert!(
                    gap_m <= limit_m,
                    "{device} record {counter}: {gap_m} m from the client, {body:?}"
                );
            }
            assert!(
                client.position().x > start.x,
                "{device}: the client ran east"
            );
        }
    }

    /// Live 2026-12-13 01:01:04 and 01:01:12 UTC (sim-3, records 26939 to 27268): after each
    /// inventory close the client sent the close again every 30 to 90 ms for 1.8 s. Each one
    /// started the camera's glide again, so ours kept the view of the open for 2.5 s, not 700 ms
    /// ([`LOADOUT_CAMERA_SETTLE_MS`]). The player turned 100 to 205 degrees in that time: the
    /// lists read the turn from the old facing, and with the forward key held ours went from
    /// `Sprint_Start` to `Nav_Stop` and stood for 8 records, again and again, until the hold
    /// ended. A repeated close does not start the glide again: the view is the player's look
    /// again 700 ms after the close, and the body runs on, with keyboard and controller.
    #[test]
    fn a_repeated_inventory_close_does_not_hold_the_view_longer() {
        /// The client's repeats of the close (live: 30 to 90 ms apart for 1.8 s).
        const REPEAT_EVERY_MS: u64 = 60;
        const REPEAT_FOR_MS: u64 = 1_800;
        /// The records of the run before the open, of the open screen (live: 21) and after
        /// the close (2.5 s).
        const RUN_RECORDS: u16 = 60;
        const OPEN_RECORDS: u16 = 21;
        const CLOSED_RECORDS: u16 = 75;
        /// The records the sprint takes to start again after the glide.
        const START_RECORDS: u64 = 10;
        /// The player's look before the open, and after the turn that follows the close.
        const OPEN_VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.2,
        };
        /// The turn of the live player at 01:01:14.08 UTC: 196 degrees from the open's view.
        const TURNED_VIEW: LookDir = LookDir {
            yaw: 3.42,
            pitch: 0.2,
        };
        let frame_ms = u64::from(attack::INPUT_RECORD_MS);
        let loadout = |looking| ClientFacetMsg::LookingThroughLoadout {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            looking,
        };
        for (device, moving) in [("keyboard", running()), ("pad", pad_running())] {
            let mut world = runner_world();
            join(&mut world, 1, CELL_M / 2.0);
            let a = connection(1);
            let entity = world.by_connection[&a];
            let mut body = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let mut now = NOW;
            tick(&mut world, now);
            let mut counter = 0;
            let mut before = standing();
            for record in 0..RUN_RECORDS + OPEN_RECORDS {
                if record == RUN_RECORDS {
                    world.facet_message(&a, loadout(true), now).expect("opened");
                }
                now += frame_ms;
                counter += 1;
                let record = camera_record(counter, body, OPEN_VIEW, [0.0; 2], &moving, &before);
                before = moving.clone();
                if let Some((_, moved)) = world.move_from_input(&a, &[record], now) {
                    body = moved;
                }
                tick(&mut world, now);
            }
            let closed = now;
            world
                .facet_message(&a, loadout(false), closed)
                .expect("closed");
            let mut next_repeat = closed + REPEAT_EVERY_MS;
            let mut late_steps = Vec::new();
            for _ in 0..CLOSED_RECORDS {
                now += frame_ms;
                while next_repeat <= now && next_repeat <= closed + REPEAT_FOR_MS {
                    world
                        .facet_message(&a, loadout(false), next_repeat)
                        .expect("closed again");
                    next_repeat += REPEAT_EVERY_MS;
                }
                counter += 1;
                let record = camera_record(counter, body, TURNED_VIEW, [0.0; 2], &moving, &before);
                before = moving.clone();
                let (result, moved) = world
                    .move_from_input(&a, &[record], now)
                    .expect("a new record");
                assert!(result.is_ok(), "{device} record {counter}: {result:?}");
                tick(&mut world, now);
                let settled = now >= closed + LOADOUT_CAMERA_SETTLE_MS;
                if settled {
                    let view = world.world.get::<Player>(entity).expect("player").view;
                    assert_eq!(
                        view.map(|view| view.yaw),
                        Some(TURNED_VIEW.yaw),
                        "{device} record {counter}: the look 700 ms after the close"
                    );
                }
                if now >= closed + LOADOUT_CAMERA_SETTLE_MS + START_RECORDS * frame_ms {
                    late_steps.push(moved.horizontal_distance(body));
                }
                body = moved;
            }
            assert!(
                late_steps.iter().all(|step| *step > 0.0),
                "{device}: the body runs on with the key held: {late_steps:?}"
            );
        }
    }

    #[test]
    fn the_inventory_camera_moves_no_body_until_it_glided_back() {
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        let loadout = |looking| ClientFacetMsg::LookingThroughLoadout {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            looking,
        };
        // The camera alone, one record per input: the body is the camera point.
        let sample = |record: u16, x: f32| {
            let camera = at(x);
            [InputRecord {
                u16_after_mask: record,
                bit_7: InputPosition::from_metres(camera.x, camera.y, camera.z),
                ..InputRecord::default()
            }]
        };
        let opened = NOW + ONE_SECOND_MS;
        world
            .facet_message(&a, loadout(true), opened)
            .expect("opened");
        // Live 2026-09-18: the inventory camera glided 3.6 m down toward the body.
        let (result, body) = world
            .move_from_input(&a, &sample(1, 1.0), opened + 1)
            .expect("a new record");
        assert_eq!(result, Ok(GroundCheck::Checked));
        assert_eq!(body, at(0.0), "the body stays while the inventory is open");
        assert_eq!(world.positions()[0].position, at(0.0));
        let closed = opened + ONE_SECOND_MS;
        world
            .facet_message(&a, loadout(false), closed)
            .expect("closed");
        let gliding = closed + LOADOUT_CAMERA_SETTLE_MS - 1;
        let _ = world.move_from_input(&a, &sample(2, 1.0), gliding);
        assert_eq!(
            world.positions()[0].position,
            at(0.0),
            "the camera still glides back"
        );
        let settled = closed + LOADOUT_CAMERA_SETTLE_MS;
        let (result, _) = world
            .move_from_input(&a, &sample(3, 1.0), settled)
            .expect("a new record");
        assert!(result.is_ok(), "{result:?}");
        let moved = world.positions()[0].position;
        assert!(
            moved.horizontal_distance(at(1.0)) < CLOSE_M && (moved.z - at(1.0).z).abs() < CLOSE_M,
            "moves count again: {moved:?}"
        );
    }

    #[test]
    fn a_move_back_never_goes_under_the_terrain() {
        /// The terrain height: the test players stand on it.
        const TERRAIN_M: f32 = 50.0;
        /// Live 2026-09-18: an estimate 1.8 m under the beach was accepted (tolerance 2 m).
        const UNDER_M: f32 = 1.8;
        /// Then the client stood 3 m under it, refused.
        const DEEP_M: f32 = 3.0;
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(FlatGround(TERRAIN_M)),
            slot("sim-a"),
            test_combat(),
            Arc::default(),
        );
        let a = connection(1);
        join(&mut world, 1, 0.0);
        let entity = world.player_by_number(1).expect("player");
        let under = Position {
            z: TERRAIN_M - UNDER_M,
            ..at(1.0)
        };
        let first = NOW + ONE_SECOND_MS;
        assert!(
            world.move_to(&a, under, first).is_ok(),
            "within the tolerance"
        );
        let deep = Position {
            z: TERRAIN_M - DEEP_M,
            ..at(1.0)
        };
        let refused = first + 1;
        assert_eq!(
            world.move_to(&a, deep, refused),
            Err(MoveError::Refused(MoveRefusal::OffGround))
        );
        assert_eq!(
            world.move_to(&a, deep, refused + REFUSED_RESYNC_MS),
            Err(MoveError::Refused(MoveRefusal::OffGround))
        );
        assert!(world.world.get::<Player>(entity).expect("player").moved);
        assert_eq!(
            world.positions()[0].position,
            at(0.0),
            "back to the last spot on the terrain, not to the one under it"
        );
    }

    #[test]
    fn refused_moves_for_a_while_move_the_player_back() {
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        let entity = world.player_by_number(1).expect("player");
        let refused_since_ms = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .refused_since_ms
        };
        let moved = |world: &SimWorld| world.world.get::<Player>(entity).expect("player").moved;
        let far = at(SPEED_MPS * 10.0);
        let first = NOW + 1;
        assert_eq!(
            world.move_to(&a, far, first),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert_eq!(refused_since_ms(&world), Some(first));
        assert!(
            !moved(&world),
            "one refused move only keeps the last good position"
        );
        let before = first + REFUSED_RESYNC_MS - 1;
        assert_eq!(
            world.move_to(&a, far, before),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert!(
            !moved(&world),
            "a short row of refused moves does not move the player"
        );
        let over = first + REFUSED_RESYNC_MS;
        assert_eq!(
            world.move_to(&a, far, over),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert!(
            moved(&world),
            "then the next own state moves the player back"
        );
        assert_eq!(refused_since_ms(&world), None, "the move-back ends the row");
        assert_eq!(
            world.move_to(&a, far, over + 1),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert_eq!(refused_since_ms(&world), Some(over + 1), "a new row starts");
        assert_eq!(
            world.move_to(&a, at(SPEED_MPS), over + REFUSED_RESYNC_MS),
            Ok(GroundCheck::NoGround)
        );
        assert_eq!(refused_since_ms(&world), None, "a good move ends the row");
    }

    #[test]
    fn an_admit_uses_the_given_entity_number() {
        let mut world = world();
        let login = world
            .admit(&admit_at(77, 0.0, true), NOW, SERVER_TIME)
            .expect("admit")
            .expect("login messages");
        assert_eq!(login.channel, MESSAGE_CHANNEL);
        assert!(login.reliable);
        /// 4970 follows the seven login messages.
        const LEFT_QUEUE_MESSAGE: usize = 1;
        assert_eq!(
            login.envelopes.len(),
            LOGIN_MESSAGE_TYPES.len() + LEFT_QUEUE_MESSAGE
        );
        let outgoing = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        assert_eq!(seen_by(&world, &outgoing, &connection(77)), vec![77]);
    }

    #[test]
    fn a_spawn_tells_the_client_whether_its_account_is_in_probation() {
        for in_probation in [false, true] {
            let mut world = world_with_spawns(Vec::new());
            world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
            let admit = Admit {
                account_in_probation: in_probation,
                ..admit_at(1, CELL_M / 2.0, true)
            };
            world.admit(&admit, NOW, SERVER_TIME).expect("admit");
            tick(&mut world, NOW + OWN_CARD_DELAY_MS);
            world.heard_from(&connection(1));
            let entity = world.player_by_number(1).expect("player");
            let player = world.world.get::<Player>(entity).expect("player");
            assert!(
                player.extra_members.iter().any(|member| matches!(
                    &member.state,
                    MemberState::PlayerComponent(state)
                        if state.account_in_probation == Some(in_probation)
                )),
                "{in_probation}"
            );
        }
    }

    #[test]
    fn a_login_saved_in_the_air_arrives_on_the_ground() {
        const GROUND_M: f32 = 20.0;
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(FlatGround(GROUND_M)),
            slot("sim-a"),
            test_combat(),
            Arc::default(),
        );
        let mut in_the_air = admit_at(1, 0.0, true);
        in_the_air.position.z = GROUND_M + MAX_ABOVE_GROUND_M + 1.0;
        world.admit(&in_the_air, NOW, SERVER_TIME).expect("admit");
        let departure = world.leave(&connection(1)).expect("left");
        assert_eq!(departure.position.z, GROUND_M);
    }

    #[test]
    fn a_resume_sends_no_login_messages() {
        let mut world = world();
        let login = world
            .admit(&admit_at(5, 0.0, false), NOW, SERVER_TIME)
            .expect("admit");
        assert_eq!(login, None);
        assert_eq!(world.players(), 1);
    }

    #[test]
    fn a_resume_of_a_player_that_is_here_keeps_it() {
        let mut world = world();
        let first = admit_at(1, 0.0, true);
        world.admit(&first, NOW, SERVER_TIME).expect("admit");
        world
            .move_to(&connection(1), at(SPEED_MPS), NOW + ONE_SECOND_MS)
            .expect("move");
        let resume = Admit {
            login: false,
            position: Point {
                x: 100.0,
                y: 10.0,
                z: 50.0,
            },
            ..first.clone()
        };
        assert_eq!(
            world.admit(&resume, NOW, SERVER_TIME).expect("resume"),
            None
        );
        assert_eq!(world.players(), 1);
        assert_eq!(world.positions()[0].position, at(SPEED_MPS));
        let other_entity = Admit {
            entity: 2,
            ..resume
        };
        assert!(world.admit(&other_entity, NOW, SERVER_TIME).is_err());
    }

    #[test]
    fn a_resumed_player_counts_its_handoffs_from_the_given_base() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let resumed = Admit {
            handoffs: RESUME_BASE,
            ..admit_at(1, BORDER_X + 50.0, false)
        };
        world.admit(&resumed, NOW, SERVER_TIME).expect("admit");
        let output = tick(&mut world, NOW);
        assert_eq!(output.handoffs[0].offer.handoffs, RESUME_BASE + 1);
    }

    #[test]
    fn a_resumed_player_goes_on_with_the_bundle_sequence() {
        let mut world = world();
        let resumed = Admit {
            bundles_sent: BUNDLES_BEFORE,
            ..admit_at(1, 0.0, false)
        };
        world.admit(&resumed, NOW, SERVER_TIME).expect("admit");
        let output = tick(&mut world, NOW);
        let bundle = bundle_of(&output.messages, &connection(1)).expect("bundle");
        assert_eq!(bundle.leading, Some(BUNDLES_BEFORE));
    }

    #[test]
    fn a_full_sim_refuses() {
        let mut world = world();
        for number in 1..=u64::from(MAX_PLAYERS) {
            join(&mut world, number, 0.0);
        }
        assert!(matches!(
            world.admit(&admit_at(9, 0.0, true), NOW, SERVER_TIME),
            Err(WorldError::Full)
        ));
    }

    #[test]
    fn players_see_themselves_first_and_others_inside_the_radius() {
        let mut world = world();
        let (a, b, c) = (connection(1), connection(2), connection(3));
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 50.0);
        join(&mut world, 3, 500.0);
        let outgoing = tick(&mut world, NOW).messages;
        assert_eq!(seen_by(&world, &outgoing, &a), vec![1, 2]);
        assert_eq!(seen_by(&world, &outgoing, &b), vec![2, 1]);
        assert_eq!(seen_by(&world, &outgoing, &c), vec![3]);
        assert!(
            outgoing
                .iter()
                .all(|out| out.channel != REPLICATION_CHANNEL || !out.reliable)
        );
    }

    /// What every connection saw in one tick: its bundle members by entity number and x.
    fn seen_by_all(world: &SimWorld, outgoing: &[Outgoing]) -> BTreeMap<u64, Vec<(u64, f32)>> {
        outgoing
            .iter()
            .filter(|out| out.channel == REPLICATION_CHANNEL)
            .map(|out| {
                (
                    out.connection.connection,
                    positions_seen_by(world, outgoing, &out.connection),
                )
            })
            .collect()
    }

    #[test]
    fn the_bundle_step_on_many_threads_gives_the_same_bundles() {
        /// A crowd of a large world, and one the old rule (64 players a thread) kept on one
        /// thread.
        const CROWDS: [u64; 2] = [300, 40];
        const THREADS: usize = 4;
        /// Each player sees its neighbours within the radius on both sides (four or five), so
        /// every bundle differs; a closer spacing only makes the cards of a debug build slow.
        const SPACING_M: f32 = 40.0;
        let crowd = |players: u64, threads| {
            let mut world = world_of(
                "sim-a",
                WorldSettings {
                    tick_threads: threads,
                    ..settings(MANY, players as u32)
                },
            );
            for number in 1..=players {
                join(&mut world, number, number as f32 * SPACING_M);
            }
            let messages = tick(&mut world, NOW).messages;
            seen_by_all(&world, &messages)
        };
        for players in CROWDS {
            assert!(players as usize / PLAYERS_PER_BUNDLE_THREAD >= THREADS);
            let one = crowd(players, 1);
            assert_eq!(one.len(), players as usize);
            assert_eq!(crowd(players, THREADS), one, "{players} players");
        }
    }

    #[test]
    fn only_the_nearest_are_in_the_bundle() {
        let mut world = world_of("sim-a", settings(TWO, MAX_PLAYERS + 1));
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 30.0);
        join(&mut world, 3, 10.0);
        join(&mut world, 4, 20.0);
        let outgoing = tick(&mut world, NOW).messages;
        assert_eq!(seen_by(&world, &outgoing, &connection(1)), vec![1, 3, 4]);
    }

    #[test]
    fn a_player_who_leaves_is_gone_from_the_next_bundles() {
        let mut world = world();
        let (a, b) = (connection(1), connection(2));
        let admit = admit_at(2, 10.0, true);
        join(&mut world, 1, 0.0);
        world.admit(&admit, NOW, SERVER_TIME).expect("b");
        let departure = world.leave(&b).expect("left");
        assert_eq!(departure.connection, b);
        assert_eq!(departure.character, admit.character);
        assert_eq!(departure.position, at(10.0));
        assert_eq!(departure.moved_at_ms, NOW);
        let outgoing = tick(&mut world, NOW).messages;
        assert_eq!(seen_by(&world, &outgoing, &a), vec![1]);
        assert_eq!(world.leave(&b), None);
    }

    #[test]
    fn a_connection_or_character_joins_once() {
        let mut world = world();
        let first = admit_at(1, 0.0, true);
        world.admit(&first, NOW, SERVER_TIME).expect("first");
        assert!(matches!(
            world.admit(&admit_at(1, 0.0, true), NOW, SERVER_TIME),
            Err(WorldError::AlreadyJoined(_))
        ));
        let same_character = Admit {
            connection: connection(2),
            entity: 2,
            ..first
        };
        assert!(matches!(
            world.admit(&same_character, NOW, SERVER_TIME),
            Err(WorldError::CharacterInWorld(_))
        ));
    }

    #[test]
    fn a_time_synch_goes_out_every_three_seconds() {
        let mut world = world();
        join(&mut world, 1, 0.0);
        let synchs = |output: TickOutput| {
            output
                .messages
                .iter()
                .filter(|out| out.channel == MESSAGE_CHANNEL)
                .flat_map(|out| &out.envelopes)
                .filter(|bytes| {
                    matches!(
                        ServerMessage::from_envelope(&Envelope::decode(bytes).expect("envelope")),
                        Some(Ok(ServerMessage::TimeSynch(_)))
                    )
                })
                .count()
        };
        assert_eq!(synchs(tick(&mut world, NOW + 1)), 0);
        assert_eq!(synchs(tick(&mut world, NOW + TIME_SYNCH_INTERVAL_MS)), 1);
        assert_eq!(
            synchs(tick(&mut world, NOW + TIME_SYNCH_INTERVAL_MS + 1)),
            0
        );
    }

    #[test]
    fn each_lookup_call_is_answered_at_once() {
        let mut world = world();
        join(&mut world, 1, 0.0);
        let contracts =
            nw_messages::FacetHeader::of(nw_messages::contracts::CONTRACTS_COMPONENT, 1);
        let lobbies = nw_messages::FacetHeader::of(0xe6db_502a_b7ab_2bb2, 1);
        let lookup = [7; nw_messages::wire::RAW_ID_LEN];
        world.lookup(
            &connection(1),
            &LookupRequest::Contracts {
                header: contracts,
                query: nw_messages::contracts::ParticipantQuery {
                    participant: nw_messages::contracts::Participant::NONE,
                    open_filter: nw_messages::contracts::open_filter::OPEN,
                    role_filter: nw_messages::contracts::role_filter::CREATOR,
                    page: 0,
                    page_size: 10,
                    kinds: vec![1],
                    tail: Vec::new(),
                },
                lookup,
            },
        );
        world.lookup(
            &connection(1),
            &LookupRequest::LobbyCounts {
                header: lobbies,
                activity: 1,
            },
        );
        world.lookup(
            &connection(2),
            &LookupRequest::SubArmies { header: lobbies },
        );
        let sent = world.take_messages();
        let answers = messages_to(&sent, 1);
        assert!(matches!(
            &answers[..],
            [ServerMessage::LobbyCounts(counts)] if counts.header == lobbies
                && counts.counts == vec![0; nw_messages::lookups::LOBBY_COUNT_SLOTS]
        ));
        assert!(
            messages_to(&sent, 2).is_empty(),
            "no answer for a connection without a player"
        );
        let jobs = world.take_economy_jobs();
        assert!(
            matches!(
                &jobs[..],
                [economy::EconomyJob::CharacterLookup { caller, wanted }]
                    if caller.header == contracts && caller.request == lookup && wanted.open
            ),
            "the trading post answers the contracts lookup from the world database"
        );
    }

    #[test]
    fn a_position_that_is_not_finite_cannot_join() {
        let mut world = world();
        assert!(matches!(
            world.admit(&admit_at(1, f32::NAN, true), NOW, SERVER_TIME),
            Err(WorldError::NotFinite)
        ));
        assert_eq!(world.players(), 0);
    }

    #[test]
    fn a_gateway_that_stops_takes_its_players_out() {
        let mut world = world();
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 0.0);
        let gateway = BusId::try_from("gw-1".to_owned()).expect("id");
        let mut gone: Vec<u64> = world
            .leave_gateway(&gateway)
            .into_iter()
            .map(|departure| departure.connection.connection)
            .collect();
        gone.sort_unstable();
        assert_eq!(gone, vec![1, 2]);
        assert_eq!(world.players(), 0);
        assert_eq!(world.positions(), Vec::new());
    }

    #[test]
    fn many_visible_players_go_out_in_bundles_that_fit_one_datagram() {
        const PLAYERS: u64 = 100;
        let mut world = world_of("sim-a", settings(MANY, PLAYERS as u32));
        let viewer = connection(1);
        for number in 1..=PLAYERS {
            join(&mut world, number, 1.0);
        }
        let outgoing = tick(&mut world, NOW).messages;
        let bundles = outgoing
            .iter()
            .filter(|out| out.connection == viewer && out.channel == REPLICATION_CHANNEL)
            .count();
        assert!(bundles > 1);
        // Every bundle but the territory claims' (slot 2), which retail also sends over several
        // chunks.
        let carries_claims = |out: &&Outgoing| {
            SlotRead::of(&bundle_in(&out.envelopes[0]))
                .expect("read")
                .updates
                .iter()
                .any(|update| {
                    u64::from(update.interest) == nw_messages::LAND_CLAIM_MANAGER_INTEREST
                })
        };
        for out in outgoing
            .iter()
            .filter(|out| out.channel == REPLICATION_CHANNEL)
            .filter(|out| !carries_claims(out))
        {
            let payload = encode_server_messages(&[&out.envelopes[0]]).expect("payload");
            assert!(payload.len() <= MAX_CHUNK_PAYLOAD, "{}", payload.len());
        }
        // The largest bundle: the largest sequence, entity numbers and slots, every group with
        // its card, and as many stops as one bundle takes.
        let largest_number = u64::MAX >> LARGEST_NUMBER_SHIFT;
        let mut slots = Slots::restored(
            (0..MAX_BUNDLE_MEMBERS as u64)
                .map(|offset| (offset, u16::MAX - MAX_BUNDLE_MEMBERS as u16 + offset as u16))
                .collect(),
            Vec::new(),
        );
        slots.keep_only(&[]);
        let full: Vec<BundleGroup> = (0..MAX_BUNDLE_MEMBERS as u64)
            .filter_map(|offset| {
                remote_group(
                    u16::MAX - offset as u16,
                    largest_number - offset,
                    EntityKind::REMOTE_PLAYER,
                    at(0.0),
                    true,
                )
                .expect("encode")
            })
            .collect();
        // The largest sequence that leaves room for the next bundles of this tick.
        let sequence = largest_number - MAX_BUNDLE_MEMBERS as u64;
        let envelopes =
            members::bundles(sequence, LOGIN_CLIENT_CONTEXT, &mut slots, full).expect("bundles");
        for envelope in &envelopes {
            let payload = encode_server_messages(&[envelope]).expect("payload");
            assert!(payload.len() <= MAX_CHUNK_PAYLOAD, "{}", payload.len());
        }
    }

    /// A world of the first of two sims, with a player 50 m inside the second sim's cells and
    /// a viewer near it on this side.
    fn border_world() -> (SimWorld, ConnectionRef, ConnectionRef) {
        let mut world = world();
        assert!(
            world
                .set_table(&table(&["sim-a", "sim-b"]))
                .expect("table")
                .is_empty()
        );
        join(&mut world, 1, BORDER_X + 50.0);
        join(&mut world, 2, BORDER_X - 20.0);
        (world, connection(1), connection(2))
    }

    #[test]
    fn a_player_past_the_margin_is_handed_off_and_frozen() {
        let (mut world, mover, viewer) = border_world();
        let first = tick(&mut world, NOW);
        assert_eq!(first.handoffs.len(), 1);
        let start = &first.handoffs[0];
        assert_eq!(start.target, slot("sim-b"));
        assert_eq!(start.offer.connection, mover);
        assert_eq!(start.offer.entity, 1);
        assert_eq!(start.offer.handoffs, 1);
        assert_eq!(start.offer.position.x, BORDER_X + 50.0);
        assert!(bundle_of(&first.messages, &mover).is_none(), "frozen");
        assert_eq!(seen_by(&world, &first.messages, &viewer), vec![2, 1]);
        assert_eq!(
            world.move_to(&mover, at(BORDER_X + 51.0), NOW + ONE_SECOND_MS),
            Err(MoveError::Frozen)
        );
        assert!(tick(&mut world, NOW + 1).handoffs.is_empty());
        let near = world_with_one_near_the_border();
        assert!(near.is_empty());
    }

    /// A player 3 m past the border (inside the margin) is not handed off.
    fn world_with_one_near_the_border() -> Vec<HandoffStart> {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X + MARGIN_M - 2.0);
        tick(&mut world, NOW).handoffs
    }

    #[test]
    fn an_answered_handoff_moves_or_keeps_the_player() {
        let (mut world, mover, _) = border_world();
        tick(&mut world, NOW);
        assert_eq!(world.handoff_done(&mover, None, NOW), HandoffEnd::Kept);
        assert_eq!(
            world.move_to(&mover, at(BORDER_X + 51.0), NOW + A_BIT_LATER_MS),
            Ok(GroundCheck::NoGround)
        );
        assert!(tick(&mut world, NOW + A_BIT_LATER_MS).handoffs.is_empty());
        let again = tick(&mut world, NOW + RETRY_MS);
        assert_eq!(again.handoffs.len(), 1);
        assert_eq!(
            world.handoff_done(&mover, Some(&slot("sim-b").id), NOW + RETRY_MS),
            HandoffEnd::Moved
        );
        assert_eq!(world.players(), 1);
        assert_eq!(
            world.handoff_done(&mover, Some(&slot("sim-b").id), NOW),
            HandoffEnd::Gone
        );
    }

    #[test]
    fn a_taken_player_keeps_its_number_sequence_and_budget() {
        let (mut old, mover, _) = border_world();
        tick(&mut old, NOW);
        let mut offer = tick_offer(&mut old);
        assert_eq!(offer.name, player_name(1), "the name crosses");
        // The client tied a slot to the viewer before the handoff.
        offer.slots = vec![(2, slots::FIRST_REMOTE_INTEREST)];
        offer.bundles_sent = BUNDLES_BEFORE;
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        assert_eq!(
            new.positions()[0].moved_at_ms,
            NOW - offer.move_age_ms,
            "the move time crosses as an age"
        );
        assert_eq!(new.snapshot().0[0].name, offer.name);
        let output = tick(&mut new, NOW);
        let bundle = bundle_of(&output.messages, &mover).expect("bundle");
        assert_eq!(bundle.leading, Some(BUNDLES_BEFORE));
        assert_eq!(
            bundle.index_block.map(|block| block.indexes),
            Some(vec![slots::FIRST_REMOTE_INTEREST]),
            "the taker does not see the viewer, so it stops the viewer's slot"
        );
        assert_eq!(seen_by(&new, &output.messages, &mover), vec![1]);
        let reach = BORDER_X + 50.0 + offer.budget_m;
        assert_eq!(
            new.move_to(&mover, at(reach + 1.0), NOW),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert_eq!(
            new.move_to(&mover, at(reach - 0.5), NOW),
            Ok(GroundCheck::NoGround)
        );
        assert!(matches!(
            new.take(&offer, NOW, SERVER_TIME),
            Err(WorldError::AlreadyJoined(_))
        ));
        assert!(
            !new.cancel(&mover, offer.handoffs + 1, &slot("sim-a").id),
            "a cancel of another attempt"
        );
        assert!(new.cancel(&mover, offer.handoffs, &slot("sim-a").id));
        assert_eq!(new.players(), 0);
        assert!(!new.cancel(&mover, offer.handoffs, &slot("sim-a").id));
    }

    #[test]
    fn a_taken_player_keeps_its_raw_id() {
        /// A number no other test of this process gives a raw id: the taker stands for another
        /// process, where the player has no id yet.
        const TAKEN: u64 = 0x3d00_0000_0001;
        let (mut old, mover, _) = border_world();
        tick(&mut old, NOW);
        let mut offer = tick_offer(&mut old);
        assert_eq!(
            offer.gde_ref,
            raw_id_of_entity(offer.entity),
            "the giver's id crosses"
        );
        // An id the taker's process never made, of the dynamic form.
        let mut carried = offer.gde_ref;
        carried[0] ^= 0x02;
        carried[nw_messages::RAW_ID_LEN - 1] ^= 0xff;
        offer.entity = TAKEN;
        offer.gde_ref = carried;
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        assert_eq!(raw_id_of_entity(TAKEN), carried);
        let output = tick(&mut new, NOW);
        let bundle = bundle_of(&output.messages, &mover).expect("bundle");
        let own_card = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find_map(|update| update.card.filter(|_| update.is_local_player()))
            .expect("the own card");
        assert_eq!(
            own_card.gde_ref,
            Some(carried),
            "the client keeps knowing it by that id"
        );
    }

    /// The offer of the frozen player of a border world.
    fn tick_offer(world: &mut SimWorld) -> HandoffOffer {
        let mover = connection(1);
        world.handoff_done(&mover, None, NOW);
        tick(world, NOW + RETRY_MS).handoffs[0].offer.clone()
    }

    #[test]
    fn ghosts_are_seen_and_expire() {
        let mut world = world();
        join(&mut world, 1, 0.0);
        let ghost = |entity, x| Ghost {
            entity,
            position: Point {
                x,
                y: 10.0,
                z: 50.0,
            },
            mob: None,
            player: None,
        };
        world.set_ghosts(
            &slot("sim-b").id,
            vec![
                ghost(GHOST_NUMBER, 10.0),
                ghost(1, 20.0),
                ghost(7, f32::NAN),
            ],
            NOW,
        );
        let outgoing = tick(&mut world, NOW).messages;
        assert_eq!(
            positions_seen_by(&world, &outgoing, &connection(1)),
            vec![(1, 0.0), (GHOST_NUMBER, 10.0)]
        );
        let later = tick(&mut world, NOW + GHOST_TTL_MS + 1).messages;
        assert_eq!(seen_by(&world, &later, &connection(1)), vec![1]);
    }

    #[test]
    fn players_near_a_border_become_ghosts_of_the_neighbour() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 50.0);
        join(&mut world, 2, 100.0);
        let ghosts = tick(&mut world, NOW).ghosts;
        assert_eq!(ghosts.len(), 1);
        let (target, entities) = &ghosts[0];
        assert_eq!(target, &slot("sim-b").id);
        let numbers: Vec<u64> = entities.iter().map(|ghost| ghost.entity).collect();
        assert_eq!(numbers, vec![1]);
    }

    #[test]
    fn an_empty_ghost_list_follows_a_full_one() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 50.0);
        assert_eq!(tick(&mut world, NOW).ghosts.len(), 1);
        world.leave(&connection(1));
        let cleared = tick(&mut world, NOW + 1).ghosts;
        assert_eq!(cleared, vec![(slot("sim-b").id, Vec::new())]);
        assert!(tick(&mut world, NOW + 2).ghosts.is_empty());
    }

    #[test]
    fn a_sim_missing_from_the_table_drops_its_players() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 0.0);
        let mut restarted = table(&["sim-a", "sim-b"]);
        restarted.sims[0].generation = GENERATION + 1;
        assert_eq!(world.set_table(&restarted).expect("table").len(), 2);
        assert_eq!(world.players(), 0);
        join(&mut world, 3, BORDER_X + 50.0);
        assert!(
            tick(&mut world, NOW).handoffs.is_empty(),
            "no table, no handoff"
        );
    }

    #[test]
    fn the_same_table_again_is_not_applied_again() {
        // Run 13: the director sends its table every second; applying it walked every spawn and
        // made a wake scan of every player again.
        let mut world = world_with_spawns(vec![test_spawn(CELL_M / 2.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, CELL_M / 2.0);
        tick(&mut world, NOW);
        let (_, scans) = world.mob_work();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        tick(&mut world, NOW + 33);
        assert_eq!(world.mob_work().1, scans, "no new wake scan");
        world.set_table(&table(&["sim-b", "sim-a"])).expect("table");
        let changes = world.take_mob_changes();
        assert_eq!(changes.removed, 1, "a changed table still applies");
    }

    #[test]
    fn a_table_of_another_size_is_ignored() {
        let mut world = world();
        let mut wrong = table(&["sim-a", "sim-b"]);
        wrong.owners.pop();
        assert_eq!(world.set_table(&wrong), Err(TableError::WrongSize));
        join(&mut world, 1, BORDER_X + 50.0);
        assert!(tick(&mut world, NOW).handoffs.is_empty());
    }

    /// The turns a record, degrees (positive to the left), of a back roll's path through the sim's
    /// own input path with the installed tables, from the record a side input starts. The run of
    /// the VM test 2026-12-10 (player 3000, records 1897 to 1921), Observed: a run to the left,
    /// the dodge with no forward or back input (a back roll, `BackNav`) and the roll's last
    /// stamina, then 5 records later the right input alone. Keys: the left key, then the left and
    /// the right key, then the right key. Pad: the stick to the left, then at rest, then to the
    /// body's right: the stick's run turned the pad's body to the camera's left, and the runner
    /// reads the stick against the body ([`cage::runner_facing_yaw`]), so the body's right is the
    /// camera's forward.
    #[cfg(feature = "local-data")]
    fn back_roll_turns_by_a_side_input(device: nw_messages::client_keys::InputDevice) -> Vec<f32> {
        use nw_messages::alc::LookDir;
        use nw_messages::client_keys::{ClientControls, ClientKey, InputDevice};
        /// The live camera yaw (record 1915).
        const VIEW: LookDir = LookDir {
            yaw: 1.289,
            pitch: 0.0,
        };
        const JOIN_X: f32 = 5.0;
        const LIVE_SETTINGS: u32 = 38_857;
        const LEFT_UNTIL: u16 = 5;
        const DODGE: u16 = 6;
        const BOTH_UNTIL: u16 = 10;
        const LAST: u16 = 16;
        const STICK_LEFT: [f32; 2] = [-1.0, 0.0];
        const STICK_AT_REST: [f32; 2] = [0.0, 0.0];
        const STICK_BODY_RIGHT: [f32; 2] = [0.0, 1.0];
        let mut world = runner_world();
        join(&mut world, 1, JOIN_X);
        let entity = world.by_connection[&connection(1)];
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            player.gear = gear::tests::starter_gear();
            player.slayer.set_settings(LIVE_SETTINGS);
        }
        tick(&mut world, NOW);
        let mut before = ClientControls::new(device);
        let mut last = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let mut ways = Vec::new();
        for counter in 1..=LAST {
            let (keys, stick): (&[ClientKey], [f32; 2]) = match (device, counter) {
                (InputDevice::Keys, _) if counter <= LEFT_UNTIL => {
                    (&[ClientKey::Left], STICK_AT_REST)
                }
                (InputDevice::Keys, DODGE) => (
                    &[ClientKey::Left, ClientKey::Right, ClientKey::Dodge],
                    STICK_AT_REST,
                ),
                (InputDevice::Keys, _) if counter <= BOTH_UNTIL => {
                    (&[ClientKey::Left, ClientKey::Right], STICK_AT_REST)
                }
                (InputDevice::Keys, _) => (&[ClientKey::Right], STICK_AT_REST),
                (_, _) if counter <= LEFT_UNTIL => (&[], STICK_LEFT),
                (_, DODGE) => (&[ClientKey::Dodge], STICK_AT_REST),
                (_, _) if counter <= BOTH_UNTIL => (&[], STICK_AT_REST),
                (_, _) => (&[], STICK_BODY_RIGHT),
            };
            let controls = ClientControls::new(device)
                .with_keys(keys)
                .with_stick(stick);
            let record = camera_record(counter, last, VIEW, [0.0; 2], &controls, &before);
            before = controls;
            let at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let _ = world.move_from_input(&connection(1), &[record], at);
            if counter == DODGE {
                world
                    .world
                    .get_mut::<Player>(entity)
                    .expect("player")
                    .stamina = stamina::Stamina::restored(0.0);
            }
            let now = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            if counter >= BOTH_UNTIL {
                ways.push((now.y - last.y).atan2(now.x - last.x).to_degrees());
            }
            last = now;
        }
        ways.windows(2).map(|pair| pair[1] - pair[0]).collect()
    }

    /// The keyboard back roll of [`back_roll_turns_by_a_side_input`] turns as the client did.
    /// Observed (client trace, the same records): the body turned 4.4, 4.1, 3.6, 3.3 and 3.0
    /// degrees a record to the left (the `BackNav` case of the `Dodge` facing activity, rate 0.1,
    /// toward 45 degrees left of the camera); the roll's path turns with the body.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_keyboard_back_roll_turned_by_a_side_key_turns_left_as_the_client_did() {
        const CLIENT_TURN_DEG: [f32; 5] = [4.4, 4.1, 3.6, 3.3, 3.0];
        const TURN_TOLERANCE_DEG: f32 = 0.5;
        let turns = back_roll_turns_by_a_side_input(nw_messages::client_keys::InputDevice::Keys);
        for (record, (turn, client)) in turns.iter().zip(CLIENT_TURN_DEG).enumerate() {
            assert!(
                (turn - client).abs() <= TURN_TOLERANCE_DEG,
                "record {record} after the side key: turned {turn:.2} deg, the client {client}: {turns:?}"
            );
        }
    }

    /// The pad back roll of [`back_roll_turns_by_a_side_input`] turns to the left at the `Dodge`
    /// facing activity's rate 0.1 (each turn 0.9 of the turn before), as the keyboard roll, with
    /// the stick to the body's right: the activity's cases read the stick against the body
    /// (`AnalogInput` with `character_relative`, `playeractions_dodge.actionlist`). No client
    /// trace of a pad roll exists; the rate is the table's.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_pad_back_roll_turned_by_the_stick_turns_left_at_the_facing_rate() {
        const POST_DODGE_RATE: f32 = 0.1;
        const RATIO_TOLERANCE: f32 = 0.02;
        // The stick's first right record does not turn the path yet (the probe of 2026-12-11);
        // whether retail does the same is Unknown, so the turns count from the first one.
        let turns: Vec<f32> =
            back_roll_turns_by_a_side_input(nw_messages::client_keys::InputDevice::Pad)
                .into_iter()
                .skip_while(|turn| *turn == 0.0)
                .collect();
        assert!(!turns.is_empty(), "the pad roll turns");
        assert!(
            turns.iter().all(|turn| *turn > 0.0),
            "every turn to the left: {turns:?}"
        );
        for pair in turns.windows(2) {
            let ratio = pair[1] / pair[0];
            assert!(
                (ratio - (1.0 - POST_DODGE_RATE)).abs() <= RATIO_TOLERANCE,
                "each turn 0.9 of the turn before: {turns:?}"
            );
        }
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! `config/sim.toml` with `NW_SIM_` overrides (M4 spec sections 6.3 and 7, M5 spec section 7.1,
//! M6-A spec section 9).

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use nw_bus::BusId;
use nw_common::config::{ConfigError, SECRET_ENV_PREFIX, load_config};
use nw_db::DatabaseConfig;
use std::sync::Arc;

use nw_content::combat::{CombatData, CombatRows};
use nw_content::instances::{InstanceCatalog, InstanceKind, TrialGroup};
use nw_content::leaderboards::{RotationCalendar, RotationSettings};
use nw_content::perks::RarityScales;
use nw_content::resets::ResetClock;
use nw_messages::LevelSpec;
use nw_sim_core::{CellBounds, MoveLimits, MoveLimitsError, StartBeach, TICKS_PER_SECOND};
use serde::Deserialize;
use uuid::Uuid;

use crate::combat::CombatSettings;
use crate::mob_ai::{AiRates, MobAi};
use crate::mobs::VitalsSpawn;
use crate::trading_post::TradingPostConfig;
use crate::world::WorldSettings;

/// Most players and ghosts one player may see (our choice). Retail's 45-vs-45 war showed one
/// client 180 other players (replication note); the per-tick budget (24 remote groups, about
/// 1 KB) keeps the bytes of any number bounded, and each seen player costs a slot and a card
/// refresh every 30 bundles: at 500, about 17 cards per tick.
pub const MAX_VISIBLE_PLAYERS: usize = 500;

/// Environment prefix of `sim` overrides.
pub const SIM_ENV_PREFIX: &str = "NW_SIM_";
/// `tick_threads` value for every core of the PC.
pub const ALL_CORES: usize = 0;
/// One tick, rounded up to whole milliseconds: the shortest ghost lifetime.
pub const TICK_MS: u64 = 1000_u64.div_ceil(TICKS_PER_SECOND);

/// Default share of a player's damage that mob armor takes off (nwdb, M6-A spec F7).
pub const DEFAULT_ARMOR_SHARE: f64 = 0.35;
/// Default quiet time before an awake mob without a target sleeps (our engineering choice: a
/// sleeping mob costs nothing).
pub const DEFAULT_SLEEP_AFTER_MS: u64 = 30_000;
/// Default melee reach of a player's attack request without a swing.
pub const DEFAULT_ATTACK_REACH_M: f32 = 3.0;
/// Default reach margin for the lag between client and server.
pub const DEFAULT_REACH_MARGIN_M: f32 = 1.0;
/// Default shortest time between two attacks of a player: the retail sword's hit spacing, the
/// fastest of the tutorial weapons (swing note: sword 400, axe 700, hammer 830 ms).
pub const DEFAULT_MIN_ATTACK_INTERVAL_MS: u64 = 400;
/// Default mob respawn: the median of retail (Observed, play test note of 2026-11-30: 105 kills
/// at spawners whose slice says 360 s came back after a median of 128.8 s, 82 of them after 90 s
/// or more, and one spawn after the same time in each ledger; the beach's first mate came back
/// after 62.0 s). The rule that gives each spawn its own time is Unknown; one time for every
/// spawn is the owner's choice until it is known.
pub const DEFAULT_MOB_RESPAWN_MS: u64 = 129_000;
/// Default shortest time from a death to a respawn request: below the lowest captured gap
/// (M6-B spec F7).
pub const DEFAULT_MIN_RESPAWN_MS: u64 = 2_000;
/// Default `u32` of a spawn card's `AssetId` (always 2 per the packet catalog field note).
pub const DEFAULT_ASSET_SUB_ID: u32 = 2;
/// Default loot drop multiplier: the game data's drop chance, as retail.
pub const DEFAULT_LOOT_DROP_MULTIPLIER: f64 = 1.0;

/// Section `[combat]` (M6-A spec section 9).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CombatConfig {
    /// The player row of `VitalsBaseData`.
    pub player_vitals_id: String,
    /// The player weapon row of `WeaponItemDefinitions`.
    pub weapon_id: String,
    /// The unique id of the player's damage table, where its attack rows are.
    pub damage_table: String,
    /// Share of a player's damage that mob armor takes off, 0 to below 1.
    pub armor_share: f64,
    /// A player this near wakes a mob; absent means `interest_radius_m`.
    pub wake_radius_m: Option<f32>,
    /// Quiet time before an awake mob without a target sleeps.
    pub sleep_after_ms: u64,
    /// Melee reach of a player's attack request without a swing.
    pub attack_reach_m: f32,
    /// Extra reach allowed for lag.
    pub reach_margin_m: f32,
    /// Shortest time between two attacks of a player.
    pub min_attack_interval_ms: u64,
    /// Time from a mob's death to its respawn.
    pub mob_respawn_ms: u64,
    /// Shortest time from a player's death to a respawn on its request.
    pub min_respawn_ms: u64,
    /// A fixed seed of the dice (crits, loot, crafting, salvage, fishing, gathering): a replay
    /// or a test. `None`: each start rolls a new seed, so no two starts and no two sims roll
    /// the same sequence.
    pub seed: Option<u64>,
    /// The `u32` of a mob's spawn card `AssetId`.
    pub asset_sub_id: u32,
    /// Times a mob type's `LootDropChance` (at most a sure drop): 1.0 is the game data's chance,
    /// 2.0 twice as many kills roll loot, 0.5 half as many.
    pub loot_drop_multiplier: f64,
    /// The share of dropped uncommon items that stay uncommon
    /// ([`nw_content::perks::RarityScales`]): 1.0 is the game data; the rest drop as common.
    pub loot_uncommon_scale: f64,
    /// The share of dropped rare items that stay rare; the rest drop one rarity lower.
    pub loot_rare_scale: f64,
    /// The share of dropped epic items that stay epic; the rest drop one rarity lower.
    pub loot_epic_scale: f64,
    /// The share of dropped legendary items that stay legendary; the rest drop one rarity
    /// lower.
    pub loot_legendary_scale: f64,
}

impl Default for CombatConfig {
    fn default() -> Self {
        let rows = CombatRows::default();
        Self {
            player_vitals_id: rows.player_vitals_id,
            weapon_id: rows.weapon_id,
            damage_table: rows.damage_table,
            armor_share: DEFAULT_ARMOR_SHARE,
            wake_radius_m: None,
            sleep_after_ms: DEFAULT_SLEEP_AFTER_MS,
            attack_reach_m: DEFAULT_ATTACK_REACH_M,
            reach_margin_m: DEFAULT_REACH_MARGIN_M,
            min_attack_interval_ms: DEFAULT_MIN_ATTACK_INTERVAL_MS,
            mob_respawn_ms: DEFAULT_MOB_RESPAWN_MS,
            min_respawn_ms: DEFAULT_MIN_RESPAWN_MS,
            seed: None,
            asset_sub_id: DEFAULT_ASSET_SUB_ID,
            loot_drop_multiplier: DEFAULT_LOOT_DROP_MULTIPLIER,
            loot_uncommon_scale: RarityScales::GAME_DATA.uncommon,
            loot_rare_scale: RarityScales::GAME_DATA.rare,
            loot_epic_scale: RarityScales::GAME_DATA.epic,
            loot_legendary_scale: RarityScales::GAME_DATA.legendary,
        }
    }
}

impl CombatConfig {
    /// The datasheet rows of this config.
    pub fn rows(&self) -> CombatRows {
        CombatRows {
            player_vitals_id: self.player_vitals_id.clone(),
            weapon_id: self.weapon_id.clone(),
            damage_table: self.damage_table.clone(),
        }
    }

    fn validate(&self, interest_radius_m: f32) -> Result<(), SimConfigError> {
        let invalid = |key, reason| Err(SimConfigError::Invalid { key, reason });
        let positive = |value: f32| value.is_finite() && value > 0.0;
        if !positive(self.attack_reach_m) {
            return invalid("combat.attack_reach_m", "must be a finite number above 0");
        }
        if !(self.reach_margin_m.is_finite() && self.reach_margin_m >= 0.0) {
            return invalid(
                "combat.reach_margin_m",
                "must be a finite number of at least 0",
            );
        }
        let times = [
            self.sleep_after_ms,
            self.min_attack_interval_ms,
            self.mob_respawn_ms,
            self.min_respawn_ms,
        ];
        if times.contains(&0) {
            return invalid("combat.times", "must be above 0");
        }
        let share = |value: f64| (0.0..1.0).contains(&value);
        if !share(self.armor_share) {
            return invalid("combat.armor_share", "must be at least 0 and below 1");
        }
        if !positive(self.wake_radius_m.unwrap_or(interest_radius_m)) {
            return invalid("combat.wake_radius_m", "must be a finite number above 0");
        }
        let rarity_share = |value: f64| (0.0..=1.0).contains(&value);
        for (key, value) in [
            ("combat.loot_uncommon_scale", self.loot_uncommon_scale),
            ("combat.loot_rare_scale", self.loot_rare_scale),
            ("combat.loot_epic_scale", self.loot_epic_scale),
            ("combat.loot_legendary_scale", self.loot_legendary_scale),
        ] {
            if !rarity_share(value) {
                return invalid(key, "must be at least 0 and at most 1");
            }
        }
        Ok(())
    }

    /// The rarity shares of the loot settings ([`nw_content::perks::RarityScales`]).
    pub const fn rarity_scales(&self) -> RarityScales {
        RarityScales {
            uncommon: self.loot_uncommon_scale,
            rare: self.loot_rare_scale,
            epic: self.loot_epic_scale,
            legendary: self.loot_legendary_scale,
        }
    }
}

/// The whole `sim` configuration.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimConfig {
    /// This sim's id in bus subjects; unique in the world.
    pub sim_id: BusId,
    /// The block of entity numbers of the mobs this sim makes beside its level spawns (summons,
    /// personal, event and GM mobs); unique among the open-map sims of a level, below
    /// [`crate::mobs::MOB_ID_BLOCKS`]. The world director gives no cells to a second sim with a
    /// block that a live sim holds.
    pub mob_id_block: u16,
    /// The world, the same `[[world]] id` as in `config/edge.toml`.
    pub world_id: Uuid,
    /// NATS, internal only.
    pub nats_url: String,
    /// The world database.
    pub world_database: DatabaseConfig,
    /// The environment variable with the world database password; it starts with `NW_SECRET_`.
    pub world_database_password_env: String,
    /// The global database: the sim adds the leaderboard stats there.
    pub global_database: DatabaseConfig,
    /// The environment variable with the global database password; it starts with `NW_SECRET_`.
    pub global_database_password_env: String,
    /// The leaderboard rotations.
    pub leaderboards: RotationSettings,
    /// The pinned client build file.
    pub client_build_config: PathBuf,
    /// The `edge-http` config whose `[remote_config]` sets the sim reads its gameplay values
    /// from: the same layers the client gets (`crate::gameplay`).
    pub edge_config: PathBuf,
    /// The server's daily and weekly resets (loot limits, recipe cooldowns, instance refreshes,
    /// gather locks).
    pub resets: ResetClock,
    /// The open map level; the same as the director's.
    pub level: String,
    /// IGW: duration percentage for normal logging and mining, to align the server with the
    /// client progress ring. 100 restores the original duration.
    #[serde(default = "default_logging_mining_duration_percent")]
    pub logging_mining_duration_percent: u32,
    /// Most players in this sim.
    pub max_players: u32,
    /// Players see each other inside this radius, in metres.
    pub interest_radius_m: f32,
    /// Most other players and ghosts a player sees: those fighting it, then the nearest. Not a
    /// bundle limit: bundles split by bytes, and the per-tick budget picks who goes in each tick.
    pub max_visible_players: usize,
    /// How far a position may be below the ground, in metres.
    pub ground_tolerance_m: f32,
    /// How far a position may be above the ground, in metres.
    pub max_height_above_ground_m: f32,
    /// The run speed of the datasheets (`ServerValidatedCanRun`), in metres per second.
    pub run_speed_mps: f32,
    /// How much faster than `run_speed_mps` a move may be, as a share (1.2 is 120 % more).
    pub speed_margin: f32,
    /// Longest burst of movement that the distance budget holds, in seconds.
    pub burst_seconds: f32,
    /// How far into another sim's cells a player goes before its handoff starts, in metres.
    pub handoff_margin_m: f32,
    /// Longest wait for the answer to a handoff.
    pub handoff_timeout_ms: u64,
    /// Wait after a refused or late handoff, and after a take, before the next handoff.
    pub handoff_retry_ms: u64,
    /// How long inputs of a handed-off connection go on to the new sim.
    pub forward_ttl_ms: u64,
    /// Ghosts of another sim not renewed for this long are dropped.
    pub ghost_ttl_ms: u64,
    /// Threads of the bundle step; 0 means every core of the PC.
    pub tick_threads: usize,
    /// Time between position saves.
    pub save_interval_ms: u64,
    /// Time between heartbeats.
    pub heartbeat_interval_ms: u64,
    /// Missed gateway heartbeats before its players leave.
    pub heartbeat_misses: u32,
    /// Internal Prometheus listener.
    pub metrics_listen: SocketAddr,
    /// `tracing` filter, for example `info`.
    pub log_filter: String,
    /// The play log's folder: what players do (logins, quest steps, interactions, attacks,
    /// deaths, corrections, places) goes there too, one file a day named by the sim's id
    /// ([`nw_common::logging::PlayLog`]). Unset is off.
    #[serde(default)]
    pub play_log_dir: Option<PathBuf>,
    /// The late tick trace file (`crate::tail_trace`): a line for each late tick and one in 100
    /// ticks. Unset is off. A load test tool, not for normal play.
    #[serde(default)]
    pub tail_trace: Option<PathBuf>,
    /// Mobs and combat.
    #[serde(default)]
    pub combat: CombatConfig,
    /// How often the mobs' trees run.
    #[serde(default)]
    pub mob_ai: AiRates,
    /// The admin tool.
    #[serde(default)]
    pub admin: AdminSection,
    /// The trading post's durations, limits, fees and taxes.
    #[serde(default)]
    pub trading_post: TradingPostConfig,
    /// What this sim runs: cells of the open map, or one instance at a time.
    #[serde(default)]
    pub role: SimRole,
    /// Longest wait for the director's answer to an expedition request (it asks the social
    /// service and opens the instance first).
    #[serde(default = "default_instance_request_timeout_ms")]
    pub instance_request_timeout_ms: u64,
    /// Test worlds only: the tools a new character wears at its first spawn (retail gives a new
    /// character no tool). Empty in every world players use.
    #[serde(default)]
    pub start_tools: Vec<StartTool>,
    /// The game modes this sim keeps closed: a queue join of one gets the answer of a mode that
    /// does not run here (1234), an entrance of a closed trial group the answer
    /// `ScheduledNotAvailable`. An operator closes a mode whose run is not complete on this
    /// build. Empty by default: every mode of the catalog is open.
    #[serde(default)]
    pub closed_queues: Vec<ClosableMode>,
    /// Whether the mobs walk on the walk map (`nw_sim_core::walk_map`): a mob then takes no step
    /// onto a place where its body does not stand. On by default since 2026-11-27 (the project
    /// owner's order after two days of live play with it on: off by default, no operator
    /// tests it); `false` turns it off.
    #[serde(default = "default_mob_walk_map")]
    pub mob_walk_map: bool,
    /// How far the own state numbers run ahead of the client's input counter, records
    /// ([`Self::own_state_lead_records`]). Left out: 0, retail's numbering: the client corrects
    /// its own player to the server's place.
    #[serde(default)]
    pub own_state_lead: Option<u16>,
    /// The beach a new character goes to after the tutorial (a tutorial sim reads it). Left
    /// out, each character gets a random one.
    #[serde(default)]
    pub start_beach: StartBeachChoice,
    /// The seconds before a maintenance close at which the players hear the time left
    /// ([`crate::maintenance`]), each above 0. Left out: [`DEFAULT_MAINTENANCE_MARKS_S`].
    #[serde(default = "default_maintenance_marks_s")]
    pub maintenance_marks_s: Vec<u64>,
}

/// The beach a new character goes to after the tutorial (`start_beach`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartBeachChoice {
    /// One of the beaches, each with the same chance.
    #[default]
    Random,
    /// The beach south of Monarch's Bluffs.
    MonarchsBluffs,
    /// The beach south of Windsward.
    Windsward,
}

impl StartBeachChoice {
    /// The one beach of the choice; `None`: a random one.
    pub const fn beach(self) -> Option<StartBeach> {
        match self {
            Self::Random => None,
            Self::MonarchsBluffs => Some(StartBeach::MonarchsBluffs),
            Self::Windsward => Some(StartBeach::Windsward),
        }
    }
}

/// A game mode, or a group of trials, that an operator may close (`closed_queues`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosableMode {
    /// The 3v3 arena (queue).
    Arena,
    /// Outpost Rush (queue).
    OutpostRush,
    /// Capture the flag (queue).
    CaptureTheFlag,
    /// The catacombs (queue).
    Catacombs,
    /// The raids ([`TrialGroup::Raid`], entrance).
    RaidTrials,
    /// The season trials ([`TrialGroup::Season`], entrance).
    SeasonTrials,
    /// The elite trials ([`TrialGroup::Elite`], entrance).
    EliteTrials,
    /// The solo soul trials ([`InstanceKind::SoloTrial`], entrance).
    SoulTrials,
}

impl ClosableMode {
    /// Its bit in [`ClosedQueues`].
    const fn bit(self) -> u8 {
        1 << self as u8
    }

    /// The closable mode of instance kind `kind` of trial group `group`; `None` for an
    /// expedition (it stays open).
    const fn of(kind: InstanceKind, group: Option<TrialGroup>) -> Option<Self> {
        match (kind, group) {
            (InstanceKind::Arena, _) => Some(Self::Arena),
            (InstanceKind::OutpostRush, _) => Some(Self::OutpostRush),
            (InstanceKind::CaptureTheFlag, _) => Some(Self::CaptureTheFlag),
            (InstanceKind::Catacombs, _) => Some(Self::Catacombs),
            (InstanceKind::SoloTrial, _) => Some(Self::SoulTrials),
            (InstanceKind::RaidTrial, Some(TrialGroup::Raid)) => Some(Self::RaidTrials),
            (InstanceKind::RaidTrial, Some(TrialGroup::Season)) => Some(Self::SeasonTrials),
            (InstanceKind::RaidTrial, Some(TrialGroup::Elite)) => Some(Self::EliteTrials),
            (InstanceKind::RaidTrial, None) | (InstanceKind::Expedition, _) => None,
        }
    }
}

/// The set of closed modes ([`SimConfig::closed_queues`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClosedQueues(u8);

impl ClosedQueues {
    /// The set of `modes`.
    pub fn of(modes: &[ClosableMode]) -> Self {
        Self(modes.iter().fold(0, |bits, mode| bits | mode.bit()))
    }

    /// Whether the mode of instance kind `kind` (of trial group `group`, from
    /// [`InstanceCatalog::trial_group`]) is closed.
    pub const fn holds(self, kind: InstanceKind, group: Option<TrialGroup>) -> bool {
        match ClosableMode::of(kind, group) {
            Some(mode) => self.0 & mode.bit() != 0,
            None => false,
        }
    }
}

/// A tool a new character of a test world wears ([`SimConfig::start_tools`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartTool {
    /// The item id (`MasterItemDefinitions` `ItemID`): `LoggingAxeT1`.
    pub item: String,
    /// Its paperdoll tool slot: 33 logging, 34 harvesting, 35 skinning, 36 mining, 37 fishing.
    pub slot: u32,
}

/// The paperdoll tool slots (`CHOPPING_SLOT` 33 to `FISHING_SLOT` 37).
const TOOL_SLOTS: std::ops::RangeInclusive<u32> = 33..=37;

/// The role of a sim (architecture spec section 4.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SimRole {
    /// Cells of the open map, or the tutorial.
    #[default]
    OpenMap,
    /// One expedition, raid or trial at a time, on the level of its game mode (its `level` is
    /// the lower-case map name, `nw_dungeon_windsward_00`).
    Instance,
}

/// The wait for an instance answer when the file names none: above the director's group and
/// opening waits and its start wait for an instance sim it starts (`start_wait_ms`, 60 s).
const DEFAULT_INSTANCE_REQUEST_TIMEOUT_MS: u64 = 65_000;

const fn default_instance_request_timeout_ms() -> u64 {
    DEFAULT_INSTANCE_REQUEST_TIMEOUT_MS
}

/// Initial IGW calibration: harvesting ended at roughly 75% of the visible ring.
/// Leave a small margin below 4/3 until the calibrated duration is tested in the client.
const fn default_logging_mining_duration_percent() -> u32 {
    132
}

/// Whether the mobs walk on the walk map when the file does not say.
const DEFAULT_MOB_WALK_MAP: bool = true;

const fn default_mob_walk_map() -> bool {
    DEFAULT_MOB_WALK_MAP
}

/// The maintenance marks when the file does not say. Our choice (the retail warning is Unknown,
/// [`crate::maintenance`]): half an hour, then closer marks as the close comes near.
pub const DEFAULT_MAINTENANCE_MARKS_S: [u64; 8] = [1800, 900, 600, 300, 120, 60, 30, 10];

fn default_maintenance_marks_s() -> Vec<u64> {
    DEFAULT_MAINTENANCE_MARKS_S.to_vec()
}

impl SimConfig {
    /// How far the own state numbers run ahead of the client's input counter, records: the
    /// file's `own_state_lead`, else retail's 0.
    pub fn own_state_lead_records(&self) -> u16 {
        self.own_state_lead
            .unwrap_or(crate::world::OWN_STATE_LEAD_RETAIL)
    }
}

/// `[admin]` (admin tools spec section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminSection {
    /// Time between two admin snapshots on the bus; 0 is off, and then the sim does no snapshot
    /// work.
    pub snapshot_interval_ms: u64,
    /// Most GM mobs one command (GM tool, script or event) spawns, at least 1. Our own limit, not
    /// a retail one: each GM mob runs its tree on every tick, so a mistyped count must not fill
    /// a cell.
    #[serde(default = "default_max_gm_spawn")]
    pub max_gm_spawn: u32,
}

impl Default for AdminSection {
    fn default() -> Self {
        Self {
            snapshot_interval_ms: 0,
            max_gm_spawn: DEFAULT_MAX_GM_SPAWN,
        }
    }
}

/// [`AdminSection::max_gm_spawn`] of a file that names none: a ring of 50 mobs, 2 m apart
/// (`SPAWN_SPACING_M`), is about 32 m across, one fight's worth.
const DEFAULT_MAX_GM_SPAWN: u32 = 50;

const fn default_max_gm_spawn() -> u32 {
    DEFAULT_MAX_GM_SPAWN
}

/// Shortest snapshot interval that is not off.
pub const MIN_SNAPSHOT_INTERVAL_MS: u64 = 100;

/// A value of the configuration that is not allowed.
#[derive(Debug, thiserror::Error)]
pub enum SimConfigError {
    /// The file cannot be read or has a wrong key or type.
    #[error(transparent)]
    Load(#[from] ConfigError),
    /// A value is not allowed.
    #[error("config value `{key}` is not valid: {reason}")]
    Invalid {
        /// Key path.
        key: &'static str,
        /// Why the value is refused.
        reason: &'static str,
    },
}

/// Reads and checks the configuration.
///
/// # Errors
///
/// Returns [`SimConfigError`] when the file is missing, has a wrong key, or a value is not
/// allowed.
pub fn load_sim_config(path: &Path) -> Result<SimConfig, SimConfigError> {
    let config: SimConfig = load_config(path, SIM_ENV_PREFIX)?;
    config.validate()?;
    Ok(config)
}

impl SimConfig {
    fn validate(&self) -> Result<(), SimConfigError> {
        let invalid = |key, reason| Err(SimConfigError::Invalid { key, reason });
        if !self
            .world_database_password_env
            .starts_with(SECRET_ENV_PREFIX)
        {
            return invalid("world_database_password_env", "must start with NW_SECRET_");
        }
        if !self
            .global_database_password_env
            .starts_with(SECRET_ENV_PREFIX)
        {
            return invalid("global_database_password_env", "must start with NW_SECRET_");
        }
        self.leaderboard_calendar()?;
        if self.level.is_empty() {
            return invalid("level", "must not be empty");
        }
        if !(100..=200).contains(&self.logging_mining_duration_percent) {
            return invalid("logging_mining_duration_percent", "must be between 100 and 200");
        }
        if self.mob_id_block >= crate::mobs::MOB_ID_BLOCKS {
            return invalid("mob_id_block", "must be below 4080");
        }
        // Ghosts go in as many bus messages as they need (`nw_bus::ghost_parts`).
        if self.max_players == 0 {
            return invalid("max_players", "must be above 0");
        }
        if !(self.handoff_margin_m.is_finite() && self.handoff_margin_m >= 0.0) {
            return invalid("handoff_margin_m", "must be a finite number of at least 0");
        }
        let times = [
            self.handoff_timeout_ms,
            self.handoff_retry_ms,
            self.forward_ttl_ms,
            self.ghost_ttl_ms,
        ];
        if times.contains(&0) {
            return invalid("handoff", "times must be above 0");
        }
        if !(1..=MAX_VISIBLE_PLAYERS).contains(&self.max_visible_players) {
            return invalid(
                "max_visible_players",
                "must be at least 1 and at most 500 (the slot and card-refresh budget)",
            );
        }
        if self.admin.max_gm_spawn == 0 {
            return invalid("admin.max_gm_spawn", "must be at least 1");
        }
        let snapshot = self.admin.snapshot_interval_ms;
        if snapshot != 0 && snapshot < MIN_SNAPSHOT_INTERVAL_MS {
            return invalid(
                "admin.snapshot_interval_ms",
                "must be 0 (off) or at least 100",
            );
        }
        if self.ghost_ttl_ms < TICK_MS {
            return invalid("ghost_ttl_ms", "must be at least one tick (34 ms)");
        }
        if self.forward_ttl_ms <= self.handoff_timeout_ms {
            return invalid("forward_ttl_ms", "must be longer than handoff_timeout_ms");
        }
        self.combat.validate(self.interest_radius_m)?;
        self.trading_post.validate()?;
        if !self.mob_ai.is_valid() {
            return Err(SimConfigError::Invalid {
                key: "mob_ai",
                reason: "intervals must be above 0 and the bands must rise",
            });
        }
        if !(self.interest_radius_m.is_finite() && self.interest_radius_m > 0.0) {
            return invalid("interest_radius_m", "must be a finite number above 0");
        }
        let band = [self.ground_tolerance_m, self.max_height_above_ground_m];
        if band
            .iter()
            .any(|value| !(value.is_finite() && *value >= 0.0))
        {
            return invalid("ground", "tolerances must be finite numbers of at least 0");
        }
        if self.save_interval_ms == 0 || self.heartbeat_interval_ms == 0 {
            return invalid("intervals", "must be above 0");
        }
        if self.heartbeat_misses == 0 {
            return invalid("heartbeat_misses", "must be above 0");
        }
        if self.maintenance_marks_s.contains(&0) {
            return invalid(
                "maintenance_marks_s",
                "each mark must be above 0 (0 is the close itself)",
            );
        }
        self.move_limits()
            .map_err(|error| SimConfigError::Invalid {
                key: error.name,
                reason: error.rule,
            })?;
        Ok(())
    }

    /// The leaderboard rotation calendar of `[leaderboards]`: the rotation keys the config
    /// layers give the client, so the sim names the same boards (study note
    /// `docs/re/2026-09-18-leaderboards-and-analytics.md`).
    ///
    /// # Errors
    ///
    /// Returns [`SimConfigError::Invalid`] for a start date the calendar does not have or a
    /// reset hour past the day.
    pub fn leaderboard_calendar(&self) -> Result<RotationCalendar, SimConfigError> {
        self.leaderboards
            .calendar()
            .map_err(|error| SimConfigError::Invalid {
                key: error.key,
                reason: error.reason,
            })
    }

    /// The settings of the world state on a level with the edges `bounds` and its sea at
    /// `ocean_level_m`.
    ///
    /// # Errors
    ///
    /// Returns [`SimConfigError::Invalid`] for a movement limit that is not usable.
    pub fn world_settings(
        &self,
        bounds: CellBounds,
        ocean_level_m: f32,
        instances: &InstanceCatalog,
    ) -> Result<WorldSettings, SimConfigError> {
        let limits = self
            .move_limits()
            .map_err(|error| SimConfigError::Invalid {
                key: error.name,
                reason: error.rule,
            })?;
        Ok(WorldSettings {
            interest_radius_m: self.interest_radius_m,
            max_visible_players: self.max_visible_players,
            max_players: self.max_players,
            limits,
            bounds,
            handoff_margin_m: self.handoff_margin_m,
            handoff_retry_ms: self.handoff_retry_ms,
            ghost_ttl_ms: self.ghost_ttl_ms,
            tick_threads: self.tick_threads(),
            level: self.level_spec(instances)?,
            logging_mining_duration_percent: self.logging_mining_duration_percent,
            ocean_level_m,
            instance_role: self.role == SimRole::Instance,
            world_events: self.role == SimRole::OpenMap
                && self.level == nw_world::dungeon_scripts::OPEN_WORLD_LEVEL,
            instance_request_timeout_ms: self.instance_request_timeout_ms,
            max_gm_spawn: self.admin.max_gm_spawn,
            closed_queues: ClosedQueues::of(&self.closed_queues),
            start_beach: self.start_beach.beach(),
            world_id: self.world_id,
            own_state_lead: self.own_state_lead_records(),
        })
    }

    /// The start tools, each in a tool slot.
    ///
    /// # Errors
    ///
    /// Returns [`SimConfigError::Invalid`] for a tool in a slot that is no tool slot.
    pub fn start_tools(&self) -> Result<Vec<StartTool>, SimConfigError> {
        match self
            .start_tools
            .iter()
            .find(|tool| !TOOL_SLOTS.contains(&tool.slot))
        {
            Some(_) => Err(SimConfigError::Invalid {
                key: "start_tools",
                reason: "every slot must be a tool slot, 33 to 37",
            }),
            None => Ok(self.start_tools.clone()),
        }
    }

    /// The level this sim names to the client: the open map or the tutorial, or for an instance
    /// sim the level of a game mode of `instances` (each instance names its own frame).
    ///
    /// # Errors
    ///
    /// Returns [`SimConfigError::Invalid`] for a level this server cannot name.
    pub fn level_spec(&self, instances: &InstanceCatalog) -> Result<LevelSpec, SimConfigError> {
        match self.role {
            SimRole::OpenMap => LevelSpec::of_folder(&self.level).ok_or(SimConfigError::Invalid {
                key: "level",
                reason: "not a level this server can name to the client",
            }),
            SimRole::Instance => instances
                .of_level(&self.level)
                .find_map(|mode| mode.map_of(&self.level))
                .map(|map| {
                    LevelSpec::instance(&map.folder, &map.map_name, &map.coatlicue_path, map.frame)
                })
                .ok_or(SimConfigError::Invalid {
                    key: "level",
                    reason: "no expedition, raid or trial has this level",
                }),
        }
    }

    /// Whether the dead world mobs of this sim come back after their respawn time: not on the
    /// instance sim of an expedition. Observed (46 retail expedition ledgers, `respawngaps`): no
    /// mob came back at its place on a timer of its own; every comeback was a boss's summon, a
    /// wave of the run's script, one group of 14 that came back at one moment (`EXP-The-Depths`
    /// 646.4 s, deaths 345.7 to 364.4 s), or a mob that came into view again.
    pub fn world_mobs_respawn(&self, instances: &InstanceCatalog) -> bool {
        self.role != SimRole::Instance
            || !instances
                .of_level(&self.level)
                .any(|mode| mode.kind == InstanceKind::Expedition)
    }

    /// The combat settings on the rows of `data` with the vitals `spawns` of the level and the
    /// mob AI `ai`.
    pub fn combat_settings(
        &self,
        data: Arc<CombatData>,
        spawns: Arc<[VitalsSpawn]>,
        ai: Arc<MobAi>,
    ) -> CombatSettings {
        let combat = &self.combat;
        CombatSettings {
            data,
            spawns,
            ai,
            wake_radius_m: combat.wake_radius_m.unwrap_or(self.interest_radius_m),
            sleep_after_ms: combat.sleep_after_ms,
            attack_reach_m: combat.attack_reach_m,
            mob_respawn_ms: combat.mob_respawn_ms,
            world_mobs_respawn: true,
            armor_share: combat.armor_share,
            reach_margin_m: combat.reach_margin_m,
            min_attack_interval_ms: combat.min_attack_interval_ms,
            min_respawn_ms: combat.min_respawn_ms,
            seed: combat.seed.unwrap_or_else(random_seed),
            asset_sub_id: combat.asset_sub_id,
            loot_drop_multiplier: combat.loot_drop_multiplier,
            loot_rarity_scales: combat.rarity_scales(),
            mob_id_block: self.mob_id_block,
        }
    }

    /// Threads of the kept tick pool (mob trees and bundles): `tick_threads`, or every core when it
    /// is 0.
    pub fn tick_threads(&self) -> usize {
        if self.tick_threads == ALL_CORES {
            std::thread::available_parallelism().map_or(1, NonZeroUsize::get)
        } else {
            self.tick_threads
        }
    }

    /// The movement limits (M4 spec section 7.2 with sections 15 and 16).
    ///
    /// # Errors
    ///
    /// Returns [`MoveLimitsError`] for a value that is not usable.
    pub fn move_limits(&self) -> Result<MoveLimits, MoveLimitsError> {
        MoveLimits::new(
            self.run_speed_mps,
            self.speed_margin,
            self.burst_seconds,
            self.ground_tolerance_m,
            self.max_height_above_ground_m,
        )
    }
}

/// A new dice seed from the system's random bytes; the time of day when it has none.
fn random_seed() -> u64 {
    getrandom::u64().unwrap_or_else(|error| {
        tracing::warn!(%error, "no random bytes: the dice seed is the time");
        nw_common::time::unix_ms()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use nw_common::time::CivilDate;

    use super::*;

    const COMMITTED_CONFIG: &str = "../../config/sim.toml";
    /// Sprint (5.5 m/s) with the 15 % road boost (movement numbers note, Check section).
    const BOOSTED_SPRINT_MPS: f32 = 6.325;
    /// The longest gap between two captured movement messages (movement numbers note, section 3).
    const LONGEST_HONEST_GAP_S: f32 = 2.5;
    /// The largest captured fall (movement numbers note, Check section).
    const LARGEST_CAPTURED_FALL_M: f32 = 128.6;
    /// The committed view: more players than retail's 45-vs-45 war showed one client (180).
    const COMMITTED_VISIBLE_PLAYERS: usize = 200;

    /// The committed example configuration.
    /// The committed config, with the tests' fixed dice seed: the same rolls on every run.
    pub(crate) fn committed() -> SimConfig {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let mut config = load_sim_config(&path).expect("committed config");
        config.combat.seed = Some(TEST_SEED);
        config
    }

    /// The fixed dice seed of the tests.
    const TEST_SEED: u64 = 1;

    /// The play log is on in the committed config, in the stack's log folder.
    #[test]
    fn the_committed_config_writes_the_play_log() {
        const PLAY_LOG_DIR: &str = "local-data/logs/play";
        assert_eq!(
            committed().play_log_dir.as_deref(),
            Some(Path::new(PLAY_LOG_DIR))
        );
    }

    /// Asserts that the committed config with the old key line `old_line` before it does not
    /// load, and that the committed config alone does.
    fn assert_old_key_refused(old_line: &str) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let committed = std::fs::read_to_string(path).expect("committed config");
        let dir = std::env::temp_dir().join(format!("sim-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let old = dir.join("sim.toml");
        std::fs::write(&old, format!("{old_line}\n{committed}")).expect("write");
        let loaded = load_sim_config(&old);
        let same = dir.join("same.toml");
        std::fs::write(&same, &committed).expect("write");
        let same_loaded = load_sim_config(&same);
        std::fs::remove_dir_all(&dir).expect("clean");
        assert!(loaded.is_err(), "{old_line}");
        assert!(same_loaded.is_ok(), "the copy without the key loads");
    }

    /// The content folder comes from `NW_CONTENT_DIR` now; the old key is refused.
    #[test]
    fn the_tail_trace_key_is_off_by_default_and_loads_a_file() {
        assert_eq!(committed().tail_trace, None);
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let committed_text = std::fs::read_to_string(path).expect("committed config");
        let dir = std::env::temp_dir().join(format!("sim-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let traced = dir.join("sim.toml");
        let trace_file = "load test/sim-1.trace";
        std::fs::write(
            &traced,
            format!("tail_trace = \"{trace_file}\"\n{committed_text}"),
        )
        .expect("write");
        let loaded = load_sim_config(&traced);
        std::fs::remove_dir_all(&dir).expect("clean");
        assert_eq!(
            loaded.expect("loads").tail_trace,
            Some(PathBuf::from(trace_file))
        );
    }

    #[test]
    fn an_old_content_dir_key_is_refused() {
        assert_old_key_refused("content_dir = \"local-data/content\"");
    }

    /// The camera never places a player's body (the project owner's order of 2026-12-09): the
    /// old key of the camera body is refused, so a sim with an old config does not start.
    #[test]
    fn an_old_camera_body_key_is_refused() {
        assert_old_key_refused("player_body_from_camera = false");
    }

    /// The committed config names no start beach (a random one), and an operator can name one.
    #[test]
    fn the_start_beach_is_random_unless_the_config_names_one() {
        assert_eq!(committed().start_beach.beach(), None);
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let text = std::fs::read_to_string(path).expect("committed config");
        let dir = std::env::temp_dir().join(format!("sim-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let named = dir.join("sim.toml");
        std::fs::write(&named, format!("start_beach = \"windsward\"\n{text}")).expect("write");
        let loaded = load_sim_config(&named);
        std::fs::remove_dir_all(&dir).expect("clean");
        assert_eq!(
            loaded
                .expect("config with a start beach")
                .start_beach
                .beach(),
            Some(StartBeach::Windsward)
        );
    }

    /// The committed config leaves the walk map on, and an operator can turn it off.
    #[test]
    fn the_committed_config_has_the_mob_walk_map_on() {
        assert!(committed().mob_walk_map);
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let text = std::fs::read_to_string(&path).expect("committed config");
        let off_path =
            std::env::temp_dir().join(format!("sim-walk-map-off-{}.toml", std::process::id()));
        std::fs::write(&off_path, format!("mob_walk_map = false\n{text}"))
            .expect("write the config with the map off");
        let loaded = load_sim_config(&off_path);
        std::fs::remove_file(&off_path).expect("remove the config with the map off");
        assert!(!loaded.expect("config with the map off").mob_walk_map);
    }

    #[test]
    fn the_own_states_take_retail_s_numbers_while_the_server_places_the_body() {
        let mut config = committed();
        // The committed file names retail's lead: the server alone places the body (the
        // project owner's order of 2026-12-01).
        assert_eq!(
            config.own_state_lead_records(),
            crate::world::OWN_STATE_LEAD_RETAIL
        );
        config.own_state_lead = None;
        assert_eq!(
            config.own_state_lead_records(),
            crate::world::OWN_STATE_LEAD_RETAIL
        );
        config.own_state_lead = Some(7);
        assert_eq!(config.own_state_lead_records(), 7);
    }

    /// The lead goes into the settings of the one world the config builds, not into the
    /// process: a test that built a world from the config on 2026-12-14 renumbered the players
    /// of the other tests' worlds in the middle of their runs (a mount handoff test got state
    /// 253 after 380, the old lead of 128 apart).
    #[test]
    fn the_own_state_lead_goes_into_the_world_settings_of_the_config() {
        const LEAD: u16 = 7;
        const LEVEL_EDGE_M: f32 = 1.0;
        const SEA_M: f32 = 0.0;
        let mut config = committed();
        config.own_state_lead = Some(LEAD);
        let bounds = CellBounds {
            min_x: 0.0,
            min_y: 0.0,
            max_x: LEVEL_EDGE_M,
            max_y: LEVEL_EDGE_M,
        };
        let settings = config
            .world_settings(bounds, SEA_M, &InstanceCatalog::default())
            .expect("world settings");
        assert_eq!(settings.own_state_lead, LEAD);
    }

    /// The committed config keeps every mode open (the catacombs run is complete from its queue
    /// to its end and rewards).
    #[test]
    fn the_committed_config_keeps_every_queue_open() {
        let closed = ClosedQueues::of(&committed().closed_queues);
        for open in [
            InstanceKind::Catacombs,
            InstanceKind::Arena,
            InstanceKind::OutpostRush,
            InstanceKind::CaptureTheFlag,
            InstanceKind::Expedition,
            InstanceKind::SoloTrial,
        ] {
            assert!(!closed.holds(open, None), "{open:?}");
        }
        for group in [TrialGroup::Raid, TrialGroup::Season, TrialGroup::Elite] {
            assert!(
                !closed.holds(InstanceKind::RaidTrial, Some(group)),
                "{group:?}"
            );
        }
        // An operator can still close a queue: the committed config with the catacombs closed.
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let text = std::fs::read_to_string(&path).expect("committed config");
        let closed_path =
            std::env::temp_dir().join(format!("sim-closed-queues-{}.toml", std::process::id()));
        std::fs::write(
            &closed_path,
            format!("closed_queues = [\"catacombs\"]\n{text}"),
        )
        .expect("write the closed config");
        let loaded = load_sim_config(&closed_path);
        std::fs::remove_file(&closed_path).expect("remove the closed config");
        let closed = ClosedQueues::of(&loaded.expect("closed config").closed_queues);
        assert!(closed.holds(InstanceKind::Catacombs, None));
        assert!(!closed.holds(InstanceKind::Arena, None));
    }

    /// Each trial group closes alone; an expedition never closes.
    #[test]
    fn a_closed_trial_group_closes_only_its_own_trials() {
        let closed = ClosedQueues::of(&[ClosableMode::SeasonTrials, ClosableMode::SoulTrials]);
        assert!(closed.holds(InstanceKind::RaidTrial, Some(TrialGroup::Season)));
        assert!(!closed.holds(InstanceKind::RaidTrial, Some(TrialGroup::Raid)));
        assert!(!closed.holds(InstanceKind::RaidTrial, Some(TrialGroup::Elite)));
        assert!(closed.holds(InstanceKind::SoloTrial, None));
        assert!(!closed.holds(InstanceKind::Expedition, None));
        let every = ClosedQueues::of(&[
            ClosableMode::Arena,
            ClosableMode::OutpostRush,
            ClosableMode::CaptureTheFlag,
            ClosableMode::Catacombs,
            ClosableMode::RaidTrials,
            ClosableMode::SeasonTrials,
            ClosableMode::EliteTrials,
            ClosableMode::SoulTrials,
        ]);
        assert!(!every.holds(InstanceKind::Expedition, None));
        assert!(
            !every.holds(InstanceKind::RaidTrial, None),
            "a trial with no group row"
        );
    }

    #[test]
    fn start_tools_are_off_and_only_go_in_tool_slots() {
        let mut config = committed();
        assert!(
            config.start_tools().expect("tools").is_empty(),
            "no tools in a players' world"
        );
        config.start_tools = vec![StartTool {
            item: "LoggingAxeT1".to_owned(),
            slot: 33,
        }];
        assert_eq!(config.start_tools().expect("tools").len(), 1);
        config.start_tools[0].slot = 24;
        assert!(
            config.start_tools().is_err(),
            "a main-hand slot is no tool slot"
        );
    }

    #[test]
    fn the_committed_config_is_valid() {
        let config = committed();
        assert_eq!(config.level, "newworld_vitaeeterna");
        assert_eq!(config.max_visible_players, COMMITTED_VISIBLE_PLAYERS);
        assert!(config.max_height_above_ground_m > LARGEST_CAPTURED_FALL_M);
    }

    #[test]
    fn the_committed_resets_are_the_us_east_servers() {
        use nw_content::resets::ServerRegion;

        assert_eq!(
            committed().resets,
            ResetClock {
                region: ServerRegion::UsEast,
            },
            "the region of the committed edge world (`us-east`)"
        );
    }

    #[test]
    fn the_committed_sim_runs_the_open_map_and_waits_for_instance_answers() {
        let config = committed();
        assert_eq!(config.role, SimRole::OpenMap);
        assert!(config.instance_request_timeout_ms > 0);
        let level = config
            .level_spec(&InstanceCatalog::default())
            .expect("open map");
        assert!(!level.private);
        let instance = SimConfig {
            role: SimRole::Instance,
            level: "nw_dungeon_windsward_00".to_owned(),
            ..config
        };
        assert!(
            instance.level_spec(&InstanceCatalog::default()).is_err(),
            "an instance level needs its game mode"
        );
    }

    #[test]
    fn logging_mining_calibration_defaults_and_bounds() {
        let mut config = committed();
        assert_eq!(config.logging_mining_duration_percent, 132);
        config.logging_mining_duration_percent = 100;
        assert!(config.validate().is_ok());
        config.logging_mining_duration_percent = 201;
        assert!(config.validate().is_err());
    }

    #[test]
    fn the_committed_config_has_no_snapshot() {
        assert_eq!(committed().admin.snapshot_interval_ms, 0);
    }

    #[test]
    fn a_gm_spawn_limit_of_0_is_refused() {
        let mut config = committed();
        assert_eq!(config.admin.max_gm_spawn, DEFAULT_MAX_GM_SPAWN);
        config.admin.max_gm_spawn = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn a_snapshot_interval_below_100_ms_is_refused() {
        for (interval, ok) in [(0, true), (1, false), (99, false), (100, true)] {
            let mut config = committed();
            config.admin.snapshot_interval_ms = interval;
            assert_eq!(config.validate().is_ok(), ok, "{interval} ms");
        }
    }

    #[test]
    fn a_mob_id_block_past_the_last_is_refused() {
        let last = crate::mobs::MOB_ID_BLOCKS - 1;
        for (block, ok) in [
            (0, true),
            (last, true),
            (last + 1, false),
            (u16::MAX, false),
        ] {
            let mut config = committed();
            config.mob_id_block = block;
            assert_eq!(config.validate().is_ok(), ok, "block {block}");
        }
    }

    #[test]
    fn bad_values_are_refused() {
        let mut config = committed();
        config.world_database_password_env = "WORLD_PASSWORD".to_owned();
        assert!(config.validate().is_err());
        let mut config = committed();
        config.interest_radius_m = f32::NAN;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.heartbeat_misses = 0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.speed_margin = -1.0;
        assert!(matches!(
            config.validate(),
            Err(SimConfigError::Invalid {
                key: "speed_margin",
                ..
            })
        ));
        let mut config = committed();
        config.max_players = 0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.max_players = u32::MAX;
        assert!(config.validate().is_ok(), "ghosts of any count go in parts");
        let mut config = committed();
        config.handoff_margin_m = -1.0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.handoff_timeout_ms = 0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.max_visible_players = MAX_VISIBLE_PLAYERS + 1;
        assert!(config.validate().is_err(), "past the slot budget");
        let mut config = committed();
        config.max_visible_players = 0;
        assert!(config.validate().is_err(), "a player sees someone");
        let mut config = committed();
        config.ghost_ttl_ms = 1;
        assert!(config.validate().is_err(), "ghosts live at least one tick");
        let mut config = committed();
        config.forward_ttl_ms = config.handoff_timeout_ms;
        assert!(config.validate().is_err(), "forwards outlive a handoff");
        let mut config = committed();
        config.global_database_password_env = "GLOBAL_PASSWORD".to_owned();
        assert!(config.validate().is_err());
        let mut config = committed();
        config.leaderboards.rotation_start_date = "2023-02-30".to_owned();
        assert!(config.validate().is_err(), "no such day");
        let mut config = committed();
        config.leaderboards.weekly_reset_hour = 24;
        assert!(config.validate().is_err(), "past the day");
        let mut config = committed();
        config.maintenance_marks_s = vec![60, 0];
        assert!(matches!(
            config.validate(),
            Err(SimConfigError::Invalid {
                key: "maintenance_marks_s",
                ..
            })
        ));
        let mut config = committed();
        config.maintenance_marks_s.clear();
        assert!(
            config.validate().is_ok(),
            "no mark: only the line at the start"
        );
    }

    /// The committed file names the default marks; a file without the key gets them too.
    #[test]
    fn the_maintenance_marks_are_the_default_ones() {
        assert_eq!(
            committed().maintenance_marks_s,
            DEFAULT_MAINTENANCE_MARKS_S.to_vec()
        );
        assert_eq!(
            default_maintenance_marks_s(),
            DEFAULT_MAINTENANCE_MARKS_S.to_vec()
        );
    }

    #[test]
    fn the_committed_rotations_are_the_retail_keys() {
        assert_eq!(
            committed().leaderboard_calendar().ok(),
            Some(RotationCalendar {
                start: CivilDate {
                    year: 2023,
                    month: 2,
                    day: 7
                },
                reset_hour: 2,
                season: 11
            })
        );
    }

    #[test]
    fn the_combat_section_has_its_defaults() {
        let config = committed();
        assert_eq!(
            config.combat,
            CombatConfig {
                seed: Some(TEST_SEED),
                ..CombatConfig::default()
            },
            "the committed file sets no seed: each start rolls one"
        );
        assert_eq!(
            config.combat.rows(),
            nw_content::combat::CombatRows::default()
        );
        let ai = || Arc::new(MobAi::empty());
        let data = || Arc::new(crate::combat::test_support::test_data());
        let combat = config.combat_settings(data(), Arc::from([]), ai());
        assert_eq!(
            combat.wake_radius_m, config.interest_radius_m,
            "wake defaults to interest"
        );
        let mut set = committed();
        set.combat.wake_radius_m = Some(config.interest_radius_m * 2.0);
        assert_eq!(
            set.combat_settings(data(), Arc::from([]), ai())
                .wake_radius_m,
            config.interest_radius_m * 2.0
        );
        assert_eq!(
            config.mob_ai,
            crate::mob_ai::RETAIL_AI_RATES,
            "the retail rates"
        );
    }

    /// A config key and the fault that must make the check refuse it.
    type CombatFault = (&'static str, fn(&mut CombatConfig));

    #[test]
    fn bad_combat_values_are_refused() {
        let cases: [CombatFault; 6] = [
            ("combat.attack_reach_m", |c| c.attack_reach_m = 0.0),
            ("combat.times", |c| c.mob_respawn_ms = 0),
            ("combat.armor_share", |c| c.armor_share = 1.5),
            ("combat.wake_radius_m", |c| c.wake_radius_m = Some(f32::NAN)),
            ("combat.loot_rare_scale", |c| c.loot_rare_scale = 1.5),
            ("combat.loot_legendary_scale", |c| {
                c.loot_legendary_scale = -0.1;
            }),
        ];
        for (key, fault) in cases {
            let mut config = committed();
            fault(&mut config.combat);
            assert!(
                matches!(config.validate(), Err(SimConfigError::Invalid { key: found, .. }) if found == key),
                "{key}: {:?}",
                config.validate()
            );
        }
    }

    /// The committed config keeps every rarity of the game data; a changed key changes only
    /// its rarity's share.
    #[test]
    fn the_committed_loot_rarities_are_the_game_data_and_each_key_sets_one() {
        const HALF: f64 = 0.5;
        let config = committed();
        assert_eq!(config.combat.rarity_scales(), RarityScales::GAME_DATA);
        let mut changed = config.combat;
        changed.loot_legendary_scale = HALF;
        assert_eq!(
            changed.rarity_scales(),
            RarityScales {
                legendary: HALF,
                ..RarityScales::GAME_DATA
            }
        );
    }

    #[test]
    fn zero_tick_threads_means_every_core() {
        let mut config = committed();
        config.tick_threads = ALL_CORES;
        assert!(config.tick_threads() >= 1);
        config.tick_threads = 3;
        assert_eq!(config.tick_threads(), 3);
    }

    #[test]
    fn the_speed_limit_is_above_boosted_sprint() {
        let limits = committed().move_limits().expect("limits");
        assert!(limits.max_speed_mps > BOOSTED_SPRINT_MPS);
        assert!(committed().burst_seconds > LONGEST_HONEST_GAP_S);
    }
}

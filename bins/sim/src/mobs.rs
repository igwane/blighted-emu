// SPDX-License-Identifier: AGPL-3.0-or-later
//! The mobs of one sim (M6-A spec section 6). A sim spawns the vitals spawns of the world file
//! that lie in its cells; a mob belongs to the sim of its spawn and never hands off, because its
//! leash keeps it near the spawn.
//!
//! Each mob's mind is the game's own (behavior-tree study 2026-09-18):
//! - a mob whose creature slice names a tree Server.pak has runs that tree
//!   ([`crate::mob_ai::TreeMind`]); so does the beach first mate, whose missing tree the AI data
//!   builds from held trees (`content_tool::stand_in_trees`);
//! - the three tutorial mobs whose trees Server.pak lacks (FTUE club sailor, FTUE legionnaire,
//!   tutorial Thorpe; study section 4.1) fight with the paces measured from the retail tutorial
//!   (`nw_sim_core::ChaseBrain`, set by the tutorial's encounter script);
//! - any other mob has no tree and no measured script: it stands at its spawn.
//!
//! Only awake mobs think. Each tick, the mobs within the wake radius of a player wake; an awake
//! mob without a target and with no player within the wake radius for the sleep time falls
//! asleep. A grid of the spawn points, in buckets of the wake radius plus the largest leash,
//! finds the mobs near a player. A player scans again only after it moved [`WAKE_RESCAN_M`] since
//! its last scan, or when the cells change. Awake tree mobs think on the sim's tick threads.
//!
//! A personal mob (a tutorial encounter's) belongs to one player: only that player sees it and is
//! its target, it may be held idle until its fight starts, it stays awake, and it does not
//! respawn: its encounter removes it.
//!
//! A GM mob (admin studio spec section 8.2) is spawned by a game master at any point: every player
//! sees and fights it, and it respawns at its spawn until the GM removes it. It sleeps and wakes
//! as a world mob does; one with design overrides of its own (a script mob with waypoints) stays
//! awake.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use nw_ai::data::SliceTriggerRef;
use nw_ai::value::NameId;
use nw_bus::{MOB_ENTITY_BASE, MOB_STATES, MobGhost, SnapMob};
use nw_content::combat::{CombatData, MobGuard, PLAIN_SCALE};
use nw_content::creature_animations::HitVolume;
use nw_content::mob_prefabs::ASSET_ID_LEN;
use nw_sim_core::{
    BrainAction, CharacterBody, ChaseBrain, ChaseSettings, Dice, Gait, Ground, Health, MobAttack,
    MobState, Position, Seen, SpatialGrid, TUTORIAL_FOLDER, mob_base_hit, mob_max_health,
    walk_within, weighted,
};
use nw_world::alias_spawners::SpawnLooks;
pub use nw_world::records::VitalsSpawn;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::combat::CombatSettings;
use crate::mob_ai::{
    COMBAT_LEASH_KEY, GritHit, GuardHit, HeldEffects, MobAi, PATH_ASK_LIFE, RemoteFact, Shown,
    SpawnAi, SpellCast, Strike, Summon, Surroundings, TaggedMob, TreeMind,
};
use crate::objectives::KillTypes;
use crate::tail_trace::{JoinSite, MobPart, PartClock};
use live::LiveMobs;
pub use live::NEAR_REACH_M;

mod live;
use nw_sim_core::way_search::{PathPool, floor_line, height_after_move, stand_after_move};

/// How far apart the points a knockback checks on its way are (our choice: a lunge's floor step).
const KNOCKBACK_STEP_M: f32 = 0.5;
/// A mob farther than this from its spawn does not fall asleep: its tree walks it home first
/// (Observed: a retail beach corrupted sailor 29 m from where it started walked home with
/// `Reset_Move` while the player was 75 m away; live 2026-10-29: Janszoon fell asleep 51 m
/// from his spawn when the player left and stood there). Our engineering limit: past the beach
/// mobs' 6 m `WanderDistanceMax`.
const AWAY_FROM_HOME_M: f32 = 10.0;
/// A living mob that is still away from its spawn this long after a player was last near it is
/// made anew at its spawn, ms (our engineering limit: a walk home from the farthest leash, 100 m
/// at the slowest walk of 1 m/s, takes less). Such a mob found no way home: it stayed awake and
/// searched for a way for hours with no player near (game VM 2026-11-28: 287 awake mobs with no
/// player online; live 2026-11-27: a mob in `ResetToHome` for 5 hours). What retail does with a
/// mob that cannot walk home is Unknown; no player is near to see it.
const STRANDED_MS: u64 = 120_000;
/// A player scans for mobs to wake again after moving this far (about 2 s of running); far less
/// than the wake radius, so a mob wakes before the player can reach it.
pub const WAKE_RESCAN_M: f32 = 10.0;
/// The starts of the vitals categories of the encounter spawns that do not stand as spawns
/// ([`is_unrun`]): the invasion's mobs (`VitalsCategoryData` `Invasion_Bomber`,
/// `Invasion_Grunt`, `Invasion_Sniper`, ...), which the open map does not run, and the corrupted
/// breaches' (`Darkness`, `DarknessAI`), which the encounter runner spawns.
const UNRUN_ENCOUNTER_CATEGORIES: [&str; 2] = ["Invasion_", "Darkness"];

/// The first mob's number after [`MOB_ENTITY_BASE`]. A number whose low 32 bits are all zero
/// gives a `GdeRef` that the client takes but never shows: in every live run the first spawned
/// mob (`MOB_ENTITY_BASE` itself, the tutorial's sailor 1) stayed invisible while it fought,
/// and the mobs after it, with the same card bytes, showed (2026-09-14).
const FIRST_MOB_OFFSET: u64 = 1;
/// The category CRC of a spawn whose spawner names none (the CRC-32 of the empty id).
const NO_SPAWN_CATEGORY: u32 = 0;

/// Mobs per thread below which the minds run on fewer threads (our engineering limit: a thread
/// costs about as much to start as a few hundred mind steps on flat ground, but on the level's
/// floors a step that checks its walk lines costs far more; live hunt 2026-10-31: about 1,000
/// awake mobs ran on one thread at 512, with a mob tick of 33 to 100 ms).
pub const MIN_MOBS_PER_THREAD: usize = 128;

/// How long the grid of the awake mobs for the group aggro serves before it is made again (our
/// engineering limit), and how far a mob may have moved since (a run of 7 m/s for a second,
/// with room).
const AGGRO_GRID_MS: u64 = 1_000;
const AGGRO_GRID_DRIFT_M: f32 = 10.0;

/// The attack factor of a mob that hits with its damage windows: the window's damage table row
/// carries the attack (Observed: the measured tutorial paces fit `DmgCoef` of their rows within
/// 1 %: sailor 0.2968 against `Damned_1H_Club_Light` 0.3; with the island's armor share 0.5612
/// against the config's 0.6006, legionnaire 0.3057 against `Legionnaire_LightStab` 0.33, risen
/// 0.2319 against `Attack` 0.25, swarmer 0.3236 against `Attack_Crawler_Swipe` 0.35, Thorpe
/// 0.2604 against `Attack_Stab_02_P1` 0.28).
pub const ROW_CARRIES_ATTACK: f64 = 1.0;
/// The multiple of a mob's base hit before any mutation changes it.
const PLAIN_DAMAGE_MOD: f64 = 1.0;

/// The first index of the mobs a sim makes beside its level spawns (summons, personal, event and
/// GM mobs): above the spawns of every level (our engineering limit; the open world has about
/// 100,000), so that the level spawns keep the same index on every sim.
pub const EXTRA_FIRST_INDEX: u32 = 1 << 24;
/// The indexes of one `mob_id_block` (our engineering limit: a million mobs made before the
/// first index of the block comes back).
const EXTRA_BLOCK_LEN: u32 = 1 << 20;
/// The blocks above [`EXTRA_FIRST_INDEX`] that fit an index: `mob_id_block` is below this.
#[allow(clippy::cast_possible_truncation, reason = "4,080 blocks")]
pub const MOB_ID_BLOCKS: u16 = ((u32::MAX - EXTRA_FIRST_INDEX) / EXTRA_BLOCK_LEN + 1) as u16;

/// The indexes of the mobs a sim makes beside its level spawns: the block of its own
/// `mob_id_block`, so that two sims never give one entity number to two mobs (a sim keeps the
/// card id of each number, its own mobs' and the border ghosts' of the other sims, in one
/// table). Before, every sim of a level started at the end of the same spawn list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExtraIndexes {
    first: u32,
    last: u32,
    /// The index the next mob takes when it is free.
    next: u32,
}

impl ExtraIndexes {
    /// The indexes of block `block` (below [`MOB_ID_BLOCKS`]).
    const fn of_block(block: u16) -> Self {
        let first = EXTRA_FIRST_INDEX + block as u32 * EXTRA_BLOCK_LEN;
        Self {
            first,
            last: first + (EXTRA_BLOCK_LEN - 1),
            next: first,
        }
    }

    /// The index after `index` in the block; the first one after the last.
    const fn after(&self, index: u32) -> u32 {
        if index >= self.last {
            self.first
        } else {
            index + 1
        }
    }
}

/// The entity number of the mob of spawn `index`.
pub const fn mob_entity(index: u32) -> u64 {
    MOB_ENTITY_BASE + FIRST_MOB_OFFSET + index as u64
}

/// The spawn index of a mob's entity number; `None` for a player's number.
pub fn spawn_index(entity: u64) -> Option<u32> {
    entity
        .checked_sub(MOB_ENTITY_BASE + FIRST_MOB_OFFSET)
        .and_then(|index| u32::try_from(index).ok())
}

/// What a mob thinks with.
#[derive(Debug, Clone)]
enum Mind {
    /// Its slice's behavior tree.
    Tree(Box<TreeMind>),
    /// The measured pace of a tutorial mob without a tree.
    Chase(Box<ChaseBrain>),
    /// No tree and no measured script: it stands.
    Still,
}

/// The grid actions of the Patrol sub-tree's waypoint tasks (`POI_Waypoint_Loop_CAGE_Task`,
/// `POI_Waypoint_CAGE_Task`): they play the waypoint's task as their fragment (Observed: retail
/// boars sent fragment `POI_Graze_LOOP` with action `POI_Waypoint_Loop`, newchar 2026-09-18).
const WAYPOINT_TASK_ACTIONS: [&str; 2] = ["POI_Waypoint_Loop", "POI_Waypoint"];

/// One mob.
#[derive(Debug, Clone)]
pub struct Mob {
    /// Where it is.
    pub position: Position,
    /// Its health.
    pub health: Health,
    /// Its attack.
    pub attack: MobAttack,
    mind: Mind,
    /// When it died, while it waits for its respawn.
    dead_since_ms: Option<u64>,
    /// It thinks: it is in the awake set (a flag beside the ordered set, so that the tick finds
    /// the awake mobs in one walk over the live ones).
    awake: bool,
    /// When a player was last near it.
    near_ms: u64,
    /// It stands on the floor under its spawn: the world file's spawn heights are not on it
    /// (live login-world-entry-01: a boar spawned 1.42 m under the terrain stayed in it until
    /// it moved). The spawn lands on the floor at any height under it, not only within
    /// [`nw_sim_core::way_search::MAX_STEP_DOWN_M`]: 5,088 of the 115,965 open world spawns are
    /// more than 3 m over the floor, and retail mobs stand on it (2026-11-07, the timber wolves of spawn
    /// 26015 near Prydwen, 3.32 m over the floor: retail cards of the same vitals there were
    /// 0.10 m over it, monarchs ledger at 4397039 ms; live, the wolves walked in the air). All 10
    /// retail tutorial mob cards of the newchar capture are within 1 m of the floor, the ship's
    /// deck included; 8 of 6,377 retail open world cards of 9 ledgers stood more than 3 m over
    /// it (a structure our floor lacks), and such a mob now stands under it.
    grounded: bool,
    /// Its corpse went (`SimWorld::bury_corpses`): it is not shown until its respawn.
    buried: bool,
}

impl Mob {
    /// Puts it where it may stand on the floor of `ground` at its spawn place once
    /// ([`Mob::grounded`], [`crate::mob_ai::placed`]).
    fn land(&mut self, ground: &dyn Ground) {
        if !self.grounded {
            self.position = crate::mob_ai::placed(ground, self.position);
            self.grounded = true;
        }
    }

    /// Its state for the snapshot.
    pub fn state(&self, ai: &MobAi) -> MobState {
        if self.dead_since_ms.is_some() || self.health.is_dead() {
            return MobState::Dead;
        }
        match &self.mind {
            Mind::Tree(mind) if mind.returning(ai) => MobState::Return,
            Mind::Tree(mind) if mind.attacking() => MobState::Attack,
            Mind::Tree(mind) if mind.target().is_some() => MobState::Chase,
            Mind::Tree(_) | Mind::Still => MobState::Idle,
            Mind::Chase(brain) => brain.state(),
        }
    }

    /// The entity it fights.
    pub fn target(&self) -> Option<u64> {
        match &self.mind {
            Mind::Tree(mind) => mind.target(),
            Mind::Chase(brain) => brain.target(),
            Mind::Still => None,
        }
    }

    /// Whether it walks back to its spawn and takes no damage.
    pub fn returning(&self, ai: &MobAi) -> bool {
        match &self.mind {
            Mind::Tree(mind) => mind.returning(ai),
            Mind::Chase(brain) => brain.returning(),
            Mind::Still => false,
        }
    }

    /// Whether it fights: it has a target.
    pub fn fighting(&self) -> bool {
        match &self.mind {
            Mind::Tree(mind) => mind.target().is_some(),
            Mind::Chase(brain) => brain.fighting(),
            Mind::Still => false,
        }
    }

    /// The tree mind, for a mob that runs a tree.
    pub fn tree(&self) -> Option<&TreeMind> {
        match &self.mind {
            Mind::Tree(mind) => Some(mind),
            Mind::Chase(_) | Mind::Still => None,
        }
    }
}

/// A mob that hits a target this tick.
#[derive(Debug, Clone, PartialEq)]
pub struct MobAttackIntent {
    /// The mob's entity number.
    pub mob: u64,
    /// The target's entity number.
    pub target: u64,
    /// Where the target was when the swing started: the mob aims there.
    pub target_at: Position,
    /// The move it swings, when its pace has moves.
    pub mob_move: Option<MobMove>,
    /// The damage window it hits with, for a mob that runs a tree.
    pub strike: Option<Strike>,
}

/// One of `moves` at random; `None` when there are none.
fn pick(moves: &[MobMove], dice: &mut Dice) -> Option<MobMove> {
    let count = u32::try_from(moves.len()).ok().filter(|count| *count > 0)?;
    moves.get(usize::try_from(dice.below(count)).ok()?).copied()
}

/// What changes of cells did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MobChanges {
    /// Mobs that spawned.
    pub spawned: usize,
    /// Mobs that left with their cell.
    pub removed: usize,
    /// Newly owned spawns without a mob type or level row.
    pub unspawned: usize,
}

/// How far past the distance where a paced mob starts its swing the swing still lands (retail
/// hits landed 0.77 to 2.19 m from the player's body; sailors start at 1.8 m).
pub const SWING_HIT_MARGIN_M: f32 = 1.0;

/// The item tag of the hits of a mob whose rows the tables lack (retail: the sailors' and risen's
/// tag).
pub const DEFAULT_HIT_TAG: u8 = 6;

/// The stamina a blocked swing takes when the mob's weapon row is missing (Inferred: the retail
/// signifier's light stab, a level 1 mob, took 14.6).
pub const DEFAULT_BLOCK_STAMINA: f32 = 14.6;

/// The capsule of a body: its radius and height (collision note: the `CharacterComponent`
/// capsules of the creature slices), upright, or laid along a four-legged creature's body
/// ([`nw_content::creature_animations::CreatureAnimation::collider_half_line_m`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Capsule {
    /// Its radius.
    pub radius_m: f32,
    /// Its height, from its feet.
    pub height_m: f32,
    /// Half its middle line on the ground plane, m (east, north): zero for an upright capsule.
    pub half_line_m: [f32; 2],
}

/// The ground-plane middle line of an upright capsule: none.
pub const UPRIGHT: [f32; 2] = [0.0; 2];

impl Capsule {
    /// The point of its middle line, for its centre at `centre`, nearest `to` on the ground
    /// plane: where its body is nearest `to` (its centre for an upright capsule).
    pub fn nearest(&self, centre: Position, to: Position) -> Position {
        let [x, y] = nw_sim_core::among::nearest_on_line(
            [centre.x, centre.y],
            self.half_line_m,
            [to.x, to.y],
        );
        Position { x, y, ..centre }
    }

    /// Its body with its centre at `centre` (a capsule from those feet).
    pub fn body_at(&self, centre: Position) -> CharacterBody {
        CharacterBody {
            x: centre.x,
            y: centre.y,
            feet_m: centre.z,
            radius_m: self.radius_m,
            height_m: self.height_m,
            half_line_m: self.half_line_m,
        }
    }
}

/// The body of a mob whose creature the creature table has no capsule of: the legionnaire's,
/// risen's and swarmer's `CharacterComponent` capsule (collision note, section 2); its height
/// for every mob (the creature table keeps the radius only).
pub const DEFAULT_MOB_CAPSULE: Capsule = Capsule {
    radius_m: 0.5,
    height_m: 1.8,
    half_line_m: UPRIGHT,
};

/// The body of one creature on the ground plane: its capsule's radius, the offset of the
/// capsule's middle from the creature's place (right, forward: the slice's `m_shapeOffset`;
/// [`body_centre`]), and half the capsule's middle line when it lies along the body (right,
/// forward).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MobBody {
    /// Its capsule's radius.
    pub radius_m: f32,
    /// Its capsule's middle from its place: right, forward.
    pub offset_m: [f32; 2],
    /// Half its capsule's middle line on the ground plane: right, forward ([`UPRIGHT`] for an
    /// upright capsule).
    pub half_line_m: [f32; 2],
}

/// The body of a creature without one in the creature table: [`DEFAULT_MOB_CAPSULE`]'s radius at
/// its place.
pub const DEFAULT_MOB_BODY: MobBody = MobBody {
    radius_m: DEFAULT_MOB_CAPSULE.radius_m,
    offset_m: [0.0; 2],
    half_line_m: UPRIGHT,
};

/// The vector `local` (right, forward) of a creature facing `yaw`, on the ground plane (east,
/// north).
pub(crate) fn to_world(yaw: f32, local: [f32; 2]) -> [f32; 2] {
    let (sin, cos) = yaw.sin_cos();
    let [right, forward] = local;
    [cos * right - sin * forward, sin * right + cos * forward]
}

/// The middle of the body of a creature at `place` facing `yaw`, whose capsule sits `offset_m`
/// (right, forward) from its place. Observed: the client's capsule of a creature is its
/// `CharacterComponent` shape moved by the component's `m_shapeOffset` (0.55 m forward for the
/// bear, 0.2 m for the stag); in 1,221 retail ledgers the own player stood outside the circle
/// of the capsule's radius around that middle (findings 2026-12-11, mob recheck: wolf p1 0.35
/// m, stag p1 0.42 m beyond the radius).
pub fn body_centre(place: Position, yaw: f32, offset_m: [f32; 2]) -> Position {
    let [east, north] = to_world(yaw, offset_m);
    Position {
        x: place.x + east,
        y: place.y + north,
        z: place.z,
    }
}

/// The body of each creature ([`nw_content::creature_animations::CreatureAnimation::collider_radius_m`]
/// and `collider_offset_m`: the `AICharacterCollider` capsule of its slice), by the slice asset
/// a mob shows and by the vitals id of a mob that shows its vitals id's own look. Observed in
/// the build's creature slices: 0.5 m for most, 0.7 m for an Ancient Guardian, 1.0 m and 1.5 m
/// for the big ones.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MobBodies {
    by_asset: FxHashMap<[u8; ASSET_ID_LEN], MobBody>,
    by_vitals: FxHashMap<u32, MobBody>,
    volumes_by_asset: FxHashMap<[u8; ASSET_ID_LEN], Arc<[HitVolume]>>,
    volumes_by_vitals: FxHashMap<u32, Arc<[HitVolume]>>,
}

impl MobBodies {
    /// The bodies of the creatures `by_asset` and of the vitals ids `by_vitals`.
    pub fn new(
        by_asset: impl IntoIterator<Item = ([u8; ASSET_ID_LEN], MobBody)>,
        by_vitals: impl IntoIterator<Item = (u32, MobBody)>,
    ) -> Self {
        Self {
            by_asset: by_asset.into_iter().collect(),
            by_vitals: by_vitals.into_iter().collect(),
            ..Self::default()
        }
    }

    /// These bodies with the hit volumes of the creatures `by_asset` and of the vitals ids
    /// `by_vitals` ([`nw_content::creature_animations::CreatureRow::hit_volumes`]).
    #[must_use]
    pub fn with_hit_volumes(
        self,
        by_asset: impl IntoIterator<Item = ([u8; ASSET_ID_LEN], Arc<[HitVolume]>)>,
        by_vitals: impl IntoIterator<Item = (u32, Arc<[HitVolume]>)>,
    ) -> Self {
        Self {
            volumes_by_asset: by_asset.into_iter().collect(),
            volumes_by_vitals: by_vitals.into_iter().collect(),
            ..self
        }
    }

    /// The hit volumes of a mob of vitals id `vitals_id` that shows slice asset `asset`, in the
    /// creature's root space: the creature's, else none.
    fn hit_volumes(
        &self,
        vitals_id: Option<u32>,
        asset: Option<[u8; ASSET_ID_LEN]>,
    ) -> &[HitVolume] {
        asset
            .and_then(|asset| self.volumes_by_asset.get(&asset))
            .or_else(|| self.volumes_by_vitals.get(&vitals_id?))
            .map_or(&[], |volumes| volumes)
    }

    /// The body of a mob of vitals id `vitals_id` that shows slice asset `asset`: the
    /// creature's, else [`DEFAULT_MOB_CAPSULE`]'s radius at its place.
    fn body(&self, vitals_id: Option<u32>, asset: Option<[u8; ASSET_ID_LEN]>) -> MobBody {
        asset
            .and_then(|asset| self.by_asset.get(&asset))
            .or_else(|| self.by_vitals.get(&vitals_id?))
            .copied()
            .unwrap_or(DEFAULT_MOB_BODY)
    }
}

/// How far a structure box's spawn place may be from the level's vitals spawn it belongs to
/// (Observed: the two Demon Storm veils stand 0.00 m from their spawn groups' capitals).
const SAME_SPAWN_M: f32 = 1.0;
/// The least weight of an alias entry in the pick of a spawn's look: an entry of `Percent` 0
/// still spawns (Inferred: the dungeon scripts' alias picks count such an entry the same way).
const MIN_LOOK_WEIGHT: u32 = 1;
/// Milliseconds per second.
const MS_PER_S: f32 = 1_000.0;
/// The radius of the body that stands for a hit box ([`HitBox::stand_in`]): a point, with a
/// millimetre for the rounding of a point that lies on a shot's line (our engineering limit).
const STAND_IN_RADIUS_M: f32 = 0.001;
/// Half of a whole.
const HALF: f32 = 0.5;

/// The hit box of a damageable structure spawn ([`nw_world::structure_boxes`]): the box its rigid
/// body of filter `DamageableStructure` takes hits on. Its spawn point is not inside it (the
/// Demon Storm veil's box stands 1.67 m off its spawn point), so a hit tests the box, not a
/// capsule at the spawn point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitBox {
    /// Its middle.
    pub centre: Position,
    /// Its half size along its own x, y and z.
    pub half_extents: [f32; 3],
    /// Its turn about the vertical, radians counter-clockwise from the x axis.
    pub yaw_rad: f32,
    /// The turn of its structure's slice about the vertical, radians counter-clockwise from the
    /// x axis.
    pub spawn_yaw_rad: f32,
}

impl HitBox {
    /// The box of `found`.
    pub fn of(found: &nw_world::structure_boxes::StructureBox) -> Self {
        let [x, y, z] = found.centre;
        Self {
            centre: Position { x, y, z },
            half_extents: found.half_extents,
            yaw_rad: found.yaw_deg.to_radians(),
            spawn_yaw_rad: found.spawn_yaw_deg.to_radians(),
        }
    }

    /// Its own x and y axes on the ground plane.
    fn axes(&self) -> ([f32; 2], [f32; 2]) {
        let (sin, cos) = self.yaw_rad.sin_cos();
        ([cos, sin], [-sin, cos])
    }

    /// `at` in its frame (x and y along its axes, z from its middle).
    fn local(&self, at: Position) -> [f32; 3] {
        let (x_axis, y_axis) = self.axes();
        let (dx, dy) = (at.x - self.centre.x, at.y - self.centre.y);
        [
            dx * x_axis[0] + dy * x_axis[1],
            dx * y_axis[0] + dy * y_axis[1],
            at.z - self.centre.z,
        ]
    }

    /// The world point of `local` (its frame).
    fn world(&self, local: [f32; 3]) -> Position {
        let (x_axis, y_axis) = self.axes();
        Position {
            x: self.centre.x + local[0] * x_axis[0] + local[1] * y_axis[0],
            y: self.centre.y + local[0] * x_axis[1] + local[1] * y_axis[1],
            z: self.centre.z + local[2],
        }
    }

    /// The height of its floor.
    pub fn floor_z(&self) -> f32 {
        self.centre.z - self.half_extents[2]
    }

    /// The body that stands for it seen from `toward`: a capsule of almost no radius
    /// ([`STAND_IN_RADIUS_M`]), as tall as the
    /// box, on the point of its footprint nearest `toward` (at its floor). A player there or
    /// within its own radius touches it; a homing turns toward it.
    pub fn stand_in(&self, toward: Position) -> (Position, Capsule) {
        let local = self.local(toward);
        let near = [
            local[0].clamp(-self.half_extents[0], self.half_extents[0]),
            local[1].clamp(-self.half_extents[1], self.half_extents[1]),
            -self.half_extents[2],
        ];
        (
            self.world(near),
            Capsule {
                radius_m: STAND_IN_RADIUS_M,
                height_m: 2.0 * self.half_extents[2],
                half_line_m: UPRIGHT,
            },
        )
    }

    /// The point of the box farthest along `direction` (world).
    pub fn support(&self, direction: [f32; 3]) -> [f32; 3] {
        let (x_axis, y_axis) = self.axes();
        let along_x = direction[0] * x_axis[0] + direction[1] * x_axis[1];
        let along_y = direction[0] * y_axis[0] + direction[1] * y_axis[1];
        let signed = |half: f32, along: f32| if along < 0.0 { -half } else { half };
        let at = self.world([
            signed(self.half_extents[0], along_x),
            signed(self.half_extents[1], along_y),
            signed(self.half_extents[2], direction[2]),
        ]);
        [at.x, at.y, at.z]
    }

    /// The point of its footprint (at its floor) that a line on the ground plane from `from`
    /// along the direction `(east, north)` (a unit vector) first enters; else the point of the
    /// footprint nearest that line ahead of `from`. A shot tests it as a body of no radius
    /// ([`Self::stand_in`]'s capsule).
    pub fn on_line(&self, from: Position, (east, north): (f32, f32)) -> Position {
        let (x_axis, y_axis) = self.axes();
        let start = self.local(from);
        let dir = [
            east * x_axis[0] + north * x_axis[1],
            east * y_axis[0] + north * y_axis[1],
        ];
        let half = [self.half_extents[0], self.half_extents[1]];
        // The slabs of its two axes (Ericson, Real-Time Collision Detection, 5.3.3).
        let mut enter = 0.0_f32;
        let mut leave = f32::INFINITY;
        for axis in 0..2 {
            if dir[axis].abs() <= f32::EPSILON {
                if start[axis].abs() > half[axis] {
                    leave = -1.0;
                }
                continue;
            }
            let near = (-half[axis] - start[axis]) / dir[axis];
            let far = (half[axis] - start[axis]) / dir[axis];
            enter = enter.max(near.min(far));
            leave = leave.min(near.max(far));
        }
        let floor = -self.half_extents[2];
        if enter <= leave {
            return self.world([start[0] + dir[0] * enter, start[1] + dir[1] * enter, floor]);
        }
        // Missed: the corner nearest the line ahead of its start.
        let corners = [[-1.0, -1.0], [-1.0, 1.0], [1.0, -1.0], [1.0, 1.0]];
        let aside = |corner: &[f32; 2]| {
            let (cx, cy) = (
                corner[0] * half[0] - start[0],
                corner[1] * half[1] - start[1],
            );
            let along = (cx * dir[0] + cy * dir[1]).max(0.0);
            (cx - dir[0] * along).hypot(cy - dir[1] * along)
        };
        let nearest = corners
            .iter()
            .min_by(|a, b| aside(a).total_cmp(&aside(b)))
            .copied()
            .unwrap_or([0.0, 0.0]);
        self.world([nearest[0] * half[0], nearest[1] * half[1], floor])
    }

    /// The turn of its structure's slice as a quaternion (x, y, z, w) about the vertical.
    pub fn spawn_rotation(&self) -> [f32; 4] {
        let (sin, cos) = (self.spawn_yaw_rad * HALF).sin_cos();
        [0.0, 0.0, sin, cos]
    }
}

/// A damageable structure spawn's hit box and its spawner's respawn time.
#[derive(Debug, Clone, Copy, PartialEq)]
struct StructureSpawn {
    hit_box: HitBox,
    respawn_ms: Option<u64>,
}

/// How a mob's swing reaches its target (collision note, section 3: each retail creature lunged
/// forward in its swing, and every retail mob hit landed 0.79 to 1.65 m from the player).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MobReach {
    /// The longest lunge.
    pub lunge_max_m: f32,
    /// It lunges only at a target within this angle of where it aimed at the swing start
    /// (radians).
    pub lunge_turn_rad: f32,
    /// How far the hit shape reaches: from the body's middle for a pace, from the front of the
    /// body for a damage window.
    pub reach_m: f32,
}

/// One full-body fragment of a creature: its fragment and action numbers (its controller
/// definitions) and the last byte of a retail entry of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoveFragment {
    /// The fragment number.
    pub fragment: u16,
    /// The action number.
    pub action: u16,
    /// The last byte of the retail entry.
    pub tail: u8,
}

/// One hit of a mob move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoveHit {
    /// When it lands, after the move starts.
    pub at_ms: u64,
    /// Its `DamageData` row, in the table of its pace's attack ([`PaceAttack::table`]): its
    /// coefficient, damage type, affix and `BlockStaminaDmgMod`.
    pub row: &'static str,
}

/// The attack of a paced mob: its damage row, of the damage table its slice names, and the
/// weapon item its slice's paperdoll holds, whose `BlockStaminaDamage` a blocked hit takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaceAttack {
    /// The unique id of the damage table.
    pub table: &'static str,
    /// The row of its plain swing, and the row its pace's attack factor was fitted to.
    pub row: &'static str,
    /// The weapon item.
    pub weapon: &'static str,
}

/// An attack that a mob picks from its pace.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MobMove {
    /// The fragment it plays.
    pub fragment: MoveFragment,
    /// How long the fragment plays.
    pub length_ms: u64,
    /// Its hits.
    pub hits: &'static [MoveHit],
}

/// The second phase of a boss.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhaseTwo {
    /// The moves it picks from then.
    pub moves: &'static [MobMove],
    /// Its damage then, as a multiple of the first phase's.
    pub damage_mult: f64,
}

/// How a tutorial mob without a tree fights: its pace, measured from the retail tutorial. A
/// paced mob stands on the floor height of its spawn point; the height map does not move it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pace {
    /// Its attack factor.
    pub attack_factor: f64,
    /// Time between two swings: a random time in this range, rolled after each swing. Its first
    /// swing also waits the shortest gap after its fight starts.
    pub swing_gap_ms: (u64, u64),
    /// Its chase speed.
    pub speed_mps: f32,
    /// When a swing hits, after it starts.
    pub hit_delay_ms: u64,
    /// Its attack: the damage row of its swings and the weapon a block's stamina comes from.
    pub attack: PaceAttack,
    /// How it moves and when it swings.
    pub gait: Gait,
    /// How far it sees.
    pub sight_m: f32,
    /// The item scale of its hits on a player: the share of the raw damage that the player's
    /// armor let through.
    pub hit_scale: f32,
    /// Its body.
    pub capsule: Capsule,
    /// How its swing reaches; `None`: it lands within its gait's swing start plus
    /// [`SWING_HIT_MARGIN_M`].
    pub reach: Option<MobReach>,
    /// The attacks it picks from, at random; empty: one swing of [`Pace::hit_delay_ms`]. With
    /// moves, the swing gap is the time after a move's end.
    pub moves: &'static [MobMove],
    /// Its second phase, for a boss.
    pub phase_two: Option<PhaseTwo>,
}

/// A mob spawned for one player.
#[derive(Debug, Clone)]
struct Personal {
    spawn: VitalsSpawn,
    owner: u64,
    /// The mob sees no player until its fight starts.
    held: bool,
    pace: Option<Pace>,
    /// The gap before its next swing, when paced.
    swing_gap_ms: u64,
    /// Until this time the mob does nothing (a scripted pause).
    frozen_until_ms: u64,
    /// Hits do no damage until this time.
    absorb_until_ms: u64,
    /// It fights in its pace's second phase.
    in_phase_two: bool,
    /// The slice asset of its retail card, when its vitals id has more than one look.
    asset: Option<[u8; ASSET_ID_LEN]>,
    /// The leash of its chase: its slice's `CombatLeashDistance`.
    leash_m: f32,
}

/// The mobs of one sim.
pub struct Mobs {
    spawns: Arc<[VitalsSpawn]>,
    /// Personal mobs by index; their indexes are of this sim's block ([`ExtraIndexes`]).
    personal: FxHashMap<u32, Personal>,
    /// GM mobs by index, with their spawns; their indexes are of this sim's block too.
    gm: BTreeMap<u32, VitalsSpawn>,
    /// The design overrides of the GM mobs that have any, by spawn index.
    gm_ai: BTreeMap<u32, SpawnAi>,
    /// The slice assets of the GM mobs shown with their own slice (an invasion's cow launcher
    /// grunt), by spawn index; the others show their vitals id's most seen look.
    gm_assets: BTreeMap<u32, [u8; ASSET_ID_LEN]>,
    /// The looks of the world spawns of the alias spawners ([`Mobs::set_spawn_looks`]).
    spawn_looks: Arc<SpawnLooks>,
    /// The slice asset each world mob of an alias spawner was last made with, by spawn index.
    rolled_looks: FxHashMap<u32, [u8; ASSET_ID_LEN]>,
    /// The capital places of the area spawn groups ([`Mobs::set_area_groups`]).
    area_groups: Vec<Position>,
    /// The vitals ids of the objects of the area spawn groups ([`Mobs::set_area_groups`]).
    area_group_vitals: Vec<u32>,
    /// Mobs a tree spawned (`ExecuteSpawn`) by index; their indexes are of this sim's block
    /// ([`ExtraIndexes`]).
    summoned: FxHashMap<u32, Summoned>,
    /// The design overrides of each spawn of the spawn list (empty: none).
    overrides: Arc<[Option<SpawnAi>]>,
    /// The creatures' capsules ([`Mobs::capsule`]).
    bodies: Arc<MobBodies>,
    /// The indexes of the personal, GM and summoned mobs.
    extra: ExtraIndexes,
    data: Arc<CombatData>,
    ai: Arc<MobAi>,
    wake_radius_m: f32,
    sleep_after_ms: u64,
    respawn_ms: u64,
    /// Whether a dead world mob comes back ([`CombatSettings::world_mobs_respawn`]).
    world_mobs_respawn: bool,
    /// Looked up many times per awake mob on every tick, so with a fast hash.
    live: LiveMobs,
    owned: FxHashSet<u32>,
    awake: BTreeSet<u32>,
    spawn_grid: Option<SpatialGrid<u32>>,
    /// The awake mobs by place for the group aggro, and when it was made.
    aggro_grid: Option<(u64, SpatialGrid<u32>)>,
    dice: Dice,
    brain_runs: u64,
    /// Where each player last scanned for mobs to wake.
    scanned: HashMap<u64, Position>,
    wake_scans: u64,
    /// Mobs that left since the last [`Mobs::take_left`]: removed, or gone with their cell.
    left: Vec<u64>,
    /// Mobs that respawned since the last [`Mobs::take_respawned`].
    respawned: Vec<u64>,
    /// Mobs that fell asleep since the last [`Mobs::take_slept`].
    slept: Vec<u64>,
    /// The encounter events the mobs' trees sent since the last
    /// [`Mobs::take_encounter_events`]: (mob, event id).
    encounter_events: Vec<(u64, String)>,
    /// The slice triggers the mobs ran since the last [`Mobs::take_triggers`]: (mob, trigger).
    triggers: Vec<(u64, SliceTriggerRef)>,
    /// The status effects the sim holds on each mob ([`Mobs::set_held_effects`]).
    held: FxHashMap<u64, HeldEffects>,
    /// The status effects the mobs' trees put on them (`true`) or took off since the last
    /// [`Mobs::take_status_changes`]: (mob, effect id, put on).
    status_changes: Vec<(u64, String, bool)>,
    /// The spells the mobs' clips cast since the last [`Mobs::take_casts`]: (mob, cast).
    casts: Vec<(u64, SpellCast)>,
    /// The way searches off the tick ([`Mobs::search_paths_off_tick`]); `None`: in the tick.
    paths: Option<PathPool>,
    /// The mobs that take no hits now, by spawn index ([`Mobs::set_invulnerable`]).
    invulnerable: FxHashMap<u32, Invulnerable>,
    /// The damageable structure spawns, by spawn index ([`Mobs::set_structure_boxes`]).
    structures: FxHashMap<u32, StructureSpawn>,
}

/// How a mob that takes no hits shows it: its vitals send `invulnerability` 1, and
/// `displayImmuneWhenInvulnerable` 1 when `display_immune` (Observed: Isabella's intro sent
/// both, `99g_msq_sm_destroyenemy` 119.447 s; her floors sent `invulnerability` alone, 155.045 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invulnerable {
    /// The client shows "Immune" on its hits.
    pub display_immune: bool,
}

/// Metres between mobs spawned together (a GM command, a tree's summon), on a ring around the
/// point.
pub(crate) const SPAWN_SPACING_M: f32 = 2.0;

/// `count` points on a ring around (`x`, `y`), [`SPAWN_SPACING_M`] apart; one point is the
/// centre itself.
pub(crate) fn ring(x: f32, y: f32, count: u32) -> Vec<(f32, f32)> {
    if count == 1 {
        return vec![(x, y)];
    }
    let steps = count as f32;
    let radius = SPAWN_SPACING_M * steps / std::f32::consts::TAU;
    (0..count)
        .map(|step| {
            let angle = std::f32::consts::TAU * step as f32 / steps;
            (x + radius * angle.cos(), y + radius * angle.sin())
        })
        .collect()
}

/// The spawns that a sim of `level` spawns. Every mob of the tutorial is a fight of its quest,
/// which the tutorial script spawns for each player (its level file also lists the island's
/// fights as plain spawns); every other level keeps all its spawns.
pub fn spawns_of_level(level: &str, spawns: &[VitalsSpawn]) -> Arc<[VitalsSpawn]> {
    if level == TUTORIAL_FOLDER {
        return Arc::from([]);
    }
    spawns.iter().cloned().collect()
}

/// Which spawns a sim leaves to others.
#[derive(Debug, Clone, Copy)]
pub struct SpawnFilter<'a> {
    /// An instance sim whose level has a dungeon script: the script spawns its encounters' mobs
    /// as their stages run, so the encounter spawns (`IsEncounter`) are left out.
    pub scripted: bool,
    /// The open map: the encounter spawns of the encounters it does not run are left out
    /// (see [`is_unrun`]).
    pub open_map: bool,
    /// The vitals categories, for the open map's rule.
    pub kill_types: &'a KillTypes,
    /// The places of the encounters of the scripts on the open map's level
    /// (`run::script_encounter_places`): its own script spawns their mobs, and an instance sim
    /// runs the others, so the encounter spawns of their groups are left out.
    pub scripted_at: &'a [[f32; 3]],
}

/// How far from its group's place the level file puts an encounter spawn of a spawn group
/// (Observed: 0 to 0.62 m at the storm priest's group, his minion spawn points; the script
/// spawns the priest 5 m from there).
const SPAWN_GROUP_M: f32 = 2.0;

/// Whether the encounter spawn `spawn` belongs to a spawn group at one of `places`.
pub(crate) fn in_scripted_group(spawn: &VitalsSpawn, places: &[[f32; 3]]) -> bool {
    spawn.is_encounter
        && places.iter().any(|place| {
            (spawn.position[0] - place[0]).hypot(spawn.position[1] - place[1]) <= SPAWN_GROUP_M
        })
}

/// The spawns of `spawns` that `filter` keeps, with their design overrides. `ai` holds the
/// overrides of `spawns` in spawn order ([`crate::mob_ai::resolve_ai`]) and a mob finds its own
/// by its spawn index ([`Mobs::set_ai`]), so a spawn left out takes its overrides with it: else
/// every later mob runs the profile and patrol path of another spawn (live hunt 2026-10-31: mobs
/// at their spawn reset their fight on every think, their path 3.7 to 4.6 km away).
pub fn sim_spawns(
    spawns: &[VitalsSpawn],
    ai: &[Option<SpawnAi>],
    filter: SpawnFilter<'_>,
) -> (Arc<[VitalsSpawn]>, Arc<[Option<SpawnAi>]>) {
    let (kept, overrides): (Vec<VitalsSpawn>, Vec<Option<SpawnAi>>) = spawns
        .iter()
        .enumerate()
        .filter(|(_, spawn)| {
            let scripted = filter.scripted && spawn.is_encounter;
            let unrun = filter.open_map && is_unrun(spawn, filter.kill_types);
            !(scripted || unrun || in_scripted_group(spawn, filter.scripted_at))
        })
        .map(|(index, spawn)| (spawn.clone(), ai.get(index).cloned().flatten()))
        .unzip();
    (kept.into(), overrides.into())
}

/// Whether `spawn` is an encounter spawn of an encounter that the open map does not run (a
/// vitals row in an `UNRUN_ENCOUNTER_CATEGORIES` category). Observed (data, build 25810808),
/// each an encounter spawn and named by no task:
/// - the invasion's 29,235: the forts' siege encounters (`Siege_Fort_BrimstoneSands`, ...), up
///   to 2,226 at one point; the open map runs no invasion (Inferred: a war game mode of its own).
/// - the breaches' 29,664: the export lists, at each breach spawn group's place, the mob of every
///   difficulty of every breach kind the group may spawn (`corruption_swarmer_dt1` to `_dt6`,
///   `_dt1` twice in the aliases); the encounter runner spawns a breach's mobs of its own
///   difficulty itself (`world::dungeon_script`, breaches note 2026-11-11), so none of these
///   stands as a spawn.
///
/// With the categories that start so, 59,214 of the open map's 115,965 spawns are left out (sim
/// log 2026-10-31). Awake, one fort's 2,226 ran the sim's mob tick to 175 ms (live hunt). Retail
/// showed no mob of an encounter spawn either: general-other-01, 711 to 732 s, the player within
/// 25 m of the `loot_goblin` of `Enc_WorldEvent_LootGoblin_00` and no goblin in the capture.
fn is_unrun(spawn: &VitalsSpawn, kill_types: &KillTypes) -> bool {
    spawn.is_encounter
        && kill_types
            .of(spawn.vitals_id)
            .is_some_and(|(_, categories)| {
                categories
                    .iter()
                    .any(|category| is_unrun_encounter(category))
            })
}

/// Whether vitals category `category` starts with one of `UNRUN_ENCOUNTER_CATEGORIES` (case
/// aside).
fn is_unrun_encounter(category: &str) -> bool {
    UNRUN_ENCOUNTER_CATEGORIES.iter().any(|start| {
        category
            .get(..start.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(start))
    })
}

fn position_of(spawn: &VitalsSpawn) -> Position {
    let [x, y, z] = spawn.position;
    Position { x, y, z }
}

impl MobChanges {
    /// Adds the counts of `other`.
    pub const fn add(&mut self, other: Self) {
        self.spawned += other.spawned;
        self.removed += other.removed;
        self.unspawned += other.unspawned;
    }
}

/// What one mob did in a tick.
struct Step {
    index: u32,
    hits: Vec<MobAttackIntent>,
    acquired: Option<u64>,
    sleeps: bool,
    /// Its tree ran.
    ticked: bool,
    /// The encounter events its tree sent.
    encounter_events: Vec<NameId>,
    /// The mobs its tree spawned.
    summons: Vec<Summon>,
    /// The slice triggers it ran.
    triggers: Vec<SliceTriggerRef>,
    /// The triggers it ran on other mobs: (mob, trigger name).
    remote_triggers: Vec<(u64, NameId)>,
    /// The facts it set on other mobs.
    remote_facts: Vec<RemoteFact>,
    /// The orders it gave other mobs: (mob, order).
    orders: Vec<(u64, u32)>,
    /// The status effects its tree put on it or took off.
    status_changes: Vec<(NameId, bool)>,
    /// The spells its clips cast.
    casts: Vec<SpellCast>,
}

/// A mob that a tree spawned.
#[derive(Debug, Clone, PartialEq)]
struct Summoned {
    spawn: VitalsSpawn,
    /// The creature slice it shows (its tree's `ExecuteSpawn` slice).
    asset: [u8; ASSET_ID_LEN],
}

/// What every mind reads in a tick.
struct TickView<'a> {
    ai: &'a MobAi,
    players: &'a SpatialGrid<u64>,
    personal: &'a FxHashMap<u32, Personal>,
    ground: &'a (dyn Ground + Sync),
    wake_m: f32,
    now_ms: u64,
    /// The mobs with networked tags.
    tagged: &'a [TaggedMob],
    /// The status effects on the mobs.
    held: &'a FxHashMap<u64, HeldEffects>,
    /// The way searches off the tick.
    paths: Option<&'a PathPool>,
}

impl TickView<'_> {
    /// The players mob `index` at `at` may take as targets: those within the wake radius; a
    /// personal mob's owner only, once it is not held.
    fn seen(&self, index: u32, at: Position) -> Vec<Seen> {
        let personal = self.personal.get(&index);
        self.players
            .near(at)
            .filter(|(_, position)| position.horizontal_distance(at) <= self.wake_m)
            .filter(|(entity, _)| personal.is_none_or(|mob| !mob.held && mob.owner == *entity))
            .map(|(entity, position)| Seen { entity, position })
            .collect()
    }

    /// One step of the tree mob `index`.
    fn think(&self, index: u32, mob: &mut Mob) -> Step {
        let mut step = Step {
            index,
            hits: Vec::new(),
            acquired: None,
            sleeps: false,
            ticked: false,
            encounter_events: Vec::new(),
            summons: Vec::new(),
            triggers: Vec::new(),
            remote_triggers: Vec::new(),
            remote_facts: Vec::new(),
            orders: Vec::new(),
            status_changes: Vec::new(),
            casts: Vec::new(),
        };
        if let Mind::Tree(mind) = &mob.mind
            && !mind.due(self.now_ms)
        {
            return step;
        }
        let seen = self.seen(index, mob.position);
        step.sleeps = seen.is_empty();
        if !step.sleeps {
            mob.near_ms = self.now_ms;
        }
        if matches!(mob.mind, Mind::Tree(_)) {
            mob.land(self.ground);
        }
        let Mind::Tree(mind) = &mut mob.mind else {
            return step;
        };
        if mind.target().is_some() {
            mob.near_ms = self.now_ms;
        }
        let around = Surroundings {
            now_ms: self.now_ms,
            seen: &seen,
            ground: self.ground,
            // A share of a health bar.
            #[allow(clippy::cast_precision_loss, reason = "a share of a health bar")]
            health_share: mob.health.current() as f32 / mob.health.max().max(1) as f32,
            entity: mob_entity(index),
            tagged: self.tagged,
            held: self.held.get(&mob_entity(index)),
            paths: self.paths,
        };
        let thought = mind.step(self.ai, &mut mob.position, &around);
        step.sleeps &= mind.target().is_none();
        if thought.healed {
            mob.health.refill();
            tracing::debug!(
                mob = mob_entity(index),
                "mob healed at the end of its reset"
            );
        }
        step.acquired = thought.acquired;
        step.ticked = thought.ticked;
        step.encounter_events = thought.encounter_events;
        step.summons = thought.summons;
        step.triggers = thought.triggers;
        step.remote_triggers = thought.remote_triggers;
        step.remote_facts = thought.remote_facts;
        step.orders = thought.orders;
        step.status_changes = mind.take_status_changes();
        step.casts = thought.casts;
        step.hits = thought
            .hits
            .into_iter()
            .map(|hit| MobAttackIntent {
                mob: mob_entity(index),
                target: hit.target,
                target_at: hit.target_at,
                mob_move: None,
                strike: Some(hit.strike),
            })
            .collect();
        step
    }
}

impl Mobs {
    /// No mob yet; the spawns of the cells come with [`Mobs::set_cells`].
    pub fn new(spawns: Arc<[VitalsSpawn]>, combat: &CombatSettings) -> Self {
        Self {
            spawns,
            personal: FxHashMap::default(),
            gm: BTreeMap::new(),
            gm_ai: BTreeMap::new(),
            gm_assets: BTreeMap::new(),
            spawn_looks: Arc::default(),
            rolled_looks: FxHashMap::default(),
            area_groups: Vec::new(),
            area_group_vitals: Vec::new(),
            summoned: FxHashMap::default(),
            overrides: Arc::from([]),
            bodies: Arc::default(),
            extra: ExtraIndexes::of_block(combat.mob_id_block),
            data: Arc::clone(&combat.data),
            ai: Arc::clone(&combat.ai),
            wake_radius_m: combat.wake_radius_m,
            sleep_after_ms: combat.sleep_after_ms,
            respawn_ms: combat.mob_respawn_ms,
            world_mobs_respawn: combat.world_mobs_respawn,
            live: LiveMobs::new(),
            owned: FxHashSet::default(),
            awake: BTreeSet::new(),
            spawn_grid: None,
            aggro_grid: None,
            dice: Dice::new(combat.seed),
            brain_runs: 0,
            scanned: HashMap::new(),
            wake_scans: 0,
            left: Vec::new(),
            respawned: Vec::new(),
            slept: Vec::new(),
            encounter_events: Vec::new(),
            triggers: Vec::new(),
            held: FxHashMap::default(),
            status_changes: Vec::new(),
            casts: Vec::new(),
            paths: None,
            invulnerable: FxHashMap::default(),
            structures: FxHashMap::default(),
        }
    }

    /// Gives each spawn of `boxes` its hit box and its spawner's respawn time: the spawn of the
    /// same vitals row within [`SAME_SPAWN_M`] of the box's spawn place. Returns how many
    /// spawns took one.
    pub fn set_structure_boxes(
        &mut self,
        boxes: &nw_world::structure_boxes::StructureBoxes,
    ) -> usize {
        let mut found = FxHashMap::default();
        for structure in &boxes.boxes {
            let vitals_id = nw_formats::objectstream::lowercase_crc32(&structure.vitals_id);
            let [x, y, z] = structure.spawn;
            let place = Position { x, y, z };
            let index = self.spawns.iter().position(|spawn| {
                spawn.vitals_id == vitals_id
                    && position_of(spawn).horizontal_distance(place) <= SAME_SPAWN_M
            });
            let Some(index) = index.and_then(|index| u32::try_from(index).ok()) else {
                continue;
            };
            // The middle of the spawner's respawn range, seconds.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "ms"
            )]
            let respawn_ms = structure
                .respawn_s
                .map(|[min, max]| ((min + max) * HALF * MS_PER_S).round() as u64);
            found.insert(
                index,
                StructureSpawn {
                    hit_box: HitBox::of(structure),
                    respawn_ms,
                },
            );
        }
        self.structures = found;
        self.structures.len()
    }

    /// The hit box of mob `entity`, when it is a damageable structure spawn.
    pub fn hit_box(&self, entity: u64) -> Option<HitBox> {
        Some(self.structures.get(&spawn_index(entity)?)?.hit_box)
    }

    /// How far mob `entity` standing at `at` is from `from` on the ground plane: to its hit box
    /// when it has one ([`HitBox::stand_in`]), else to its place.
    pub fn distance_from(&self, entity: u64, at: Position, from: Position) -> f32 {
        self.hit_box(entity)
            .map_or(at, |hit_box| hit_box.stand_in(from).0)
            .horizontal_distance(from)
    }

    /// Mob `entity` takes no hits while `state` is set ([`Self::hurt`] refuses them), or takes
    /// them again with `None`. Its owner (a boss script) sets and clears it.
    pub fn set_invulnerable(&mut self, entity: u64, state: Option<Invulnerable>) {
        let Some(index) = spawn_index(entity) else {
            return;
        };
        match state {
            Some(state) => {
                self.invulnerable.insert(index, state);
            }
            None => {
                self.invulnerable.remove(&index);
            }
        }
    }

    /// How mob `entity` shows that it takes no hits; `None` while it takes them.
    pub fn invulnerable(&self, entity: u64) -> Option<Invulnerable> {
        self.invulnerable.get(&spawn_index(entity)?).copied()
    }

    /// The mobs' way searches run off the tick, on threads of their own over `ground` (the ground
    /// of [`Mobs::tick`]; [`nw_sim_core::way_search::pool_threads`] of the tick's `threads`): a
    /// mob asks, and walks the way from the tick its answer comes in.
    ///
    /// # Errors
    ///
    /// The system refused a thread; the searches stay in the tick.
    pub fn search_paths_off_tick(
        &mut self,
        ground: Arc<dyn Ground + Send + Sync>,
        threads: usize,
    ) -> std::io::Result<()> {
        let threads = nw_sim_core::way_search::pool_threads(threads);
        self.paths = Some(PathPool::new(ground, threads, PATH_ASK_LIFE)?);
        Ok(())
    }

    /// Gives each tree mob the answers of its way searches off the tick.
    fn take_path_answers(&mut self) {
        let Some(paths) = &self.paths else {
            return;
        };
        let mut given = 0_u64;
        for answer in paths.answers() {
            let Some(mob) = spawn_index(answer.mob).and_then(|index| self.live.get_mut(&index))
            else {
                continue;
            };
            if let Mind::Tree(mind) = &mut mob.mind {
                mind.path_answered(&self.ai, answer);
                given += 1;
            }
        }
        crate::tail_trace::paths_applied(given);
    }

    /// The shared AI.
    pub fn ai(&self) -> &MobAi {
        &self.ai
    }

    /// The mobs that left since the last call (removed, or gone with their cell), by entity
    /// number; their ids end with them.
    pub fn take_left(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.left)
    }

    /// The mobs that respawned since the last call, by entity number: each is a new spawn with a
    /// new id and card, as on retail (GDE id note).
    pub fn take_respawned(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.respawned)
    }

    /// The mobs that fell asleep since the last call, by entity number: when a player comes near
    /// again each spawns afresh for its clients, as on retail (mobs note 2026-10-31: a beach
    /// sailor left alone showed the `Spawn` fragment again when the player came back, 960.76 s,
    /// with no death; Inferred: its id and place stay).
    pub fn take_slept(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.slept)
    }

    /// The encounter events the mobs' trees sent since the last call: (mob, event id).
    pub fn take_encounter_events(&mut self) -> Vec<(u64, String)> {
        std::mem::take(&mut self.encounter_events)
    }

    /// The slice triggers the mobs ran since the last call: (mob, trigger).
    pub fn take_triggers(&mut self) -> Vec<(u64, SliceTriggerRef)> {
        std::mem::take(&mut self.triggers)
    }

    /// The archetype of a mob of `spawn` shown with slice asset `asset` (else its vitals id's
    /// most seen look).
    fn archetype(&self, spawn: &VitalsSpawn, asset: Option<[u8; ASSET_ID_LEN]>) -> Option<u32> {
        self.ai.archetype_for(spawn.vitals_id, asset)
    }

    /// The attack of a thing of vitals id `vitals_id` at level `level` (a mob, or a start object
    /// that hits: an explosive barrel), or `None` without its rows.
    pub fn attack_of(&self, vitals_id: u32, level: u32) -> Option<MobAttack> {
        let kind = self.data.mob_type(vitals_id)?;
        let level = self.data.level(level)?;
        Some(MobAttack {
            base_damage: mob_base_hit(level.base_damage, kind.damage_mod, kind.category_damage_mod),
            damage_mod: PLAIN_DAMAGE_MOD,
            factor: ROW_CARRIES_ATTACK,
        })
    }

    /// The attack of a gimmick/structure object (such as an explosive barrel) at `level`:
    /// `Explosive_Barrel_10_12MB06` has `VitalsCategories = ["Prey"]` (`Critter`, tiny
    /// `damage_mod` giving `amount=6` in live-20261206a), whereas `DamageTable_Structures`
    /// (`Gimmick_Explosive_Barrel`) scales off the level's plain base damage (like `turrets.rs`).
    pub fn gimmick_attack_of(&self, vitals_id: u32, level: u32) -> Option<MobAttack> {
        let kind = self.data.mob_type(vitals_id)?;
        let level = self.data.level(level)?;
        let typed = mob_base_hit(level.base_damage, kind.damage_mod, kind.category_damage_mod);
        let plain = mob_base_hit(level.base_damage, PLAIN_DAMAGE_MOD, PLAIN_DAMAGE_MOD);
        Some(MobAttack {
            base_damage: typed.max(plain),
            damage_mod: PLAIN_DAMAGE_MOD,
            factor: ROW_CARRIES_ATTACK,
        })
    }

    /// The mob of spawn `index` (`spawn`, shown with `asset`), or `None` without its rows.
    fn make(
        &self,
        index: u32,
        spawn: &VitalsSpawn,
        asset: Option<[u8; ASSET_ID_LEN]>,
    ) -> Option<Mob> {
        let kind = self.data.mob_type(spawn.vitals_id)?;
        let level = self.data.level(spawn.level)?;
        let at = position_of(spawn);
        let overrides = self
            .overrides
            .get(index as usize)
            .and_then(Option::as_ref)
            .or_else(|| self.gm_ai.get(&index));
        let mind = self
            .archetype(spawn, asset)
            .and_then(|archetype| {
                // Spawn facing: the world file keeps no spawn rotation (Unknown): north.
                TreeMind::new(&self.ai, archetype, at, 0.0, u64::from(index), overrides)
            })
            .map_or(Mind::Still, |mut mind| {
                mind.set_scale(kind.scale);
                mind.set_body(self.bodies.body(Some(spawn.vitals_id), asset));
                if let Some(guard) = kind.guard {
                    mind.set_guard(guard);
                }
                if let Some(tier) = kind.difficulty_tier {
                    mind.set_difficulty_tier(tier);
                }
                if let Some(chase_m) = self
                    .ai
                    .chase_fallback(mind.archetype(), kind.creature_type.as_deref())
                {
                    mind.set_chase_fallback(chase_m);
                }
                Mind::Tree(Box::new(mind))
            });
        Some(Mob {
            position: at,
            health: Health::full(mob_max_health(
                level.base_max_health,
                kind.health_mod,
                kind.category_health_mod,
            )),
            attack: self.attack_of(spawn.vitals_id, spawn.level)?,
            mind,
            dead_since_ms: None,
            awake: false,
            near_ms: 0,
            grounded: false,
            buried: false,
        })
    }

    /// Spawns a personal mob of `spawn` for player `owner` at `now_ms`, held idle when `held`,
    /// shown with slice asset `asset` when given; its entity number, or `None` without its rows.
    /// A mob whose slice has a tree runs it; `pace` is the measured script of a tutorial mob
    /// without one (a paced mob that fights at once waits one interval before its first hit).
    pub fn spawn_personal(
        &mut self,
        spawn: VitalsSpawn,
        owner: u64,
        held: bool,
        pace: Option<Pace>,
        asset: Option<[u8; ASSET_ID_LEN]>,
        now_ms: u64,
    ) -> Option<u64> {
        let index = self.free_extra_index()?;
        let mut mob = self.make(index, &spawn, asset)?;
        let leash_m = self.leash_of(&spawn, asset);
        if let Some(pace) = pace {
            mob.attack.factor = pace.attack_factor;
            let mut brain = ChaseBrain::new(position_of(&spawn), pace.sight_m);
            if !held {
                brain.wait_to_attack(now_ms);
            }
            mob.mind = Mind::Chase(Box::new(brain));
        }
        let swing_gap_ms = pace.map_or(0, |pace| pace.swing_gap_ms.0);
        self.extra.next = self.extra.after(index);
        self.live.insert(index, mob);
        self.wake_index(index);
        self.personal.insert(
            index,
            Personal {
                spawn,
                owner,
                held,
                pace,
                swing_gap_ms,
                frozen_until_ms: 0,
                absorb_until_ms: 0,
                in_phase_two: false,
                asset,
                leash_m,
            },
        );
        Some(mob_entity(index))
    }

    /// The design overrides of the spawn list, in spawn order; set before the first cells.
    pub fn set_ai(&mut self, overrides: Arc<[Option<SpawnAi>]>) {
        self.overrides = overrides;
    }

    /// Sets the creatures' capsules ([`Mobs::capsule`]).
    pub fn set_bodies(&mut self, bodies: Arc<MobBodies>) {
        self.bodies = bodies;
    }

    /// Gives the world spawns of the alias spawners their looks: each mob of such a spawn shows
    /// one entry of its alias, picked anew (by `Percent`) each time it spawns.
    pub fn set_spawn_looks(&mut self, looks: Arc<SpawnLooks>) {
        self.spawn_looks = looks;
    }

    /// The look of a new mob of world spawn `index`: one entry of its alias spawner, picked
    /// anew; `None` for a spawn without one. Observed (retail captures): after a death the next
    /// mob of 8 two-entry spawners showed the other slice 4 times and the same one 4 times.
    fn new_look(&mut self, index: u32) -> Option<[u8; ASSET_ID_LEN]> {
        let spawn = self.spawns.get(index as usize)?;
        let looks = self.spawn_looks.looks(spawn)?;
        let dice = &mut self.dice;
        let look = weighted(
            |total| dice.below(total),
            looks,
            |look| look.percent.max(MIN_LOOK_WEIGHT),
        )?;
        self.rolled_looks.insert(index, look.asset);
        Some(look.asset)
    }

    /// A new mob of spawn `index` (`spawn`), with a new look when it is a world spawn of an
    /// alias spawner ([`Mobs::new_look`]).
    fn make_world(&mut self, index: u32, spawn: &VitalsSpawn) -> Option<Mob> {
        let look = self.new_look(index);
        self.make(index, spawn, look)
    }

    /// The capitals of the area spawn groups whose objects the world keeps standing at the
    /// groups' locations (`world::seasonal_spawns`): the level file lists such a group's vitals
    /// spawns at its capital, where no retail object stands, so these spawns get no mob (the
    /// ones that stand go).
    ///
    /// Observed (own capture of 2026-11-30): the explosive barrel group of the pirate shore camp
    /// of Monarch's Bluffs has two level spawns at its capital (6855, 2286); retail showed its
    /// barrels at 17 places, each one of the group's locations, and none at the capital.
    ///
    /// A level spawn of one of `object_vitals` (the vitals ids of the groups' objects) gets no
    /// mob at any place: such a thing is a start object with a card of its own, and a mob of it
    /// would go out with a creature's members. Observed (the same capture): the level lists two
    /// barrel spawns of the boat landing encounter at 6766.87, 2175.18; retail showed barrels
    /// 28 m from there (6739.57, 2164.22) and none there.
    pub fn set_area_groups(&mut self, capitals: Vec<Position>, object_vitals: Vec<u32>) {
        self.area_groups = capitals;
        self.area_group_vitals = object_vitals;
        let spawns = Arc::clone(&self.spawns);
        for (index, spawn) in (0_u32..).zip(spawns.iter()) {
            if self.in_area_group(spawn) && self.live.remove(&index).is_some() {
                self.awake.remove(&index);
                self.left.push(mob_entity(index));
            }
        }
    }

    /// Whether the level spawn `spawn` is one of an area spawn group's: at its capital, or of
    /// the vitals id of its objects.
    fn in_area_group(&self, spawn: &VitalsSpawn) -> bool {
        self.area_group_vitals.contains(&spawn.vitals_id)
            || self
                .area_groups
                .iter()
                .any(|capital| capital.horizontal_distance(position_of(spawn)) <= SPAWN_GROUP_M)
    }

    /// Spawns a GM mob of `spawn` with the design overrides `ai` (a script mob's waypoints),
    /// shown with slice asset `asset` when given (its archetype follows the slice); its entity
    /// number, or `None` without its rows.
    pub fn spawn_gm(
        &mut self,
        spawn: VitalsSpawn,
        ai: Option<SpawnAi>,
        asset: Option<[u8; ASSET_ID_LEN]>,
    ) -> Option<u64> {
        let index = self.free_extra_index()?;
        if let Some(ai) = ai {
            self.gm_ai.insert(index, ai);
        }
        let Some(mob) = self.make(index, &spawn, asset) else {
            self.gm_ai.remove(&index);
            return None;
        };
        self.extra.next = self.extra.after(index);
        if let Some(asset) = asset {
            self.gm_assets.insert(index, asset);
        }
        self.live.insert(index, mob);
        self.wake_index(index);
        self.gm.insert(index, spawn);
        Some(mob_entity(index))
    }

    /// The next index of this sim's block ([`ExtraIndexes`]) that no mob holds; `None` when
    /// every index of the block is held.
    fn free_extra_index(&self) -> Option<u32> {
        let mut index = self.extra.next;
        for _ in 0..EXTRA_BLOCK_LEN {
            let held = self.live.contains_key(&index)
                || self.personal.contains_key(&index)
                || self.gm.contains_key(&index)
                || self.summoned.contains_key(&index);
            if !held {
                return Some(index);
            }
            index = self.extra.after(index);
        }
        None
    }

    /// Removes the GM mob `entity`; `false` when it is not one.
    pub fn remove_gm(&mut self, entity: u64) -> bool {
        let Some(index) = spawn_index(entity).filter(|index| self.gm.remove(index).is_some())
        else {
            return false;
        };
        self.gm_ai.remove(&index);
        self.gm_assets.remove(&index);
        self.invulnerable.remove(&index);
        self.live.remove(&index);
        self.awake.remove(&index);
        self.left.push(entity);
        true
    }

    /// Every live mob (spawned, alive or waiting for its respawn), by entity number.
    pub fn live_entities(&self) -> Vec<u64> {
        self.live.keys().map(|index| mob_entity(*index)).collect()
    }

    /// The GM mobs, by entity number.
    pub fn gm_mobs(&self) -> Vec<u64> {
        self.gm.keys().map(|index| mob_entity(*index)).collect()
    }

    /// The GM mobs whose spawn point `owns` refuses.
    pub fn gm_mobs_outside(&self, owns: impl Fn(Position) -> bool) -> Vec<u64> {
        self.gm
            .iter()
            .filter(|(_, spawn)| !owns(position_of(spawn)))
            .map(|(index, _)| mob_entity(*index))
            .collect()
    }

    /// Lets the held personal mobs of `owner` see it at `now_ms`; a paced one waits one interval
    /// before its first hit.
    pub fn release(&mut self, owner: u64, now_ms: u64) {
        for (index, personal) in self
            .personal
            .iter_mut()
            .filter(|(_, mob)| mob.owner == owner && mob.held)
        {
            personal.held = false;
            if let Some(Mob {
                mind: Mind::Chase(brain),
                ..
            }) = self.live.get_mut(index)
            {
                brain.wait_to_attack(now_ms);
            }
        }
    }

    /// Removes the personal mob `entity`.
    pub fn remove_personal(&mut self, entity: u64) {
        if let Some(index) = spawn_index(entity)
            && self.personal.remove(&index).is_some()
        {
            self.live.remove(&index);
            self.awake.remove(&index);
            self.left.push(entity);
        }
    }

    /// The owner of mob `entity` when it is personal.
    pub fn owner(&self, entity: u64) -> Option<u64> {
        self.personal
            .get(&spawn_index(entity)?)
            .map(|personal| personal.owner)
    }

    /// The slice asset of mob `entity`'s retail card, when it has its own (a personal, summoned
    /// or GM mob spawned with one, or a world mob of an alias spawner).
    pub fn asset(&self, entity: u64) -> Option<[u8; ASSET_ID_LEN]> {
        let index = spawn_index(entity)?;
        self.personal
            .get(&index)
            .and_then(|personal| personal.asset)
            .or_else(|| self.summoned.get(&index).map(|summoned| summoned.asset))
            .or_else(|| self.gm_assets.get(&index).copied())
            .or_else(|| self.rolled_looks.get(&index).copied())
    }

    /// The state of mob `entity`, when it lives here.
    pub fn state(&self, entity: u64) -> Option<MobState> {
        let index = spawn_index(entity)?;
        let mob = self.live.get(&index)?;
        let state = mob.state(&self.ai);
        Some(if state == MobState::Dead || self.awake.contains(&index) {
            state
        } else {
            MobState::Asleep
        })
    }

    /// Whether mob `entity` fights a target, when it lives here.
    pub fn fighting(&self, entity: u64) -> Option<bool> {
        Some(self.live.get(&spawn_index(entity)?)?.fighting())
    }

    /// The tree mind of mob `entity`, when it runs a tree.
    pub fn tree(&self, entity: u64) -> Option<&TreeMind> {
        self.live.get(&spawn_index(entity)?)?.tree()
    }

    /// What mob `entity` plays, with the names of its action and fragment, when it runs a tree
    /// and plays an action.
    pub fn shown(&self, entity: u64) -> Option<(Shown, &str, &str)> {
        let mind = self.tree(entity)?;
        let shown = mind.shown()?;
        let action = self.ai.cage_action(shown.action)?;
        let action_name = self.ai.name(action.action);
        let fragment = mind
            .stagger_fragment()
            .or_else(|| {
                mind.waypoint_task()
                    .filter(|_| WAYPOINT_TASK_ACTIONS.contains(&action_name))
            })
            .unwrap_or(action.fragment);
        Some((shown, action_name, self.ai.name(fragment)))
    }

    /// Hits on personal mob `entity` do no damage until `until_ms`.
    pub fn absorb(&mut self, entity: u64, until_ms: u64) {
        if let Some(personal) = spawn_index(entity).and_then(|index| self.personal.get_mut(&index))
        {
            personal.absorb_until_ms = until_ms;
        }
    }

    /// Whether hits on mob `entity` do no damage at `now_ms`.
    pub fn absorbing(&self, entity: u64, now_ms: u64) -> bool {
        spawn_index(entity)
            .and_then(|index| self.personal.get(&index))
            .is_some_and(|personal| now_ms < personal.absorb_until_ms)
    }

    /// Personal mob `entity` stands still and does nothing until `until_ms`.
    pub fn freeze(&mut self, entity: u64, until_ms: u64) {
        if let Some(personal) = spawn_index(entity).and_then(|index| self.personal.get_mut(&index))
        {
            personal.frozen_until_ms = until_ms;
        }
    }

    /// When a swing of mob `entity` hits, after the swing starts: its pace's delay, else 0 (a
    /// damage window hits when it comes).
    pub fn hit_delay_ms(&self, entity: u64) -> u64 {
        spawn_index(entity)
            .and_then(|index| self.personal.get(&index)?.pace)
            .map_or(0, |pace| pace.hit_delay_ms)
    }

    /// The attack of mob `entity`, when it has a pace.
    pub fn attack(&self, entity: u64) -> Option<PaceAttack> {
        spawn_index(entity)
            .and_then(|index| self.personal.get(&index)?.pace)
            .map(|pace| pace.attack)
    }

    /// Personal mob `entity` fights in its pace's second phase from now on.
    pub fn enter_phase_two(&mut self, entity: u64) {
        if let Some(personal) = spawn_index(entity).and_then(|index| self.personal.get_mut(&index))
        {
            personal.in_phase_two = true;
        }
    }

    /// The second phase of mob `entity`, while it fights in it.
    pub fn phase_two(&self, entity: u64) -> Option<PhaseTwo> {
        let personal = self.personal.get(&spawn_index(entity)?)?;
        personal.pace?.phase_two.filter(|_| personal.in_phase_two)
    }

    /// The body of mob `entity`, here or a ghost of a level spawn: its pace's, else its
    /// creature's ([`MobBodies`]) at its model's scale, its line turned to its facing, else
    /// [`DEFAULT_MOB_CAPSULE`]. Its centre is [`Self::body_centre`]. The player's
    /// body stops at it, the player's swings and the mob's own swings reach from it. Observed for
    /// the scale: in 1,221 retail ledgers the own player stood inside the circle of the young
    /// alligator's 1 m capsule in 6.5% of the samples near it, and inside the circle of the
    /// capsule at its `CharacterScale` (0.4) in 0.3%, 0.43 m beyond it at p1 (findings
    /// 2026-12-11, mob recheck).
    pub fn capsule(&self, entity: u64) -> Capsule {
        self.capsule_facing(entity, self.facing(entity))
    }

    /// [`Self::capsule`] of mob `entity` facing `yaw` (`None`: Unknown, a ghost of another sim:
    /// its circle only, as its centre is its place, [`Self::centre_facing`]).
    pub fn capsule_facing(&self, entity: u64, yaw: Option<f32>) -> Capsule {
        spawn_index(entity)
            .and_then(|index| self.personal.get(&index)?.pace)
            .map_or_else(
                || {
                    let body = self.bodies.body(self.vitals_of(entity), self.asset(entity));
                    let scale = self.model_scale(entity);
                    let half_line_m = yaw.map_or(UPRIGHT, |yaw| {
                        to_world(yaw, body.half_line_m.map(|metres| metres * scale))
                    });
                    Capsule {
                        radius_m: body.radius_m * scale,
                        half_line_m,
                        ..DEFAULT_MOB_CAPSULE
                    }
                },
                |pace| pace.capsule,
            )
    }

    /// The scale of the model of mob `entity` ([`TreeMind::set_scale`]); [`PLAIN_SCALE`] for a
    /// mob without a tree.
    fn model_scale(&self, entity: u64) -> f32 {
        self.tree(entity).map_or(PLAIN_SCALE, TreeMind::scale)
    }

    /// The hit volumes of mob `entity` in its creature's root space ([`MobBodies`]), with its
    /// facing and its model's scale; `None` without volumes or without a facing (a mob without a
    /// tree, a ghost of another sim).
    pub fn hit_volumes(&self, entity: u64) -> Option<(&[HitVolume], f32, f32)> {
        let volumes = self
            .bodies
            .hit_volumes(self.vitals_of(entity), self.asset(entity));
        if volumes.is_empty() {
            return None;
        }
        Some((volumes, self.facing(entity)?, self.model_scale(entity)))
    }

    /// The middle of the body of mob `entity` at `place` on the ground plane: its creature's
    /// offset at its model's scale, turned by its facing ([`body_centre`]); `place` for a mob
    /// whose facing is Unknown (a ghost of another sim).
    pub fn body_centre(&self, entity: u64, place: Position) -> Position {
        self.centre_facing(entity, place, self.facing(entity))
    }

    /// [`Self::body_centre`] of mob `entity` at `place` facing `yaw` (`None`: Unknown, its
    /// place).
    pub fn centre_facing(&self, entity: u64, place: Position, yaw: Option<f32>) -> Position {
        let Some(yaw) = yaw else {
            return place;
        };
        let scale = self.model_scale(entity);
        let offset_m = self
            .bodies
            .body(self.vitals_of(entity), self.asset(entity))
            .offset_m
            .map(|metres| metres * scale);
        body_centre(place, yaw, offset_m)
    }

    /// How the swing of mob `entity` reaches, when its pace says.
    pub fn reach(&self, entity: u64) -> Option<MobReach> {
        spawn_index(entity)
            .and_then(|index| self.personal.get(&index)?.pace)
            .and_then(|pace| pace.reach)
    }

    /// Mob `entity` lunges up to `max_m` toward `to` in its swing, inside its leash; where it is
    /// then.
    pub fn lunge(&mut self, entity: u64, to: Position, max_m: f32) -> Option<Position> {
        let index = spawn_index(entity)?;
        let (spawn, leash_m) = match self.personal.get(&index) {
            Some(personal) => (position_of(&personal.spawn), personal.leash_m),
            None => {
                let spawn = self.spawn_of(index)?;
                let leash = self.leash_of(spawn, None);
                (position_of(spawn), leash)
            }
        };
        let mob = self.live.get_mut(&index)?;
        mob.position = walk_within(mob.position, to, max_m, spawn, leash_m);
        Some(mob.position)
    }

    /// Mob `entity` lunges as [`Self::lunge`] over `ground`: its feet follow the floor and a wall
    /// or a step too high stops the lunge where it started (live 2026-10-29: Janszoon's charge
    /// up the slope at La Roussette ran half under the ground, the lunge kept his start height).
    pub fn lunge_over(
        &mut self,
        entity: u64,
        to: Position,
        max_m: f32,
        ground: &dyn Ground,
    ) -> Option<Position> {
        let index = spawn_index(entity)?;
        let from = self.live.get(&index)?.position;
        let end = self.lunge(entity, to, max_m)?;
        let landed = floor_line(ground, from, end, None)
            .map_or(from, |on_floor| stand_after_move(ground, on_floor));
        let mob = self.live.get_mut(&index)?;
        mob.position = landed;
        Some(landed)
    }

    /// Mob `entity` goes `metres` straight away from `from` over `ground`: its feet follow the
    /// floor, and a wall or a step too high on the way stops it there (as a lunge's line,
    /// [`floor_line`]). Where it lands; `None` for a mob that is not here or stands on `from`.
    pub fn knock_back(
        &mut self,
        entity: u64,
        from: Position,
        metres: f32,
        ground: &dyn Ground,
    ) -> Option<Position> {
        self.slide(entity, from, metres, ground)
    }

    /// Mob `entity` goes `metres` straight toward `to` over `ground`, as a knockback goes
    /// ([`Self::knock_back`]). Where it lands; `None` for a mob that is not here or stands on
    /// `to`.
    pub fn pull(
        &mut self,
        entity: u64,
        to: Position,
        metres: f32,
        ground: &dyn Ground,
    ) -> Option<Position> {
        self.slide(entity, to, -metres, ground)
    }

    /// Mob `entity` goes `metres` along the line from `from` through it (away from `from`; a
    /// negative distance goes toward it) over `ground`, in steps of [`KNOCKBACK_STEP_M`] on the
    /// floor; a wall or a step too high on the way stops it at the last step.
    fn slide(
        &mut self,
        entity: u64,
        from: Position,
        metres: f32,
        ground: &dyn Ground,
    ) -> Option<Position> {
        let index = spawn_index(entity)?;
        let at = self.live.get(&index)?.position;
        let length = at.horizontal_distance(from);
        if length <= f32::EPSILON || metres == 0.0 {
            return None;
        }
        let way = metres.signum();
        let (east, north) = (
            way * (at.x - from.x) / length,
            way * (at.y - from.y) / length,
        );
        let metres = metres.abs();
        // A slide of a few metres.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a slide of a few metres"
        )]
        let steps = (metres / KNOCKBACK_STEP_M).ceil() as u32;
        let mut landed = None;
        for step in 1..=steps {
            // A few steps.
            #[allow(clippy::cast_precision_loss, reason = "a few steps")]
            let gone = (step as f32 * KNOCKBACK_STEP_M).min(metres);
            let end = Position {
                x: at.x + east * gone,
                y: at.y + north * gone,
                z: at.z,
            };
            let Some(on_floor) = floor_line(ground, at, end, None) else {
                break;
            };
            landed = Some(on_floor);
        }
        let landed = landed.map(|on_floor| stand_after_move(ground, on_floor))?;
        self.live.get_mut(&index)?.position = landed;
        Some(landed)
    }

    /// The combat leash of the slice of `spawn` (shown with `asset`), else the chase distance of
    /// its kind where the data gives none ([`crate::mob_ai::chase_fallback_m`]).
    fn leash_of(&self, spawn: &VitalsSpawn, asset: Option<[u8; ASSET_ID_LEN]>) -> f32 {
        let creature_type = self
            .data
            .mob_type(spawn.vitals_id)
            .and_then(|kind| kind.creature_type.as_deref());
        self.archetype(spawn, asset)
            .and_then(|archetype| self.ai.config_number(archetype, COMBAT_LEASH_KEY))
            // A leash of tens of metres.
            .map_or_else(
                || crate::mob_ai::chase_fallback_m(creature_type),
                |leash| leash as f32,
            )
    }

    /// How far from paced mob `entity` its swing lands on a player: where its gait starts a
    /// swing, plus [`SWING_HIT_MARGIN_M`]; `None` for a mob without a pace.
    pub fn hit_reach_m(&self, entity: u64) -> Option<f32> {
        let pace = self.personal.get(&spawn_index(entity)?)?.pace?;
        Some(pace.gait.swing_start_m + SWING_HIT_MARGIN_M)
    }

    /// The item scale of the hits of mob `entity`: its pace's, else `default_scale`.
    pub fn hit_scale(&self, entity: u64, default_scale: f32) -> f32 {
        spawn_index(entity)
            .and_then(|index| self.personal.get(&index)?.pace)
            .map_or(default_scale, |pace| pace.hit_scale)
    }

    /// The level of mob `entity`, when it lives here.
    pub fn level(&self, entity: u64) -> Option<u32> {
        self.spawn_of(spawn_index(entity)?).map(|spawn| spawn.level)
    }

    /// The `vitals_id` (CRC-32 of the lowercase `VitalsID`) of mob `entity`, when it lives here.
    pub fn vitals_of(&self, entity: u64) -> Option<u32> {
        self.spawn_of(spawn_index(entity)?)
            .map(|spawn| spawn.vitals_id)
    }

    /// The spawn category of mob `entity` (CRC-32 of the lowercase id its spawner names,
    /// `Barbary_Lion_16BS12`); `None` for a spawn with none.
    pub fn category_of(&self, entity: u64) -> Option<u32> {
        self.spawn_of(spawn_index(entity)?)
            .map(|spawn| spawn.category_id)
            .filter(|category| *category != NO_SPAWN_CATEGORY)
    }

    /// The entity mob `entity` chases or hits, when it lives here.
    pub fn target(&self, entity: u64) -> Option<u64> {
        self.live.get(&spawn_index(entity)?)?.target()
    }

    /// The health of mob `entity`, when it lives here.
    pub fn health(&self, entity: u64) -> Option<u32> {
        self.live
            .get(&spawn_index(entity)?)
            .map(|mob| mob.health.current())
    }

    /// Where mob `entity` stands and the point of its spawn, when it lives here.
    pub fn places(&self, entity: u64) -> Option<(Position, Position)> {
        let index = spawn_index(entity)?;
        let at = self.live.get(&index)?.position;
        Some((at, position_of(self.spawn_of(index)?)))
    }

    /// The spawn of mob `index`: a world spawn, a personal, GM or summoned one.
    fn spawn_of(&self, index: u32) -> Option<&VitalsSpawn> {
        self.spawns
            .get(index as usize)
            .or_else(|| self.personal.get(&index).map(|personal| &personal.spawn))
            .or_else(|| self.gm.get(&index))
            .or_else(|| self.summoned.get(&index).map(|summoned| &summoned.spawn))
    }

    /// Mob `owner`'s tree spawned `summon`: its mobs, of the summoner's level, stand at the
    /// summon's place (else the summoner's) on a ring, awake. A slice without a vitals id in the
    /// mob prefab table (no retail card of it) spawns nothing: the client could not show it.
    /// A summoned mob never respawns; it goes with its corpse, or when it is left alone
    /// (Inferred: no retail capture shows what becomes of the adds of a boss that resets).
    fn summon(&mut self, owner: u32, summon: Summon) {
        let Some(vitals_id) = self.ai.summoned_vitals(&summon.asset) else {
            tracing::debug!(
                owner = mob_entity(owner),
                "summon of a slice without a card"
            );
            return;
        };
        let (Some(level), Some(home)) = (
            self.spawn_of(owner).map(|spawn| spawn.level),
            self.live.get(&owner).map(|mob| mob.position),
        ) else {
            return;
        };
        let at = summon.at.unwrap_or(home);
        for (x, y) in ring(at.x, at.y, summon.count) {
            let spawn = VitalsSpawn {
                vitals_id,
                level,
                position: [x, y, at.z],
                ..VitalsSpawn::default()
            };
            let Some(index) = self.free_extra_index() else {
                tracing::warn!(
                    owner = mob_entity(owner),
                    "no free mob index in this sim's block"
                );
                return;
            };
            let Some(mob) = self.make(index, &spawn, Some(summon.asset)) else {
                return;
            };
            self.extra.next = self.extra.after(index);
            self.live.insert(index, mob);
            self.wake_index(index);
            self.summoned.insert(
                index,
                Summoned {
                    spawn,
                    asset: summon.asset,
                },
            );
        }
    }

    /// Removes summoned mob `index` for good.
    fn unsummon(&mut self, index: u32) {
        if self.summoned.remove(&index).is_some() {
            self.live.remove(&index);
            self.awake.remove(&index);
            self.left.push(mob_entity(index));
        }
    }

    /// Spawns the mobs of the spawns that `owns`, and removes the others.
    pub fn set_cells(&mut self, owns: impl Fn(Position) -> bool) -> MobChanges {
        let mut changes = MobChanges::default();
        self.scanned.clear();
        let spawns = Arc::clone(&self.spawns);
        for (index, spawn) in (0_u32..).zip(spawns.iter()) {
            if owns(position_of(spawn)) {
                if !self.owned.insert(index) {
                    continue;
                }
                if self.in_area_group(spawn) {
                    continue;
                }
                match self.make_world(index, spawn) {
                    Some(mob) => {
                        // A patrolling mob walks away from its spawn, where the wake scan looks:
                        // it stays awake.
                        self.live.insert(index, mob);
                        if self.patrols(index) {
                            self.wake_index(index);
                        }
                        changes.spawned += 1;
                    }
                    None => changes.unspawned += 1,
                }
            } else if self.owned.remove(&index) {
                self.awake.remove(&index);
                if self.live.remove(&index).is_some() {
                    changes.removed += 1;
                    self.left.push(mob_entity(index));
                }
            }
        }
        // The buckets hold every mob a player's wake radius can reach: a mob stays within its
        // slice's leash of its spawn.
        let leash_m = self
            .live
            .keys()
            .filter_map(|index| self.spawn_of(*index))
            .map(|spawn| self.leash_of(spawn, None))
            .fold(0.0_f32, f32::max);
        self.spawn_grid = SpatialGrid::new(self.wake_radius_m + leash_m).map(|mut grid| {
            for index in self.live.keys() {
                if let Some(spawn) = self.spawn_of(*index) {
                    grid.insert(*index, position_of(spawn));
                }
            }
            grid
        });
        changes
    }

    /// Takes each owned spawn's mob out while `holds` (the spawn, whether its mob is in the
    /// world) says no, and brings it back as a new spawn when it says yes: the spawns that exist
    /// only at some times of day ([`crate::world::day_night::TimedPlaces`]). Observed (ledger
    /// `Playthrough_Part_18`, night at 2,040,836 ms): the mobs of day-only spawners sent their
    /// last groups 15 to 284 ms before the night's `SyncDayPhase`, and the mobs of night-only
    /// spawners came 18 and 35 ms after it.
    pub fn hold_time_of_day(&mut self, holds: impl Fn(&VitalsSpawn, bool) -> bool) {
        let spawns = Arc::clone(&self.spawns);
        for index in self.owned.iter().copied().collect::<Vec<u32>>() {
            let Some(spawn) = spawns.get(index as usize) else {
                continue;
            };
            let live = self.live.contains_key(&index);
            let [x, y, _] = spawn.position;
            if live && !holds(spawn, true) {
                // live 2026-12-13: a night haven boss left at dawn with no line
                tracing::info!(
                    mob = mob_entity(index),
                    vitals = spawn.vitals_id,
                    level = spawn.level,
                    x,
                    y,
                    "time of day spawn left"
                );
                self.live.remove(&index);
                self.awake.remove(&index);
                self.left.push(mob_entity(index));
            } else if !live
                && holds(spawn, false)
                && !self.in_area_group(spawn)
                && let Some(mob) = self.make_world(index, spawn)
            {
                let at = position_of(spawn);
                if let Some(grid) = &mut self.spawn_grid
                    && !grid.near(at).any(|(near, _)| near == index)
                {
                    grid.insert(index, at);
                }
                tracing::info!(
                    mob = mob_entity(index),
                    vitals = spawn.vitals_id,
                    level = spawn.level,
                    x,
                    y,
                    "time of day spawn came"
                );
                self.live.insert(index, mob);
                self.respawned.push(mob_entity(index));
            }
        }
    }

    /// Whether the spawn `index` has a design patrol route: a path drawn in a design file, which
    /// may lead far from the spawn. A spawner's waypoints (a route with tasks) stay by the spawn
    /// (Observed: within 7 m on the beach graze and patrol spawners), inside the reach of the
    /// wake scan at the spawn, so such a mob sleeps as the others do.
    fn patrols(&self, index: u32) -> bool {
        self.overrides
            .get(index as usize)
            .and_then(Option::as_ref)
            .and_then(|overrides| overrides.route.as_ref())
            .is_some_and(|route| route.tasks.is_empty())
    }

    /// One tick at `now_ms` with the living players and player ghosts near this sim's mobs, on
    /// up to `threads` threads. Returns the hits the mobs make.
    pub fn tick(
        &mut self,
        players: &[Seen],
        now_ms: u64,
        ground: &(dyn Ground + Sync),
        threads: usize,
    ) -> Vec<MobAttackIntent> {
        let wake_m = self.wake_radius_m;
        let Some(mut player_grid) = SpatialGrid::new(wake_m) else {
            return Vec::new();
        };
        for player in players {
            player_grid.insert(player.entity, player.position);
        }
        let mut clock = PartClock::new();
        self.respawn_due(now_ms);
        clock.mob(MobPart::Respawn);
        self.wake_near(players);
        crate::tail_trace::awake(self.awake.len());
        clock.mob(MobPart::Wake);
        self.take_path_answers();
        clock.mob(MobPart::Answers);
        let tagged = self.tagged_mobs();
        let mut chasers: Vec<u32> = Vec::new();
        let steps: Vec<Step> = {
            let mut trees: Vec<(u32, &mut Mob)> = Vec::new();
            for (index, mob) in self.live.awake_mut() {
                if !mob.awake || mob.dead_since_ms.is_some() || mob.health.is_dead() {
                    continue;
                }
                // A stunned paced mob waits as a frozen one (a tree mob's own step holds it,
                // [`TreeMind::step`]).
                let stunned = matches!(mob.mind, Mind::Chase(_))
                    && self
                        .held
                        .get(&mob_entity(*index))
                        .is_some_and(|held| !held.control.may_fight());
                if stunned
                    || self
                        .personal
                        .get(index)
                        .is_some_and(|personal| now_ms < personal.frozen_until_ms)
                {
                    if let Mind::Chase(brain) = &mut mob.mind {
                        // A frozen mob's step clock waits with it (live 2026-09-14: each sailor
                        // jumped 5.5 m in one state after its alert, a second of run at once).
                        brain.stood_until(now_ms);
                    }
                    continue;
                }
                match mob.mind {
                    Mind::Tree(_) | Mind::Still => trees.push((*index, mob)),
                    Mind::Chase(_) => chasers.push(*index),
                }
            }
            self.brain_runs += u64::try_from(chasers.len()).unwrap_or(u64::MAX);
            let view = TickView {
                ai: &self.ai,
                players: &player_grid,
                personal: &self.personal,
                ground,
                wake_m,
                now_ms,
                tagged: &tagged,
                held: &self.held,
                paths: self.paths.as_ref(),
            };
            let threads = threads.min(trees.len() / MIN_MOBS_PER_THREAD).max(1);
            clock.mob(MobPart::Select);
            crate::tick_pool::map_parts(&mut trees, threads, JoinSite::Think, |part| {
                part.iter_mut()
                    .map(|(index, mob)| view.think(*index, mob))
                    .collect::<Vec<Step>>()
            })
            .into_iter()
            .flatten()
            .collect()
        };
        clock.mob(MobPart::Think);
        let mut intents = Vec::new();
        let mut acquired = Vec::new();
        for step in steps {
            self.brain_runs += u64::from(step.ticked);
            for event in step.encounter_events {
                let name = self.ai.name(event).to_owned();
                self.encounter_events.push((mob_entity(step.index), name));
            }
            for summon in step.summons {
                self.summon(step.index, summon);
            }
            let mob = mob_entity(step.index);
            self.triggers
                .extend(step.triggers.into_iter().map(|trigger| (mob, trigger)));
            for (target, trigger) in step.remote_triggers {
                self.trigger_remote(target, trigger);
            }
            for fact in step.remote_facts {
                if let Some(mind) = self.tree_mut(fact.mob) {
                    mind.set_remote_fact(&fact);
                }
            }
            for (target, order) in step.orders {
                if let Some(mind) = self.tree_mut(target) {
                    mind.assign_order(order);
                }
            }
            for (effect, on) in step.status_changes {
                let effect = self.ai.name(effect).to_owned();
                self.status_changes.push((mob, effect, on));
            }
            self.casts
                .extend(step.casts.into_iter().map(|cast| (mob, cast)));
            intents.extend(step.hits);
            if let Some(target) = step.acquired {
                acquired.push((step.index, target));
            }
            if step.sleeps {
                self.sleep_if_alone(step.index, now_ms);
            }
        }
        clock.mob(MobPart::Apply);
        self.share_aggro(&acquired, now_ms);
        clock.mob(MobPart::Aggro);
        for index in chasers {
            intents.extend(self.chase(index, &player_grid, wake_m, now_ms, ground));
        }
        clock.mob(MobPart::Chase);
        intents
    }

    /// The awake living tree mobs whose trees gave them networked tags.
    fn tagged_mobs(&self) -> Vec<TaggedMob> {
        self.awake
            .iter()
            .filter_map(|index| {
                let mob = self.live.get(index)?;
                let mind = mob.tree().filter(|mind| !mind.nw_tags().is_empty())?;
                (mob.dead_since_ms.is_none() && !mob.health.is_dead()).then(|| TaggedMob {
                    entity: mob_entity(*index),
                    position: mob.position,
                    tags: mind.nw_tags().to_vec(),
                })
            })
            .collect()
    }

    /// The tree of living mob `entity`.
    pub fn tree_mut(&mut self, entity: u64) -> Option<&mut TreeMind> {
        let mob = self.live.get_mut(&spawn_index(entity)?)?;
        if mob.dead_since_ms.is_some() || mob.health.is_dead() {
            return None;
        }
        match &mut mob.mind {
            Mind::Tree(mind) => Some(mind),
            Mind::Chase(_) | Mind::Still => None,
        }
    }

    /// Another mob's tree runs the slice triggers named `trigger` on mob `target`
    /// (`TriggerRemoteEntity`): each goes to the clients that show `target` as a 3135.
    fn trigger_remote(&mut self, target: u64, trigger: NameId) {
        let name = self.ai.name(trigger);
        let found: Vec<SliceTriggerRef> = self
            .live
            .get(&spawn_index(target).unwrap_or(u32::MAX))
            .and_then(Mob::tree)
            .and_then(|mind| self.ai.arch(mind.archetype()))
            .map(|arch| {
                arch.triggers_named(name, |id| self.ai.name(id))
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        if found.is_empty() {
            tracing::debug!(
                target,
                trigger = name,
                "remote trigger of no slice component"
            );
        }
        self.triggers
            .extend(found.into_iter().map(|trigger| (target, trigger)));
    }

    /// The status effects the sim holds on each mob, for the mobs' next tick.
    pub fn set_held_effects(&mut self, held: FxHashMap<u64, HeldEffects>) {
        self.held = held;
    }

    /// The status effects the mobs' trees put on them (`true`) or took off since the last call:
    /// (mob, effect id, put on).
    pub fn take_status_changes(&mut self) -> Vec<(u64, String, bool)> {
        std::mem::take(&mut self.status_changes)
    }

    /// The spells the mobs' `CAGE-CastSpell` clips cast since the last call: (mob, cast).
    pub fn take_casts(&mut self) -> Vec<(u64, SpellCast)> {
        std::mem::take(&mut self.casts)
    }

    /// Respawns the dead world and GM mobs whose respawn time came; on a sim whose world mobs do
    /// not respawn ([`CombatSettings::world_mobs_respawn`]) the GM mobs only.
    fn respawn_due(&mut self, now_ms: u64) {
        let due: Vec<u32> = self
            .live
            .iter()
            .filter(|(index, mob)| {
                !self.personal.contains_key(index)
                    && !self.summoned.contains_key(index)
                    && (self.world_mobs_respawn || self.gm.contains_key(index))
                    && mob.dead_since_ms.is_some_and(|since| {
                        now_ms.saturating_sub(since) >= self.respawn_ms_of(**index)
                    })
            })
            .map(|(index, _)| *index)
            .collect();
        for index in due {
            let Some(spawn) = self.spawn_of(index).cloned() else {
                continue;
            };
            if let Some(mut mob) = self.make_world(index, &spawn) {
                mob.awake = self.awake.contains(&index);
                self.live.insert(index, mob);
                self.respawned.push(mob_entity(index));
            }
        }
    }

    /// The respawn time of spawn `index`: its design override's, else its structure spawner's
    /// ([`Mobs::set_structure_boxes`]), else the sim's.
    fn respawn_ms_of(&self, index: u32) -> u64 {
        self.overrides
            .get(index as usize)
            .and_then(Option::as_ref)
            .and_then(|overrides| overrides.respawn_ms)
            .or_else(|| self.structures.get(&index)?.respawn_ms)
            .unwrap_or(self.respawn_ms)
    }

    /// Wakes the mobs near the players that moved far enough since their last scan.
    fn wake_near(&mut self, players: &[Seen]) {
        let wake_m = self.wake_radius_m;
        let mut scanned = HashMap::with_capacity(players.len());
        for player in players {
            if let Some(last) = self
                .scanned
                .get(&player.entity)
                .filter(|last| last.horizontal_distance(player.position) < WAKE_RESCAN_M)
            {
                scanned.insert(player.entity, *last);
                continue;
            }
            scanned.insert(player.entity, player.position);
            self.wake_scans += 1;
            // The grid holds the world spawns; a GM mob stands at any point, outside the grid.
            let by_spawn = self
                .spawn_grid
                .iter()
                .flat_map(|grid| grid.near(player.position))
                .map(|(index, _)| index);
            for index in by_spawn.chain(self.gm.keys().copied()) {
                if let Some(mob) = self
                    .live
                    .get_mut(&index)
                    .filter(|mob| mob.position.horizontal_distance(player.position) <= wake_m)
                {
                    mob.awake = true;
                    self.awake.insert(index);
                }
            }
        }
        self.scanned = scanned;
    }

    /// Mob `index`, alone this tick (no player near, no target), falls asleep after the sleep
    /// time since a player was last near it; personal and patrolling mobs and GM mobs with
    /// design overrides of their own never sleep, and a living mob stays awake while it is more
    /// than [`AWAY_FROM_HOME_M`] from its spawn, so its tree walks it home; one that is still
    /// away after [`STRANDED_MS`] is made anew at its spawn, asleep. A mob still in its reset at
    /// its sleep time is made anew at its spawn, asleep: a sleep in the reset would keep it
    /// untouchable when a player comes back (patrol sweep 2026-12-11, walk map on: 320 of 21,764
    /// mobs asleep in their reset within 10 m of home). Inferred: the end of a reset is the mob
    /// at home with full health, so the new mob is what the reset would end in.
    fn sleep_if_alone(&mut self, index: u32, now_ms: u64) {
        if self.personal.contains_key(&index)
            || self.gm_ai.contains_key(&index)
            || self.patrols(index)
        {
            return;
        }
        let away = self.live.get(&index).is_some_and(|mob| {
            mob.dead_since_ms.is_none()
                && self.spawn_of(index).is_some_and(|spawn| {
                    mob.position.horizontal_distance(position_of(spawn)) > AWAY_FROM_HOME_M
                })
        });
        if away {
            self.home_if_stranded(index, now_ms);
            return;
        }
        let Some(mob) = self.live.get(&index) else {
            return;
        };
        if now_ms.saturating_sub(mob.near_ms) < self.sleep_after_ms {
            return;
        }
        if mob.returning(&self.ai) {
            self.make_anew_at_home(index);
            return;
        }
        if let Some(mob) = self.live.get_mut(&index) {
            mob.awake = false;
            self.awake.remove(&index);
            self.slept.push(mob_entity(index));
            self.unsummon(index);
        }
    }

    /// Mob `index`, away from its spawn with no player near since [`STRANDED_MS`], is made anew
    /// at its spawn and sleeps: it found no way home.
    fn home_if_stranded(&mut self, index: u32, now_ms: u64) {
        let stranded = self
            .live
            .get(&index)
            .is_some_and(|mob| now_ms.saturating_sub(mob.near_ms) >= STRANDED_MS);
        if stranded {
            self.make_anew_at_home(index);
        }
    }

    /// Makes mob `index` anew at its spawn, asleep.
    fn make_anew_at_home(&mut self, index: u32) {
        let Some(spawn) = self.spawn_of(index).cloned() else {
            return;
        };
        // The same mob comes home: it keeps its look.
        let look = self.asset(mob_entity(index));
        if let Some(mob) = self.make(index, &spawn, look) {
            tracing::debug!(mob = mob_entity(index), "mob made anew at its spawn");
            self.live.insert(index, mob);
            self.awake.remove(&index);
            self.respawned.push(mob_entity(index));
            self.unsummon(index);
        }
    }

    /// The mobs that took a target this tick share it with the mobs of their slice's group aggro
    /// (the slice's `m_groupAggroDistance` and `m_groupAggroShareCap`: the boar's 20 m and 5;
    /// Inferred: awake tree mobs without a target within that distance take the same target, up
    /// to the cap).
    fn share_aggro(&mut self, acquired: &[(u32, u64)], now_ms: u64) {
        if acquired.is_empty() {
            return;
        }
        let stale = self
            .aggro_grid
            .as_ref()
            .is_none_or(|(made_ms, _)| now_ms.saturating_sub(*made_ms) >= AGGRO_GRID_MS);
        if stale {
            let reach_m = self
                .ai
                .data()
                .archetypes
                .iter()
                .filter_map(|arch| arch.group_aggro_distance)
                .fold(0.0_f32, f32::max)
                + AGGRO_GRID_DRIFT_M;
            self.aggro_grid = SpatialGrid::new(reach_m).map(|mut grid| {
                for index in &self.awake {
                    if let Some(mob) = self.live.get(index) {
                        grid.insert(*index, mob.position);
                    }
                }
                (now_ms, grid)
            });
        }
        let Some((_, grid)) = &self.aggro_grid else {
            return;
        };
        for &(index, target) in acquired {
            let Some((at, distance_m, cap)) = self.live.get(&index).and_then(|mob| {
                let arch = self.ai.arch(mob.tree()?.archetype())?;
                Some((
                    mob.position,
                    arch.group_aggro_distance?,
                    arch.group_aggro_cap?,
                ))
            }) else {
                continue;
            };
            let mut near: Vec<(u32, f32)> = grid
                .near(at)
                .filter(|(other, _)| *other != index)
                .filter_map(|(other, _)| {
                    let mob = self.live.get(&other).filter(|mob| mob.awake)?;
                    let distance = mob.position.horizontal_distance(at);
                    (distance <= distance_m).then_some((other, distance))
                })
                .collect();
            // The nearest first.
            near.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
            let mut shared = 0;
            for (other, _) in near {
                if shared >= cap {
                    break;
                }
                if let Some(Mob {
                    mind: Mind::Tree(mind),
                    ..
                }) = self.live.get_mut(&other)
                    && mind.target().is_none()
                {
                    mind.share_target(target);
                    shared += 1;
                }
            }
        }
    }

    /// One step of the paced mob `index` over `ground`: its swings.
    fn chase(
        &mut self,
        index: u32,
        players: &SpatialGrid<u64>,
        wake_m: f32,
        now_ms: u64,
        ground: &dyn Ground,
    ) -> Option<MobAttackIntent> {
        let personal = self.personal.get(&index)?;
        let pace = personal.pace?;
        let settings = ChaseSettings {
            leash_radius_m: personal.leash_m,
            attack_interval_ms: personal.swing_gap_ms,
            run_speed_mps: pace.speed_mps,
            gait: pace.gait,
        };
        let mob = self.live.get_mut(&index)?;
        mob.land(ground);
        let at = mob.position;
        let seen: Vec<Seen> = players
            .near(at)
            .filter(|(_, position)| position.horizontal_distance(at) <= wake_m)
            .filter(|(entity, _)| !personal.held && personal.owner == *entity)
            .map(|(entity, position)| Seen { entity, position })
            .collect();
        let Mind::Chase(brain) = &mut mob.mind else {
            return None;
        };
        match brain.step(at, &seen, now_ms, &settings) {
            // A paced mob's feet follow the level's floor, as a tree mob's: the tutorial's decks
            // and ruins are in the level collision. Kept at its spawn floor's height, the second
            // legionnaire walked inside the courtyard's hill and Thorpe stood 0.27 m into his
            // arena's floor (live 2026-11-17; the deck under the player measured 89.39 here and
            // 89.39 in its own place).
            BrainAction::MoveTo(to) => {
                mob.position = Position {
                    z: height_after_move(ground, Position { z: at.z, ..to }),
                    ..to
                };
            }
            BrainAction::Home => {
                mob.position = position_of(&personal.spawn);
                mob.health.refill();
            }
            BrainAction::None => {}
            BrainAction::Attack(target) => {
                let target_at = seen
                    .iter()
                    .find(|player| player.entity == target)
                    .map_or(at, |player| player.position);
                let in_phase_two = personal.in_phase_two;
                let moves = pace
                    .phase_two
                    .filter(|_| in_phase_two)
                    .map_or(pace.moves, |phase| phase.moves);
                let mob_move = pick(moves, &mut self.dice);
                let (shortest, longest) = pace.swing_gap_ms;
                let spread = u32::try_from(longest.saturating_sub(shortest)).unwrap_or(u32::MAX);
                let length_ms = mob_move.map_or(0, |picked: MobMove| picked.length_ms);
                let gap =
                    length_ms + shortest + u64::from(self.dice.below(spread.saturating_add(1)));
                if let Some(personal) = self.personal.get_mut(&index) {
                    personal.swing_gap_ms = gap;
                }
                return Some(MobAttackIntent {
                    mob: mob_entity(index),
                    target,
                    target_at,
                    mob_move,
                    strike: None,
                });
            }
        }
        None
    }

    /// `attacker` at `from` hit mob `entity` with `threat` at `now_ms`: whether the hit counts
    /// (a mob in a leash reset or dead takes none). It wakes.
    pub fn hurt(
        &mut self,
        entity: u64,
        attacker: u64,
        from: Position,
        threat: u64,
        now_ms: u64,
    ) -> bool {
        let Some(index) = spawn_index(entity) else {
            return false;
        };
        let ai = Arc::clone(&self.ai);
        let Some(mob) = self.live.get_mut(&index) else {
            return false;
        };
        if mob.dead_since_ms.is_some()
            || mob.health.is_dead()
            || self.invulnerable.contains_key(&index)
        {
            return false;
        }
        let counts = match &mut mob.mind {
            Mind::Tree(mind) => mind.hurt(&ai, attacker, from, threat),
            Mind::Chase(brain) => brain.hurt(attacker, threat, now_ms),
            Mind::Still => true,
        };
        if counts {
            mob.awake = true;
            self.awake.insert(index);
        }
        counts
    }

    /// The dead world and GM mobs whose corpse is still shown, with when they died.
    pub fn corpses(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.live.iter().filter_map(|(index, mob)| {
            let died_ms = mob.dead_since_ms.filter(|_| !mob.buried)?;
            (!self.personal.contains_key(index)).then(|| (mob_entity(*index), died_ms))
        })
    }

    /// The server ms when mob `entity` died, while it is dead.
    pub fn died_ms(&self, entity: u64) -> Option<u64> {
        self.live
            .get(&spawn_index(entity)?)
            .and_then(|mob| mob.dead_since_ms)
    }

    /// The corpse of dead mob `entity` goes: it is not shown again until its respawn.
    pub fn bury(&mut self, entity: u64) {
        let Some(index) = spawn_index(entity) else {
            return;
        };
        if let Some(mob) = self
            .live
            .get_mut(&index)
            .filter(|mob| mob.dead_since_ms.is_some())
        {
            mob.buried = true;
            self.unsummon(index);
        }
    }

    /// Mob `entity` died at `now_ms`: it waits for its respawn (a personal mob waits for its
    /// encounter to remove it).
    pub fn died(&mut self, entity: u64, now_ms: u64) {
        let Some(index) = spawn_index(entity) else {
            return;
        };
        let ai = Arc::clone(&self.ai);
        if let Some(mob) = self.live.get_mut(&index) {
            mob.dead_since_ms = Some(now_ms);
            let at = mob.position;
            match &mut mob.mind {
                Mind::Tree(mind) => mind.died(&ai, at, now_ms),
                Mind::Chase(brain) => brain.died(),
                Mind::Still => {}
            }
        }
    }

    /// Whether mob `entity` has its block up (its tree's mind, as of its last step).
    pub fn blocking(&self, entity: u64) -> bool {
        self.tree(entity).is_some_and(TreeMind::blocking)
    }

    /// The guard of mob `entity`, when it can block.
    pub fn guard(&self, entity: u64) -> Option<MobGuard> {
        self.tree(entity).and_then(TreeMind::guard)
    }

    /// The guard stamina mob `entity` has now, when it can block ([`TreeMind::guard_stamina`]).
    pub fn guard_stamina(&self, entity: u64) -> Option<f32> {
        self.tree(entity).and_then(TreeMind::guard_stamina)
    }

    /// Where mob `entity` faces (its tree's yaw: forward is `(-sin, cos)`).
    pub fn facing(&self, entity: u64) -> Option<f32> {
        self.tree(entity).map(TreeMind::yaw)
    }

    /// Mob `entity` can block with guard `guard` (a test's mob of a type without one).
    #[cfg(test)]
    pub fn set_guard(&mut self, entity: u64, guard: MobGuard) {
        if let Some(mob) = spawn_index(entity).and_then(|index| self.live.get_mut(&index))
            && let Mind::Tree(mind) = &mut mob.mind
        {
            mind.set_guard(guard);
        }
    }

    /// A blocked hit takes `loss` stamina from mob `entity` at `now_ms`
    /// ([`TreeMind::guard_hit`]).
    pub fn guard_hit(&mut self, entity: u64, loss: f32, now_ms: u64) -> Option<GuardHit> {
        let ai = Arc::clone(&self.ai);
        let mob = spawn_index(entity).and_then(|index| self.live.get_mut(&index))?;
        let Mind::Tree(mind) = &mut mob.mind else {
            return None;
        };
        mind.guard_hit(&ai, mob.position, now_ms, loss)
    }

    /// An unblocked hit of stagger `stagger` from `from` (the attacker's position, when known)
    /// lands on mob `entity` at `now_ms`, with the status effects the sim holds on it
    /// ([`TreeMind::grit_hit`]).
    pub fn grit_hit(
        &mut self,
        entity: u64,
        stagger: f32,
        from: Option<Position>,
        now_ms: u64,
    ) -> Option<GritHit> {
        let ai = Arc::clone(&self.ai);
        let held = self.held.get(&entity);
        let mob = spawn_index(entity).and_then(|index| self.live.get_mut(&index))?;
        let Mind::Tree(mind) = &mut mob.mind else {
            return None;
        };
        mind.grit_hit(&ai, (mob.position, from), now_ms, stagger, held)
    }

    /// A hit reaction of `length_ms` of mob `entity` starts at `now_ms`.
    pub fn react(&mut self, entity: u64, now_ms: u64, length_ms: u64) {
        let ai = Arc::clone(&self.ai);
        if let Some(mob) = spawn_index(entity).and_then(|index| self.live.get_mut(&index))
            && let Mind::Tree(mind) = &mut mob.mind
        {
            mind.react(&ai, mob.position, now_ms, length_ms);
        }
    }

    /// Mob `entity` takes `target` as its target when it has none (the tutorial's scripted
    /// pick: retail Thorpe fought the player from his spawn, 26.5 m away).
    pub fn provoke(&mut self, entity: u64, target: u64, now_ms: u64) {
        let ai = Arc::clone(&self.ai);
        if let Some(mob) = spawn_index(entity).and_then(|index| self.live.get_mut(&index)) {
            let at = mob.position;
            match &mut mob.mind {
                Mind::Tree(mind) => {
                    mind.hurt(&ai, target, at, 0);
                }
                Mind::Chase(brain) => {
                    brain.hurt(target, 0, now_ms);
                }
                Mind::Still => {}
            }
        }
    }

    /// Every mob forgets `player` (it left, died or handed off).
    pub fn forget(&mut self, player: u64) {
        for index in &self.awake {
            if let Some(mob) = self.live.get_mut(index) {
                match &mut mob.mind {
                    Mind::Tree(mind) => mind.forget(player),
                    Mind::Chase(brain) => brain.forget(player),
                    Mind::Still => {}
                }
            }
        }
    }

    /// Every awake mob: entity number, position and state (M6-A spec section 6.3, M6-B spec
    /// section 5); the ghosts for other sims and the mobs of the bundles both come from here.
    pub fn awake_states(&self) -> impl Iterator<Item = (u64, Position, MobGhost)> + '_ {
        self.awake.iter().filter_map(|index| {
            let mob = self.live.get(index).filter(|mob| !mob.buried)?;
            let spawn = self.spawn_of(*index)?;
            Some((
                mob_entity(*index),
                mob.position,
                MobGhost {
                    health: mob.health.current(),
                    max_health: mob.health.max(),
                    returning: mob.returning(&self.ai),
                    vitals_id: spawn.vitals_id,
                    category_id: spawn.category_id,
                    level: spawn.level,
                    asset: self.asset(mob_entity(*index)),
                },
            ))
        })
    }

    /// The living mobs of [`Self::awake_states`] near `at`, by entity number with their place,
    /// in its order: every one within [`NEAR_REACH_M`] of `at` on the map, and some farther ones.
    /// It reads the place grid, not every awake mob.
    pub fn living_awake_near(&mut self, at: Position) -> Vec<(u64, Position)> {
        let awake = &self.awake;
        let mut near: Vec<u32> = self
            .live
            .near(at)
            .filter(|index| awake.contains(index))
            .collect();
        // The order of `awake_states`: by spawn index.
        near.sort_unstable();
        near.into_iter()
            .filter_map(|index| {
                let mob = self.live.get(&index).filter(|mob| !mob.buried)?;
                self.spawn_of(index)?;
                (mob.health.current() > 0).then_some((mob_entity(index), mob.position))
            })
            .collect()
    }

    /// The mob with entity number `entity`.
    pub fn get_mut(&mut self, entity: u64) -> Option<&mut Mob> {
        self.live.get_mut(&spawn_index(entity)?)
    }

    /// The mob with entity number `entity`.
    pub fn get(&self, entity: u64) -> Option<&Mob> {
        self.live.get(&spawn_index(entity)?)
    }

    /// Marks the mob `entity` awake (a hit woke it).
    pub fn wake(&mut self, entity: u64) {
        if let Some(index) = spawn_index(entity) {
            self.wake_index(index);
        }
    }

    /// Mob `index` thinks from now on, when it lives.
    fn wake_index(&mut self, index: u32) {
        if let Some(mob) = self.live.get_mut(&index) {
            mob.awake = true;
            self.awake.insert(index);
        }
    }

    /// Live mobs.
    pub fn len(&self) -> usize {
        self.live.len()
    }

    /// Whether this sim has no mob.
    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    /// The admin snapshot: every awake mob, and mobs by state (admin tools spec section 5), in
    /// one walk over the awake mobs.
    pub fn snapshot(&self) -> (Vec<SnapMob>, [u32; MOB_STATES]) {
        let mut counts = self.asleep_counts();
        let mobs = self
            .awake_mobs()
            .map(|(index, mob)| {
                let state = mob.state(&self.ai);
                tally(&mut counts, state);
                SnapMob {
                    entity: mob_entity(index),
                    x: mob.position.x,
                    y: mob.position.y,
                    z: mob.position.z,
                    state: state_index(state),
                    health: mob.health.current(),
                    max_health: mob.health.max(),
                    target_entity: mob.target(),
                }
            })
            .collect();
        let counts = counts.map(|(_, count)| u32::try_from(count).unwrap_or(u32::MAX));
        (mobs, counts)
    }

    /// Mobs by state, in one walk over the awake mobs.
    pub fn counts(&self) -> [(MobState, usize); MobState::ALL.len()] {
        let mut counts = self.asleep_counts();
        for (_, mob) in self.awake_mobs() {
            tally(&mut counts, mob.state(&self.ai));
        }
        counts
    }

    /// Every state at 0 but the asleep mobs: every live mob that is not awake.
    fn asleep_counts(&self) -> [(MobState, usize); MobState::ALL.len()] {
        let asleep = self.live.len() - self.awake.len();
        MobState::ALL.map(|state| (state, if state == MobState::Asleep { asleep } else { 0 }))
    }

    fn awake_mobs(&self) -> impl Iterator<Item = (u32, &Mob)> + '_ {
        self.awake
            .iter()
            .filter_map(|index| self.live.get(index).map(|mob| (*index, mob)))
    }

    /// Tree runs and paced steps since the start.
    pub const fn brain_runs(&self) -> u64 {
        self.brain_runs
    }

    /// Wake scans of players since the start.
    pub const fn wake_scans(&self) -> u64 {
        self.wake_scans
    }
}

/// Counts one awake mob in `state`; asleep mobs are counted as the mobs that are not awake.
fn tally(counts: &mut [(MobState, usize); MobState::ALL.len()], state: MobState) {
    if state == MobState::Asleep {
        return;
    }
    if let Some((_, count)) = counts.iter_mut().find(|(each, _)| *each == state) {
        *count += 1;
    }
}

/// The position of `state` in [`MobState::ALL`].
fn state_index(state: MobState) -> u8 {
    MobState::ALL
        .iter()
        .position(|each| *each == state)
        .and_then(|index| u8::try_from(index).ok())
        .unwrap_or(u8::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use nw_content::status_effects::Control;
    use nw_formats::objectstream::lowercase_crc32;
    use nw_sim_core::{Ground, MobState};
    use nw_world::WorldFile;
    use nw_world::records::{AiBehaviour, AiProfile, SpawnAi as DesignSpawn};

    use super::*;
    use crate::combat::test_support::{TEST_LEVEL, TEST_MOB};
    use crate::combat::tests::test_combat;
    use crate::mob_ai::test_support::{
        TEST_ATTACK_S, TEST_COOLDOWN_S, TEST_GROUP_AGGRO_M, TEST_HIT_S, TEST_LEASH_M, TEST_MOB_ROW,
        TEST_MOB_TABLE, TEST_REACH_M, TEST_SIGHT_M,
    };
    use crate::mob_ai::{SliceVitals, resolve_ai};

    pub(super) const HEIGHT: f32 = 37.5;
    pub(super) const PLAYER: u64 = 3;
    pub(super) const TICK_MS: u64 = 33;
    const FAR_M: f32 = 5000.0;
    const MS_PER_S: f32 = 1000.0;
    pub(super) const SPAWN_X: f32 = 100.0;
    pub(super) const ROW_Y: f32 = 1000.0;
    /// The test archetype's run: `RunToTarget` at most 7 m/s (the boar's numbers).
    const RUN_MAX_MPS: f32 = 7.0;
    const NEAR_ZERO_M: f32 = 0.05;

    pub(super) struct Flat;

    impl Ground for Flat {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(HEIGHT)
        }
    }

    pub(super) fn spawn_at(x: f32, id: &str, level: u32) -> VitalsSpawn {
        VitalsSpawn {
            vitals_id: lowercase_crc32(id),
            level,
            position: [x, ROW_Y, HEIGHT],
            ..VitalsSpawn::default()
        }
    }

    fn mobs(spawns: Vec<VitalsSpawn>) -> Mobs {
        Mobs::new(spawns.into(), &test_combat())
    }

    pub(super) fn player_at(x: f32) -> Seen {
        Seen {
            entity: PLAYER,
            position: Position {
                x,
                y: ROW_Y,
                z: HEIGHT,
            },
        }
    }

    pub(super) fn every(_: Position) -> bool {
        true
    }

    fn tick(mobs: &mut Mobs, players: &[Seen], now: u64) -> Vec<MobAttackIntent> {
        mobs.tick(players, now, &Flat, 1)
    }

    fn ms(seconds: f32) -> u64 {
        (seconds * MS_PER_S).round() as u64
    }

    pub(super) fn at(mobs: &Mobs, index: u32) -> Position {
        mobs.get(mob_entity(index)).expect("mob").position
    }

    /// Ticks from `from` to `to` with `players`; the hits.
    fn run(mobs: &mut Mobs, players: &[Seen], from: u64, to: u64) -> Vec<(u64, MobAttackIntent)> {
        let mut hits = Vec::new();
        for now in (from..=to).step_by(TICK_MS as usize) {
            hits.extend(tick(mobs, players, now).into_iter().map(|hit| (now, hit)));
        }
        hits
    }

    /// Mobs of `spawns` whose spawns have the design profiles `profiles` (by spawn, in order).
    fn designed(spawns: Vec<VitalsSpawn>, profiles: Vec<Option<AiProfile>>) -> Mobs {
        let world = WorldFile {
            ai_profiles: profiles
                .iter()
                .enumerate()
                .filter_map(|(index, profile)| Some((index.to_string(), profile.clone()?)))
                .collect::<BTreeMap<_, _>>(),
            vitals_ai: profiles
                .iter()
                .enumerate()
                .map(|(index, profile)| DesignSpawn {
                    profile: profile.as_ref().map(|_| index.to_string()),
                    path: None,
                })
                .collect(),
            ..WorldFile::default()
        };
        let mut mobs = mobs(spawns);
        mobs.set_ai(resolve_ai(&world, mobs.ai()));
        mobs.set_cells(every);
        mobs
    }

    #[test]
    fn only_a_design_route_keeps_its_mob_awake() {
        use crate::mob_ai::{Route, RouteTask, SpawnAi};
        let routed = |tasks| {
            Some(SpawnAi {
                route: Some(Arc::new(Route {
                    points: vec![position_of(&spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL))],
                    tasks,
                    ..Route::default()
                })),
                ..SpawnAi::default()
            })
        };
        let graze = RouteTask {
            task: 0,
            duration_s: [-1.0, -1.0],
            align: false,
        };
        let mut mobs = mobs(vec![
            spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL),
            spawn_at(SPAWN_X + 1.0, TEST_MOB, TEST_LEVEL),
        ]);
        mobs.set_ai(Arc::from([routed(Vec::new()), routed(vec![Some(graze)])]));
        assert!(
            mobs.patrols(0),
            "a design patrol may walk far from its spawn"
        );
        assert!(!mobs.patrols(1), "a spawner's waypoints stay by the spawn");
    }

    #[test]
    fn the_tutorial_spawns_only_its_script_and_other_levels_keep_their_spawns() {
        let encounter = VitalsSpawn {
            is_encounter: true,
            ..spawn_at(0.0, TEST_MOB, TEST_LEVEL)
        };
        let standing = spawn_at(1.0, TEST_MOB, TEST_LEVEL);
        let spawns = [encounter.clone(), standing.clone()];
        assert!(spawns_of_level(TUTORIAL_FOLDER, &spawns).is_empty());
        assert_eq!(
            &*spawns_of_level("newworld_vitaeeterna", &spawns),
            &spawns[..]
        );
    }

    /// The overrides of spawn `marker`: its sight is the marker, so a test can tell whose they
    /// are.
    fn marked_ai(marker: f32) -> Option<crate::mob_ai::SpawnAi> {
        Some(crate::mob_ai::SpawnAi {
            sight_m: Some(marker),
            ..crate::mob_ai::SpawnAi::default()
        })
    }

    #[test]
    fn a_scripted_instance_leaves_its_encounter_spawns_to_the_script() {
        let encounter = VitalsSpawn {
            is_encounter: true,
            ..spawn_at(0.0, TEST_MOB, TEST_LEVEL)
        };
        let standing = spawn_at(1.0, TEST_MOB, TEST_LEVEL);
        let spawns = [encounter, standing.clone()];
        let ai = [marked_ai(0.0), marked_ai(1.0)];
        let kill_types = KillTypes::default();
        let filter = |scripted| SpawnFilter {
            scripted,
            open_map: false,
            kill_types: &kill_types,
            scripted_at: &[],
        };
        let (all, all_ai) = sim_spawns(&spawns, &ai, filter(false));
        assert_eq!((&*all, &*all_ai), (&spawns[..], &ai[..]));
        let (kept, kept_ai) = sim_spawns(&spawns, &ai, filter(true));
        assert_eq!(&*kept, &[standing][..]);
        assert_eq!(
            &*kept_ai,
            &[marked_ai(1.0)][..],
            "the kept spawn keeps its own AI"
        );
    }

    #[test]
    fn the_open_map_leaves_out_the_encounters_it_does_not_run() {
        const SNIPER: &str = "invasion_sniper";
        const SWARMER: &str = "corruption_swarmer_dt1";
        let kill_types = KillTypes::build([
            (
                SNIPER.to_owned(),
                "Invasion_Sniper,Hostile,Corrupted".to_owned(),
            ),
            (
                SWARMER.to_owned(),
                "Corruption_Swarmer_DT1,Hostile,Corrupted,darkness".to_owned(),
            ),
            (TEST_MOB.to_owned(), "Boar,Hostile".to_owned()),
        ]);
        let encounter = |x: f32, id: &str| VitalsSpawn {
            is_encounter: true,
            ..spawn_at(x, id, TEST_LEVEL)
        };
        let standing_swarmer = spawn_at(2.0, SWARMER, TEST_LEVEL);
        let quest_boar = encounter(3.0, TEST_MOB);
        let spawns = [
            encounter(0.0, SNIPER),
            encounter(1.0, SWARMER),
            standing_swarmer.clone(),
            quest_boar.clone(),
        ];
        let ai = [
            marked_ai(0.0),
            marked_ai(1.0),
            marked_ai(2.0),
            marked_ai(3.0),
        ];
        let filter = |open_map| SpawnFilter {
            scripted: false,
            open_map,
            kill_types: &kill_types,
            scripted_at: &[],
        };
        let (kept, kept_ai) = sim_spawns(&spawns, &ai, filter(true));
        assert_eq!(
            &*kept,
            &[standing_swarmer, quest_boar][..],
            "a plain spawn and another encounter's stay; the category's case does not count"
        );
        assert_eq!(
            &*kept_ai,
            &[marked_ai(2.0), marked_ai(3.0)][..],
            "each kept spawn keeps its own profile and path, not the next one's"
        );
        let (all, all_ai) = sim_spawns(&spawns, &ai, filter(false));
        assert_eq!(
            (&*all, &*all_ai),
            (&spawns[..], &ai[..]),
            "an instance keeps them"
        );
    }

    #[test]
    fn the_encounter_spawns_of_a_scripted_group_are_left_to_its_script() {
        // The storm priest's group: the level file puts him and his six swarmers at the
        // group's place and within 0.62 m of it; the open world script spawns them.
        const GROUP: [f32; 3] = [7346.13, 2921.85, 61.1];
        let at = |x: f32, is_encounter: bool| VitalsSpawn {
            position: [x, GROUP[1], GROUP[2]],
            is_encounter,
            ..VitalsSpawn::default()
        };
        let spawns = [
            at(GROUP[0], true),
            at(GROUP[0] + 0.6, true),
            at(GROUP[0] + 0.6, false),
            at(GROUP[0] + 40.0, true),
        ];
        let kill_types = KillTypes::default();
        let filter = SpawnFilter {
            scripted: false,
            open_map: true,
            kill_types: &kill_types,
            scripted_at: &[GROUP],
        };
        let (kept, _) = sim_spawns(&spawns, &[], filter);
        assert_eq!(&*kept, &spawns[2..]);
    }

    #[test]
    fn spawns_without_overrides_get_none() {
        let spawns = [spawn_at(0.0, TEST_MOB, TEST_LEVEL)];
        let kill_types = KillTypes::default();
        let filter = SpawnFilter {
            scripted: false,
            open_map: true,
            kill_types: &kill_types,
            scripted_at: &[],
        };
        let (_, ai) = sim_spawns(&spawns, &[], filter);
        assert_eq!(&*ai, &[None][..], "a level whose spawns have no design AI");
    }

    #[test]
    fn a_tree_mob_strikes_a_player_in_reach_with_its_window_and_cooldown() {
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let player = player_at(SPAWN_X + TEST_REACH_M - 1.0);
        let strikes = run(&mut mobs, &[player], 0, 6_000);
        assert!(strikes.len() >= 2, "{strikes:?}");
        let (first_ms, first) = &strikes[0];
        assert_eq!(first.target, PLAYER);
        assert_eq!(first.mob_move, None);
        let strike = first.strike.as_ref().expect("a damage window");
        assert_eq!(
            (strike.table.as_str(), strike.row.as_str()),
            (TEST_MOB_TABLE, TEST_MOB_ROW)
        );
        assert!(*first_ms >= ms(TEST_HIT_S) && *first_ms <= ms(TEST_HIT_S) + TICK_MS);
        let gap = strikes[1].0 - first_ms;
        let expected = ms(TEST_ATTACK_S + TEST_COOLDOWN_S);
        assert!(
            gap >= expected && gap <= expected + 2 * TICK_MS,
            "its attack, then its cooldown: {gap} ms"
        );
        assert_eq!(
            mobs.state(mob_entity(0)),
            Some(MobState::Chase),
            "between swings"
        );
    }

    #[test]
    fn a_tree_mob_runs_on_the_ground_to_its_target_at_its_config_speed() {
        const START_M: f32 = 15.0;
        let mut spawn = spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL);
        spawn.position[2] = 0.0;
        let mut mobs = mobs(vec![spawn]);
        mobs.set_cells(every);
        let player = player_at(SPAWN_X + START_M);
        let mut last = at(&mobs, 0);
        let mut top_mps: f32 = 0.0;
        let mut struck = None;
        for now in (0..10_000).step_by(TICK_MS as usize) {
            if !tick(&mut mobs, &[player], now).is_empty() {
                struck = Some(now);
                break;
            }
            let here = at(&mobs, 0);
            // The run, not the attack's homing lunge (`mob_homing`) once it is in reach.
            if here.horizontal_distance(player.position) > TEST_REACH_M {
                top_mps = top_mps.max(here.horizontal_distance(last) * MS_PER_S / TICK_MS as f32);
            }
            last = here;
        }
        assert!(struck.is_some(), "it reached and struck");
        assert!(
            top_mps <= RUN_MAX_MPS + NEAR_ZERO_M && top_mps > RUN_MAX_MPS / 2.0,
            "{top_mps}"
        );
        assert_eq!(at(&mobs, 0).z, HEIGHT, "it stands on the ground");
        assert!(at(&mobs, 0).horizontal_distance(player.position) <= TEST_REACH_M);
    }

    /// A stun the sim holds on a tree mob keeps it where it stands and its tree still; a root
    /// keeps it in place while its tree runs; once they end it runs to its target.
    #[test]
    fn a_stunned_or_rooted_tree_mob_stays_where_it_stands() {
        const START_M: f32 = 15.0;
        const STEPS: u64 = 30;
        let mut spawn = spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL);
        spawn.position[2] = 0.0;
        let mut mobs = mobs(vec![spawn]);
        mobs.set_cells(every);
        let player = player_at(SPAWN_X + START_M);
        let held = |control| {
            FxHashMap::from_iter([(
                mob_entity(0),
                HeldEffects {
                    control,
                    ..HeldEffects::default()
                },
            )])
        };
        let start = at(&mobs, 0);
        let mut now = 0;
        let mut steps = |mobs: &mut Mobs| {
            for _ in 0..STEPS {
                tick(mobs, &[player], now);
                now += TICK_MS;
            }
        };
        mobs.set_held_effects(held(Control {
            stunned: true,
            ..Control::default()
        }));
        steps(&mut mobs);
        let moved = |mobs: &Mobs| at(mobs, 0).horizontal_distance(start);
        assert!(moved(&mobs) < f32::EPSILON, "stunned");
        assert_eq!(mobs.target(mob_entity(0)), None, "its tree waits");
        mobs.set_held_effects(held(Control {
            no_dodge: true,
            ..Control::default()
        }));
        steps(&mut mobs);
        assert!(moved(&mobs) < f32::EPSILON, "rooted");
        assert_eq!(mobs.target(mob_entity(0)), Some(PLAYER), "it thinks");
        mobs.set_held_effects(FxHashMap::default());
        steps(&mut mobs);
        assert!(moved(&mobs) > 0.0, "free, it runs");
    }

    #[test]
    fn a_mob_spawned_under_the_floor_stands_on_it_at_its_first_step() {
        // Live login-world-entry-01: a boar spawn 1.42 m under the terrain.
        const UNDER_M: f32 = 1.42;
        let mut spawn = spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL);
        spawn.position[2] = HEIGHT - UNDER_M;
        let mut mobs = mobs(vec![spawn]);
        mobs.set_cells(every);
        run(&mut mobs, &[player_at(SPAWN_X + 10.0)], 0, 0);
        assert_eq!(at(&mobs, 0).z, HEIGHT);
    }

    #[test]
    fn a_mob_spawned_high_over_the_floor_lands_on_it_at_its_first_step() {
        // Spawn 26015 near Prydwen: 3.32 m over the floor, beyond the walk's step down.
        const OVER_M: f32 = 3.32;
        let mut spawn = spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL);
        spawn.position[2] = HEIGHT + OVER_M;
        let mut mobs = mobs(vec![spawn]);
        mobs.set_cells(every);
        run(&mut mobs, &[player_at(SPAWN_X + 10.0)], 0, 0);
        assert_eq!(at(&mobs, 0).z, HEIGHT);
    }

    /// The living awake mobs within [`NEAR_REACH_M`] of `at`, from the full list of
    /// [`Mobs::awake_states`] (the search before the place grid).
    fn living_awake_within_by_scan(mobs: &Mobs, at: Position) -> Vec<(u64, Position)> {
        mobs.awake_states()
            .filter(|(_, place, state)| {
                state.health > 0 && place.horizontal_distance(at) <= NEAR_REACH_M
            })
            .map(|(mob, place, _)| (mob, place))
            .collect()
    }

    /// Asserts that the place grid finds what the full scan finds near each of `points`.
    fn assert_grid_finds_what_a_scan_finds(mobs: &mut Mobs, points: &[Position], step: &str) {
        for &at in points {
            let by_grid: Vec<(u64, Position)> = mobs
                .living_awake_near(at)
                .into_iter()
                .filter(|(_, place)| place.horizontal_distance(at) <= NEAR_REACH_M)
                .collect();
            assert_eq!(
                by_grid,
                living_awake_within_by_scan(mobs, at),
                "{step} at {at:?}"
            );
        }
    }

    #[test]
    fn the_place_grid_finds_the_awake_mobs_a_full_scan_finds_after_every_change() {
        const MOBS: u32 = 40;
        const ASLEEP_EVERY: u32 = 7;
        const STEP_X_M: f32 = 3.7;
        const ROWS: u32 = 5;
        const ROW_GAP_M: f32 = 4.0;
        const KNOCKBACK_M: f32 = 12.0;
        const MOVED_M: f32 = 40.0;
        const KEPT_X_M: f32 = 90.0;
        let spawns = (0..MOBS)
            .map(|index| {
                let mut spawn = spawn_at(SPAWN_X + index as f32 * STEP_X_M, TEST_MOB, TEST_LEVEL);
                spawn.position[1] = ROW_Y + (index % ROWS) as f32 * ROW_GAP_M;
                spawn
            })
            .collect();
        let mut mobs = mobs(spawns);
        mobs.set_cells(every);
        for index in (0..MOBS).filter(|index| index % ASLEEP_EVERY != 0) {
            mobs.wake(mob_entity(index));
        }
        let points: Vec<Position> = (0..=MOBS / 4)
            .map(|step| Position {
                x: SPAWN_X + step as f32 * STEP_X_M * 4.0,
                y: ROW_Y + ROW_GAP_M,
                z: HEIGHT,
            })
            .collect();
        assert!(
            points
                .iter()
                .any(|at| !living_awake_within_by_scan(&mobs, *at).is_empty()),
            "the points meet mobs"
        );
        assert_grid_finds_what_a_scan_finds(&mut mobs, &points, "awake");
        let west = player_at(SPAWN_X - 1.0).position;
        mobs.knock_back(mob_entity(3), west, KNOCKBACK_M, &Flat)
            .expect("knocked back");
        assert_grid_finds_what_a_scan_finds(&mut mobs, &points, "knocked back");
        mobs.get_mut(mob_entity(5)).expect("mob").position.x += MOVED_M;
        assert_grid_finds_what_a_scan_finds(&mut mobs, &points, "moved");
        let dead = mob_entity(8);
        let mob = mobs.get_mut(dead).expect("mob");
        mob.health.take(mob.health.max());
        mobs.died(dead, 1);
        assert_grid_finds_what_a_scan_finds(&mut mobs, &points, "died");
        mobs.bury(dead);
        assert_grid_finds_what_a_scan_finds(&mut mobs, &points, "buried");
        run(&mut mobs, &[player_at(SPAWN_X + 30.0)], 0, TICK_MS * 30);
        assert_grid_finds_what_a_scan_finds(&mut mobs, &points, "ticked");
        mobs.set_cells(|at| at.x < SPAWN_X + KEPT_X_M);
        assert_grid_finds_what_a_scan_finds(&mut mobs, &points, "cells left");
        mobs.set_cells(every);
        assert_grid_finds_what_a_scan_finds(&mut mobs, &points, "cells back");
    }

    #[test]
    fn a_buried_corpse_is_not_shown_until_its_respawn() {
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let entity = mob_entity(0);
        run(&mut mobs, &[player_at(SPAWN_X + 10.0)], 0, 0);
        assert_eq!(mobs.corpses().count(), 0, "it lives");
        let mob = mobs.get_mut(entity).expect("mob");
        mob.health.take(mob.health.max());
        mobs.died(entity, 1);
        assert_eq!(mobs.corpses().collect::<Vec<_>>(), [(entity, 1)]);
        assert!(mobs.awake_states().any(|(mob, ..)| mob == entity));
        mobs.bury(entity);
        assert_eq!(mobs.corpses().count(), 0);
        assert!(!mobs.awake_states().any(|(mob, ..)| mob == entity));
    }

    /// A tree's `ExecuteSpawn` (retail `medusa_minionsummon_attackbehavior`: `Spawn_Boar`, one
    /// boar slice): its mobs stand awake on a ring around the summoner with the summoner's level
    /// and show the summoned slice; a dead one never respawns and goes with its corpse, and a
    /// slice without a card spawns nothing.
    #[test]
    fn a_summon_spawns_its_slice_beside_the_summoner_once() {
        const ADDS: u32 = 3;
        const SLICE: [u8; ASSET_ID_LEN] = [7; ASSET_ID_LEN];
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.ai = Arc::new(
            MobAi::empty()
                .with_slice_vitals(SliceVitals::from([(SLICE, lowercase_crc32(TEST_MOB))])),
        );
        mobs.set_cells(every);
        let before = mobs.live_entities().len();
        mobs.summon(
            0,
            Summon {
                asset: [9; ASSET_ID_LEN],
                count: ADDS,
                at: None,
            },
        );
        assert_eq!(mobs.live_entities().len(), before, "no card, no mob");
        mobs.summon(
            0,
            Summon {
                asset: SLICE,
                count: ADDS,
                at: None,
            },
        );
        let adds: Vec<u64> = mobs
            .live_entities()
            .into_iter()
            .filter(|entity| *entity != mob_entity(0))
            .collect();
        assert_eq!(adds.len(), ADDS as usize);
        for add in &adds {
            assert_eq!(mobs.asset(*add), Some(SLICE), "the summoned slice's card");
            let index = spawn_index(*add).expect("index");
            assert_eq!(
                mobs.spawn_of(index).map(|spawn| spawn.level),
                Some(TEST_LEVEL)
            );
            let at = mobs.live.get(&index).expect("live mob").position;
            assert!(
                (at.x - SPAWN_X).abs() <= SPAWN_SPACING_M * ADDS as f32,
                "beside it"
            );
            assert!(mobs.awake.contains(&index));
        }
        let add = adds[0];
        let mob = mobs.get_mut(add).expect("add");
        mob.health.take(mob.health.max());
        mobs.died(add, 1);
        mobs.respawn_due(u64::MAX);
        assert!(
            mobs.live.contains_key(&spawn_index(add).expect("index")),
            "no respawn"
        );
        mobs.bury(add);
        assert!(!mobs.live_entities().contains(&add), "gone with its corpse");
        assert!(mobs.take_left().contains(&add));
    }

    /// Ground that rises [`SLOPE_RISE`] metres per metre east of [`SPAWN_X`].
    struct Slope;

    const SLOPE_RISE: f32 = 0.3;

    impl Ground for Slope {
        fn height_at(&self, x: f32, _: f32) -> Option<f32> {
            Some(HEIGHT + (x - SPAWN_X) * SLOPE_RISE)
        }
    }

    #[test]
    fn a_lunge_up_a_slope_lands_on_the_slope() {
        // Live 2026-10-29: Janszoon's charge up the slope ran half under the ground.
        const LUNGE_M: f32 = 3.0;
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let target = player_at(SPAWN_X + 2.0 * LUNGE_M).position;
        let landed = mobs
            .lunge_over(mob_entity(0), target, LUNGE_M, &Slope)
            .expect("lunged");
        assert!((landed.x - (SPAWN_X + LUNGE_M)).abs() < 1e-3, "{landed:?}");
        assert!(
            (landed.z - Slope.height_at(landed.x, landed.y).expect("ground")).abs() < 1e-3,
            "on the slope: {landed:?}"
        );
        assert_eq!(at(&mobs, 0), landed);
    }

    /// Flat ground with a wall 2 m east of [`SPAWN_X`].
    struct WallEast;

    const WALL_M: f32 = 2.0;

    impl Ground for WallEast {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(HEIGHT)
        }

        fn blocked(&self, from: Position, to: Position) -> bool {
            from.x.min(to.x) <= SPAWN_X + WALL_M && from.x.max(to.x) >= SPAWN_X + WALL_M
        }
    }

    #[test]
    fn a_knocked_back_mob_goes_away_from_the_hit_and_stops_at_a_wall() {
        const KNOCKBACK_M: f32 = 4.0;
        let mut open = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        open.set_cells(every);
        let west = player_at(SPAWN_X - 1.0).position;
        let landed = open
            .knock_back(mob_entity(0), west, KNOCKBACK_M, &Flat)
            .expect("knocked back");
        assert!(
            (landed.x - (SPAWN_X + KNOCKBACK_M)).abs() < 1e-3,
            "{landed:?}"
        );
        let mut walled = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        walled.set_cells(every);
        let stopped = walled
            .knock_back(mob_entity(0), west, KNOCKBACK_M, &WallEast)
            .expect("as far as the wall");
        assert!(
            stopped.x < SPAWN_X + WALL_M,
            "short of the wall: {stopped:?}"
        );
        assert!(stopped.x > SPAWN_X, "it moved: {stopped:?}");
        assert_eq!(at(&walled, 0), stopped);
    }

    /// A pull (Reap's `GreatAxe_JudgementsReach_Pull`, `ImpactDistanceY` -2) moves the mob its
    /// distance toward the puller, over the floor.
    #[test]
    fn a_pulled_mob_goes_toward_the_puller() {
        const PULL_M: f32 = 2.0;
        const PULLER_M: f32 = 5.0;
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let puller = player_at(SPAWN_X - PULLER_M).position;
        let landed = mobs
            .pull(mob_entity(0), puller, PULL_M, &Flat)
            .expect("pulled");
        assert!((landed.x - (SPAWN_X - PULL_M)).abs() < 1e-3, "{landed:?}");
        assert_eq!(at(&mobs, 0), landed);
    }

    /// A mob that stands on a deck the ground does not hold keeps its height while it runs (the
    /// walk's step down); the test ground has no deck, so the mob starts there landed.
    #[test]
    fn a_mob_on_a_deck_keeps_its_height() {
        const DECK: f32 = 90.0;
        let mut spawn = spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL);
        spawn.position[2] = DECK;
        let mut mobs = mobs(vec![spawn]);
        mobs.set_cells(every);
        mobs.get_mut(mob_entity(0)).expect("mob").grounded = true;
        let mut player = player_at(SPAWN_X + 10.0);
        player.position.z = DECK;
        run(&mut mobs, &[player], 0, 1_000);
        assert!(at(&mobs, 0).x > SPAWN_X, "it ran");
        assert_eq!(at(&mobs, 0).z, DECK, "the ground is far below the deck");
    }

    #[test]
    fn an_invulnerable_mob_takes_no_hit_until_its_owner_clears_it() {
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let entity = mob_entity(0);
        let from = player_at(SPAWN_X + 1.0).position;
        let immune = Invulnerable {
            display_immune: true,
        };
        mobs.set_invulnerable(entity, Some(immune));
        assert_eq!(mobs.invulnerable(entity), Some(immune));
        assert!(!mobs.hurt(entity, PLAYER, from, 1, TICK_MS), "refused");
        mobs.set_invulnerable(entity, None);
        assert_eq!(mobs.invulnerable(entity), None);
        assert!(mobs.hurt(entity, PLAYER, from, 1, TICK_MS), "hit again");
    }

    #[test]
    fn a_tree_mob_past_its_leash_walks_home_untouchable_and_heals() {
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let entity = mob_entity(0);
        let mob = mobs.get_mut(entity).expect("mob");
        mob.health.take(mob.health.max() / 2);
        mob.position.x += TEST_LEASH_M + 5.0;
        let far = player_at(SPAWN_X + 2.0 * TEST_LEASH_M);
        tick(&mut mobs, &[far], 0);
        assert_eq!(mobs.state(entity), Some(MobState::Return));
        let from = Position {
            x: SPAWN_X,
            y: ROW_Y,
            z: HEIGHT,
        };
        assert!(
            !mobs.hurt(entity, PLAYER, from, 1, TICK_MS),
            "a reset takes no hit"
        );
        let mut now = TICK_MS;
        while mobs.state(entity) == Some(MobState::Return) && now < 20_000 {
            tick(&mut mobs, &[far], now);
            now += TICK_MS;
        }
        assert!(
            at(&mobs, 0).horizontal_distance(from) < 1.0,
            "home: {:?}",
            at(&mobs, 0)
        );
        let mob = mobs.get(entity).expect("mob");
        assert_eq!(
            mob.health.current(),
            mob.health.max(),
            "the reset healed it"
        );
        assert_eq!(mobs.state(entity), Some(MobState::Idle));
    }

    #[test]
    fn a_mob_in_a_closed_ring_of_the_walk_map_walks_home() {
        // Live 2026-11-26 00:17:08: a sailor past its leash stood in one open cell of the walk
        // map with closed cells all around it, found no way home and reset every 3.5 s for
        // minutes. A mob on its way home that the map gives no way walks without the map.
        const RING_FROM_M: f32 = 1.0;
        const RING_TO_M: f32 = 3.0;
        const UNTIL_MS: u64 = 30_000;
        const HOME_M: f32 = 1.0;
        /// Flat ground whose walk map closes a ring around `middle`, the middle open.
        struct Ring {
            middle: Position,
        }
        impl Ring {
            fn closed(&self, feet: Position) -> bool {
                (RING_FROM_M..=RING_TO_M).contains(&feet.horizontal_distance(self.middle))
            }
        }
        impl Ground for Ring {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(HEIGHT)
            }

            fn no_stand(&self, feet: Position) -> bool {
                self.closed(feet)
            }

            fn closed_by_walk_map(&self, feet: Position) -> bool {
                self.closed(feet)
            }
        }
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let entity = mob_entity(0);
        let home = at(&mobs, 0);
        let mob = mobs.get_mut(entity).expect("mob");
        mob.position.x += TEST_LEASH_M + 5.0;
        let ring = Ring {
            middle: mob.position,
        };
        let far = player_at(SPAWN_X + 2.0 * TEST_LEASH_M);
        for now in (0..UNTIL_MS).step_by(TICK_MS as usize) {
            mobs.tick(&[far], now, &ring, 1);
        }
        assert!(
            at(&mobs, 0).horizontal_distance(home) < HOME_M,
            "home: {:?}",
            at(&mobs, 0)
        );
        assert_eq!(mobs.state(entity), Some(MobState::Idle));
    }

    #[test]
    fn a_tree_mob_without_a_target_stands_at_its_spawn() {
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let unseen = player_at(SPAWN_X + TEST_SIGHT_M + 5.0);
        run(&mut mobs, &[unseen], 0, 30_000);
        assert_eq!(at(&mobs, 0).x, SPAWN_X, "its tree does not wander");
        assert_eq!(mobs.state(mob_entity(0)), Some(MobState::Idle));
    }

    #[test]
    fn trees_think_at_the_retail_rates() {
        const SECONDS: u64 = 3;
        let rates = crate::mob_ai::RETAIL_AI_RATES;
        // Standing without a target: one run per idle interval.
        let mut idle = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        idle.set_cells(every);
        run(&mut idle, &[player_at(SPAWN_X + 30.0)], 0, SECONDS * 1_000);
        let expected = SECONDS * 1_000 / rates.idle_interval_ms;
        assert!(
            idle.brain_runs().abs_diff(expected) <= 1,
            "{}",
            idle.brain_runs()
        );
        // Fighting: every tick.
        let mut fighting = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        fighting.set_cells(every);
        run(
            &mut fighting,
            &[player_at(SPAWN_X + 2.0)],
            0,
            SECONDS * 1_000,
        );
        let ticks = SECONDS * 1_000 / TICK_MS;
        assert!(
            fighting.brain_runs() + 2 >= ticks,
            "{}",
            fighting.brain_runs()
        );
        assert_eq!(rates.interval_ms(crate::mob_ai::Activity::Moving, 10.0), 98);
        assert_eq!(
            rates.interval_ms(crate::mob_ai::Activity::Moving, 25.0),
            218
        );
        assert_eq!(
            rates.interval_ms(crate::mob_ai::Activity::Moving, 45.0),
            333
        );
    }

    #[test]
    fn many_mobs_think_the_same_on_threads() {
        const MOBS: u32 = 4 * MIN_MOBS_PER_THREAD as u32;
        const THREADS: usize = 4;
        const SPACING_M: f32 = 2.0;
        let spawns: Vec<VitalsSpawn> = (0..MOBS)
            .map(|index| spawn_at(SPAWN_X + index as f32 * SPACING_M, TEST_MOB, TEST_LEVEL))
            .collect();
        let player = player_at(SPAWN_X + 30.0);
        let positions = |threads: usize| {
            let mut mobs = mobs(spawns.clone());
            mobs.set_cells(every);
            let mut hits = 0;
            for now in (0..2_000).step_by(TICK_MS as usize) {
                hits += mobs.tick(&[player], now, &Flat, threads).len();
            }
            let places: Vec<(u32, u32)> = (0..MOBS)
                .map(|index| {
                    let at = at(&mobs, index);
                    (at.x.to_bits(), at.y.to_bits())
                })
                .collect();
            (places, hits)
        };
        let one = positions(1);
        assert!(one.1 > 0, "the mobs near the player fought");
        assert_eq!(positions(THREADS), one);
    }

    #[test]
    fn a_mob_that_takes_a_target_shares_it_with_its_group() {
        // The second mob is passive: it takes only shared targets and attackers.
        let mut mobs = designed(
            vec![
                spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL),
                spawn_at(SPAWN_X - TEST_GROUP_AGGRO_M / 2.0, TEST_MOB, TEST_LEVEL),
                // In sight of the player, beyond the group distance of the first.
                spawn_at(SPAWN_X + 2.0 * TEST_GROUP_AGGRO_M, TEST_MOB, TEST_LEVEL),
            ],
            vec![
                None,
                Some(AiProfile {
                    behaviour: AiBehaviour::Idle,
                    ..AiProfile::default()
                }),
                Some(AiProfile {
                    behaviour: AiBehaviour::Idle,
                    ..AiProfile::default()
                }),
            ],
        );
        let player = player_at(SPAWN_X + TEST_SIGHT_M / 2.0);
        run(&mut mobs, &[player], 0, 3 * TICK_MS);
        assert_eq!(
            mobs.target(mob_entity(0)),
            Some(PLAYER),
            "it sees the player"
        );
        assert_eq!(mobs.target(mob_entity(1)), Some(PLAYER), "shared");
        assert_eq!(
            mobs.target(mob_entity(2)),
            None,
            "passive, and too far from the first"
        );
    }

    /// The Demon Storm veil's box: half size 1.6 x 2.5 x 4, turned 60 degrees.
    fn veil_box(centre: Position) -> HitBox {
        HitBox {
            centre,
            half_extents: [1.6, 2.5, 4.0],
            yaw_rad: 60.0_f32.to_radians(),
            spawn_yaw_rad: 60.0_f32.to_radians(),
        }
    }

    #[test]
    fn a_hit_box_stands_in_at_its_nearest_face_and_a_line_enters_it() {
        const CLOSE: f32 = 1e-3;
        let centre = Position {
            x: SPAWN_X,
            y: ROW_Y,
            z: HEIGHT + 4.0,
        };
        let veil = veil_box(centre);
        let (x_axis, _) = veil.axes();
        // 3 m out along the box's x: the stand-in is on its face, 1.6 m from the middle, at its
        // floor, with the box's height.
        let out = Position {
            x: centre.x + 3.0 * x_axis[0],
            y: centre.y + 3.0 * x_axis[1],
            z: HEIGHT,
        };
        let (at, body) = veil.stand_in(out);
        assert!(
            (at.horizontal_distance(centre) - 1.6).abs() < CLOSE,
            "{at:?}"
        );
        assert!((at.z - HEIGHT).abs() < CLOSE);
        assert!((body.height_m - 8.0).abs() < CLOSE);
        // A line from there back toward the middle enters at the same face point.
        let entered = veil.on_line(out, (-x_axis[0], -x_axis[1]));
        assert!(entered.horizontal_distance(at) < CLOSE, "{entered:?}");
        // A line away from it: the nearest corner, 1.6 m and more from the middle.
        let away = veil.on_line(out, (x_axis[0], x_axis[1]));
        assert!(away.horizontal_distance(centre) > 1.6, "{away:?}");
        // Its slice's turn as a quaternion about z.
        let [x, y, z, w] = veil.spawn_rotation();
        assert!(x == 0.0 && y == 0.0 && (z - 0.5).abs() < CLOSE && (w - 0.866).abs() < CLOSE);
    }

    #[test]
    fn a_structure_box_goes_to_its_spawn_with_its_spawner_s_respawn_time() {
        const RESPAWN_S: f32 = 10.0;
        let mut mobs = Mobs::new(
            vec![
                spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL),
                spawn_at(SPAWN_X + 50.0, TEST_MOB, TEST_LEVEL),
            ]
            .into(),
            &test_combat(),
        );
        let spawn = position_of(&spawn_at(SPAWN_X + 50.0, TEST_MOB, TEST_LEVEL));
        let boxes = nw_world::structure_boxes::StructureBoxes::of([
            nw_world::structure_boxes::StructureBox {
                vitals_id: TEST_MOB.to_owned(),
                spawn: [spawn.x, spawn.y, spawn.z],
                centre: [spawn.x, spawn.y, spawn.z + 4.0],
                half_extents: [1.6, 2.5, 4.0],
                respawn_s: Some([RESPAWN_S, RESPAWN_S]),
                ..nw_world::structure_boxes::StructureBox::default()
            },
            nw_world::structure_boxes::StructureBox {
                vitals_id: "Another_Mob".to_owned(),
                spawn: [SPAWN_X, ROW_Y, HEIGHT],
                ..nw_world::structure_boxes::StructureBox::default()
            },
        ]);
        assert_eq!(
            mobs.set_structure_boxes(&boxes),
            1,
            "only the same vitals row"
        );
        assert!(mobs.hit_box(mob_entity(0)).is_none());
        assert!(mobs.hit_box(mob_entity(1)).is_some());
        assert_eq!(mobs.respawn_ms_of(1), 10_000);
        assert_eq!(mobs.respawn_ms_of(0), test_combat().mob_respawn_ms);
    }

    #[test]
    fn a_shared_target_is_not_shared_on() {
        // Live 2026-11-30 16:55:29: one hit gave 15 beach boars up to 98 m away the player, each
        // boar's share reaching the next boar within the group distance.
        const SHARE_SPACING: f32 = 0.6;
        const RUN_MS: u64 = 2_000;
        let passive = || {
            Some(AiProfile {
                behaviour: AiBehaviour::Idle,
                ..AiProfile::default()
            })
        };
        let mut mobs = designed(
            vec![
                spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL),
                // Within the group distance of the first.
                spawn_at(
                    SPAWN_X - SHARE_SPACING * TEST_GROUP_AGGRO_M,
                    TEST_MOB,
                    TEST_LEVEL,
                ),
                // Within the group distance of the second only.
                spawn_at(
                    SPAWN_X - 2.0 * SHARE_SPACING * TEST_GROUP_AGGRO_M,
                    TEST_MOB,
                    TEST_LEVEL,
                ),
            ],
            vec![None, passive(), passive()],
        );
        let player = player_at(SPAWN_X + TEST_SIGHT_M / 2.0);
        run(&mut mobs, &[player], 0, RUN_MS);
        assert_eq!(
            mobs.target(mob_entity(0)),
            Some(PLAYER),
            "it sees the player"
        );
        assert_eq!(mobs.target(mob_entity(1)), Some(PLAYER), "shared");
        assert_eq!(mobs.target(mob_entity(2)), None, "not shared on");
    }

    /// The common slice vision (`undead_berserker`, `risen_right_arm`, wolves: 556 of the 922
    /// archetypes of the build 25810808 `mobs/ai-data.bin`): ambient 75 deg to each side and 12 m, combat 180
    /// deg and 30 m.
    const COMMON_AMBIENT: nw_ai::data::Vision = nw_ai::data::Vision {
        angle_deg: 75.0,
        distance_m: 12.0,
    };
    const COMMON_COMBAT: nw_ai::data::Vision = nw_ai::data::Vision {
        angle_deg: 180.0,
        distance_m: 30.0,
    };
    /// The test mob's spawn place; the spawn faces +y (the world file keeps no spawn rotation).
    const SPAWN_PLACE: Position = Position {
        x: SPAWN_X,
        y: ROW_Y,
        z: HEIGHT,
    };

    /// One test mob at [`SPAWN_X`] whose slice has the visions `ambient` and `combat`.
    fn mob_with_vision(ambient: nw_ai::data::Vision, combat: Option<nw_ai::data::Vision>) -> Mobs {
        let mut data = crate::mob_ai::test_support::test_ai_data();
        data.archetypes[0].ambient_vision = Some(ambient);
        data.archetypes[0].combat_vision = combat;
        let ai = crate::mob_ai::MobAi::new(
            data,
            crate::mob_ai::AiRates::default(),
            [(
                lowercase_crc32(TEST_MOB),
                crate::mob_ai::test_support::TEST_ASSET,
            )]
            .into_iter()
            .collect(),
        );
        let combat = crate::combat::CombatSettings {
            ai: Arc::new(ai),
            ..test_combat()
        };
        let mut mobs = Mobs::new(
            vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)].into(),
            &combat,
        );
        mobs.set_cells(every);
        mobs
    }

    /// The player `distance_m` from the spawn at `bearing_deg` from the spawn's facing (+y),
    /// to the east.
    fn player_seen_at(bearing_deg: f32, distance_m: f32) -> Seen {
        let (east, north) = bearing_deg.to_radians().sin_cos();
        Seen {
            entity: PLAYER,
            position: Position {
                x: SPAWN_PLACE.x + east * distance_m,
                y: SPAWN_PLACE.y + north * distance_m,
                ..SPAWN_PLACE
            },
        }
    }

    #[test]
    fn a_mob_takes_a_player_at_the_retail_sight_distance_and_angle() {
        // Retail (`aggro/aggro4.py`, 19 MSQ ledgers, 2026-11-12): the 169 solo first alerts of
        // the 75 deg / 12 m mobs came at a median 8.5 m (p90 14.0 m), and 47 of the 115 at 3.8
        // to 13 m came 37.5 to 75 deg from the facing.
        const RETAIL_MEDIAN_M: f32 = 8.5;
        const BESIDE_DEG: f32 = 60.0;
        const BEHIND_DEG: f32 = 150.0;
        const PAST_SIGHT_M: f32 = 14.0;
        let taken = |bearing_deg: f32, distance_m: f32| {
            let mut mobs = mob_with_vision(COMMON_AMBIENT, Some(COMMON_COMBAT));
            run(
                &mut mobs,
                &[player_seen_at(bearing_deg, distance_m)],
                0,
                3 * TICK_MS,
            );
            mobs.target(mob_entity(0))
        };
        assert_eq!(taken(0.0, RETAIL_MEDIAN_M), Some(PLAYER), "in front");
        assert_eq!(
            taken(BESIDE_DEG, RETAIL_MEDIAN_M),
            Some(PLAYER),
            "60 deg aside: inside the 75 deg to each side"
        );
        assert_eq!(taken(BEHIND_DEG, RETAIL_MEDIAN_M), None, "behind it");
        assert_eq!(taken(0.0, PAST_SIGHT_M), None, "past its 12 m");
    }

    #[test]
    fn a_mob_keeps_a_player_it_fights_past_its_combat_vision_inside_its_leash() {
        // Retail (`aggro/chase.py`, 2026-11-12): of 147 mobs that walked home alive, a quarter
        // still ran at the player 40.1 m or more away; the walk home came near the 70 m
        // `CombatLeashDistance` from their first place. The test leash is 50 m.
        const CLOSE_M: f32 = 5.0;
        const PAST_COMBAT_VISION_M: f32 = 40.0;
        const KEEP_MS: u64 = 1_000;
        let mut mobs = mob_with_vision(COMMON_AMBIENT, Some(COMMON_COMBAT));
        run(&mut mobs, &[player_seen_at(0.0, CLOSE_M)], 0, 3 * TICK_MS);
        assert_eq!(mobs.target(mob_entity(0)), Some(PLAYER), "taken");
        let far = player_seen_at(0.0, PAST_COMBAT_VISION_M);
        run(&mut mobs, &[far], 4 * TICK_MS, KEEP_MS);
        assert!(
            at(&mobs, 0).horizontal_distance(far.position) > COMMON_COMBAT.distance_m,
            "the player is past the combat vision"
        );
        assert_eq!(mobs.target(mob_entity(0)), Some(PLAYER), "kept");
    }

    #[test]
    fn a_mob_notices_a_player_close_behind_it_out_of_its_sight_cone() {
        // The beach sailor's ambient vision: 90 deg to each side (`archnav.txt`); the player
        // stands behind the mob, as the retail alerts at -113 and -115 deg (mobs note
        // 2026-10-31).
        const SAILOR_CONE_DEG: f32 = 90.0;
        const BEHIND_DEG: f32 = 150.0;
        let sailor = nw_ai::data::Vision {
            angle_deg: SAILOR_CONE_DEG,
            distance_m: TEST_SIGHT_M,
        };
        let behind = |distance_m: f32| {
            let mut mobs = mob_with_vision(sailor, None);
            run(
                &mut mobs,
                &[player_seen_at(BEHIND_DEG, distance_m)],
                0,
                3 * TICK_MS,
            );
            mobs.target(mob_entity(0))
        };
        assert_eq!(
            behind(crate::mob_ai::IMMEDIATE_VICINITY_M - 0.5),
            Some(PLAYER),
            "near: noticed"
        );
        assert_eq!(behind(TEST_SIGHT_M / 2.0), None, "out of the cone");
    }

    #[test]
    fn design_profiles_override_the_slice_values() {
        const LEASH_M: f32 = 20.0;
        const INTERVAL_MS: u64 = 5_000;
        const SPEED_MPS: f32 = 3.0;
        const SIGHT_M: f32 = 5.0;
        let mut mobs = designed(
            vec![
                spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL),
                spawn_at(SPAWN_X + FAR_M, TEST_MOB, TEST_LEVEL),
                spawn_at(SPAWN_X + 2.0 * FAR_M, TEST_MOB, TEST_LEVEL),
            ],
            vec![
                Some(AiProfile {
                    behaviour: AiBehaviour::Guard,
                    leash_radius_m: Some(LEASH_M),
                    attack_interval_ms: Some(INTERVAL_MS),
                    ..AiProfile::default()
                }),
                Some(AiProfile {
                    speed_mps: Some(SPEED_MPS),
                    sight_m: Some(SIGHT_M),
                    ..AiProfile::default()
                }),
                Some(AiProfile {
                    behaviour: AiBehaviour::Idle,
                    ..AiProfile::default()
                }),
            ],
        );
        let ai = Arc::clone(&mobs.ai);
        let data = ai.data();
        let fact = |mobs: &Mobs, index: u32, key: &str| {
            mobs.tree(mob_entity(index))
                .and_then(|mind| mind.brain().fact(data.key(key)?))
        };
        assert_eq!(
            fact(&mobs, 0, "CombatLeashDistance"),
            Some(nw_ai::value::Value::Float(LEASH_M))
        );
        assert_eq!(
            fact(&mobs, 0, "Enable_Wander"),
            Some(nw_ai::value::Value::Bool(false))
        );
        assert_eq!(
            fact(&mobs, 2, "Is_Passive"),
            Some(nw_ai::value::Value::Bool(true))
        );
        // The guard strikes with its own cooldown.
        let strikes = run(&mut mobs, &[player_at(SPAWN_X + 2.0)], 0, 12_000);
        let first: Vec<u64> = strikes
            .iter()
            .filter(|(_, hit)| hit.mob == mob_entity(0))
            .map(|(at, _)| *at)
            .collect();
        let gap = first[1] - first[0];
        let expected = ms(TEST_ATTACK_S) + INTERVAL_MS;
        assert!(gap >= expected && gap <= expected + 2 * TICK_MS, "{gap}");
        // Its leash: past 20 m it resets.
        let entity = mob_entity(0);
        mobs.get_mut(entity).expect("mob").position.x += LEASH_M + 1.0;
        tick(&mut mobs, &[], 12_033);
        assert_eq!(mobs.state(entity), Some(MobState::Return));
        // The second sees only 5 m and runs at most 3 m/s.
        let second = SPAWN_X + FAR_M;
        run(
            &mut mobs,
            &[player_at(second + SIGHT_M + 1.0)],
            13_000,
            15_000,
        );
        assert_eq!(mobs.target(mob_entity(1)), None, "beyond its sight");
        let start = at(&mobs, 1);
        run(
            &mut mobs,
            &[player_at(second + SIGHT_M - 1.0)],
            15_033,
            16_033,
        );
        let moved = at(&mobs, 1).horizontal_distance(start);
        assert!(moved > 0.0 && moved <= SPEED_MPS + NEAR_ZERO_M, "{moved}");
        // The third is passive: it fights only when hurt.
        let third = SPAWN_X + 2.0 * FAR_M;
        let near_third = player_at(third + 2.0);
        assert!(run(&mut mobs, &[near_third], 16_066, 18_000).is_empty());
        mobs.hurt(mob_entity(2), PLAYER, near_third.position, 1, 18_033);
        assert!(!run(&mut mobs, &[near_third], 18_066, 20_000).is_empty());
    }

    #[test]
    fn a_reaction_stops_the_swing_and_holds_the_tree() {
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let entity = mob_entity(0);
        let player = player_at(SPAWN_X + 2.0);
        tick(&mut mobs, &[player], 0);
        assert!(mobs.tree(entity).is_some_and(TreeMind::attacking));
        const REACTION_MS: u64 = 800;
        mobs.react(entity, TICK_MS, REACTION_MS);
        assert!(
            !mobs.tree(entity).is_some_and(TreeMind::attacking),
            "the swing is lost"
        );
        assert!(run(&mut mobs, &[player], 2 * TICK_MS, REACTION_MS).is_empty());
        assert!(!run(&mut mobs, &[player], REACTION_MS + TICK_MS, 4_000).is_empty());
    }

    /// Game VM 2026-11-28: the 664 GM mobs of a bot run stayed awake with no player online and
    /// searched for ways on four cores.
    #[test]
    fn a_gm_mob_is_everyones_sleeps_alone_wakes_near_a_player_and_can_be_removed() {
        const GM_X: f32 = 10.0;
        const LATER_MS: u64 = 600_000;
        let mut mobs = mobs(Vec::new());
        let entity = mobs
            .spawn_gm(spawn_at(GM_X, TEST_MOB, TEST_LEVEL), None, None)
            .expect("gm mob");
        let scripted = mobs
            .spawn_gm(
                spawn_at(GM_X, TEST_MOB, TEST_LEVEL),
                Some(crate::mob_ai::SpawnAi::default()),
                None,
            )
            .expect("script mob");
        assert_eq!(mobs.owner(entity), None, "every player sees it");
        assert_eq!(mobs.gm_mobs(), [entity, scripted]);
        assert!(mobs.health(entity).is_some());
        tick(&mut mobs, &[], 0);
        assert_ne!(mobs.state(entity), Some(MobState::Asleep), "new and awake");
        tick(&mut mobs, &[], LATER_MS);
        assert_eq!(mobs.state(entity), Some(MobState::Asleep), "alone");
        assert_ne!(
            mobs.state(scripted),
            Some(MobState::Asleep),
            "a script mob with its own overrides stays awake"
        );
        tick(&mut mobs, &[player_at(GM_X)], LATER_MS + TICK_MS);
        assert_ne!(mobs.state(entity), Some(MobState::Asleep), "a player came");
        assert!(mobs.remove_gm(scripted));
        assert!(mobs.remove_gm(entity));
        assert!(!mobs.remove_gm(entity));
        assert_eq!(mobs.health(entity), None);
        assert!(mobs.gm_mobs().is_empty());
    }

    /// Two sims with their own `mob_id_block` never give one entity number to two mobs: each
    /// one's GM and personal mobs take numbers of its own block, above every level spawn.
    /// Before, every sim of a level gave its first extra mob the number after its spawn list.
    #[test]
    fn two_sims_with_their_own_blocks_never_share_a_mob_number() {
        const FIRST_SIM_BLOCK: u16 = 1;
        const SECOND_SIM_BLOCK: u16 = 2;
        const MOBS_EACH: usize = 3;
        const GM_X: f32 = 10.0;
        let sim = |block| {
            let mut combat = test_combat();
            combat.mob_id_block = block;
            Mobs::new(
                vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)].into(),
                &combat,
            )
        };
        let numbers = |mobs: &mut Mobs| -> Vec<u64> {
            let mut made: Vec<u64> = (0..MOBS_EACH)
                .map(|_| {
                    mobs.spawn_gm(spawn_at(GM_X, TEST_MOB, TEST_LEVEL), None, None)
                        .expect("gm mob")
                })
                .collect();
            made.push(
                mobs.spawn_personal(
                    spawn_at(GM_X, TEST_MOB, TEST_LEVEL),
                    PLAYER,
                    false,
                    None,
                    None,
                    0,
                )
                .expect("personal mob"),
            );
            made
        };
        let first = numbers(&mut sim(FIRST_SIM_BLOCK));
        let second = numbers(&mut sim(SECOND_SIM_BLOCK));
        assert!(
            first.iter().all(|number| !second.contains(number)),
            "{first:?} {second:?}"
        );
        assert_eq!(
            first[0],
            mob_entity(ExtraIndexes::of_block(FIRST_SIM_BLOCK).first)
        );
        assert!(
            first
                .iter()
                .chain(&second)
                .all(|number| spawn_index(*number).is_some_and(|index| index >= EXTRA_FIRST_INDEX)),
            "above every level spawn"
        );
    }

    /// The last block fits a mob index, and the numbers of a block come round again past its
    /// end, but never onto a mob that still holds one.
    #[test]
    fn a_block_comes_round_past_its_end_and_skips_held_numbers() {
        let last = ExtraIndexes::of_block(MOB_ID_BLOCKS - 1);
        assert_eq!(last.last, u32::MAX, "the last block ends at the last index");
        let block = ExtraIndexes::of_block(0);
        assert_eq!(block.after(block.last), block.first);
        let mut mobs = mobs(Vec::new());
        let held = mobs
            .spawn_gm(spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL), None, None)
            .expect("gm mob");
        // The next number is the held one again, as after a million mobs.
        mobs.extra.next = spawn_index(held).expect("a mob");
        let next = mobs
            .spawn_gm(spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL), None, None)
            .expect("gm mob");
        assert_ne!(next, held, "a held number is skipped");
        assert_eq!(
            spawn_index(next),
            Some(spawn_index(held).expect("a mob") + 1)
        );
    }

    #[test]
    fn a_gm_mob_without_rows_is_refused() {
        let mut mobs = mobs(Vec::new());
        assert_eq!(
            mobs.spawn_gm(spawn_at(10.0, "no_such_mob", TEST_LEVEL), None, None),
            None
        );
    }

    #[test]
    fn a_dead_world_mob_respawns_after_its_time() {
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let entity = mob_entity(0);
        let mob = mobs.get_mut(entity).expect("mob");
        mob.health.take(mob.health.max());
        mobs.died(entity, 0);
        assert_eq!(mobs.state(entity), Some(MobState::Dead));
        let respawn_ms = test_combat().mob_respawn_ms;
        tick(&mut mobs, &[], respawn_ms - 1);
        assert!(mobs.take_respawned().is_empty());
        tick(&mut mobs, &[], respawn_ms);
        assert_eq!(mobs.take_respawned(), [entity]);
        assert_eq!(at(&mobs, 0).x, SPAWN_X);
        let mob = mobs.get(entity).expect("mob");
        assert_eq!(mob.health.current(), mob.health.max());
    }

    /// The level lists an alias spawner once per alias entry; the sim runs one mob for it, of
    /// one entry's look, picked anew at each spawn.
    #[test]
    fn an_alias_spawner_runs_one_mob_whose_look_is_picked_at_each_spawn() {
        use nw_world::alias_spawners::{AliasSpawner, AliasSpawners, SpawnLook};
        const LEVEL: &str = "newworld_vitaeeterna";
        const LOOKS: [[u8; ASSET_ID_LEN]; 2] = [[1; ASSET_ID_LEN], [2; ASSET_ID_LEN]];
        const RESPAWNS: u64 = 20;
        let spawner = spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL);
        let other = spawn_at(SPAWN_X + 50.0, TEST_MOB, TEST_LEVEL);
        let level_spawns = vec![spawner.clone(), spawner.clone(), other];
        let table = AliasSpawners {
            level: LEVEL.to_owned(),
            spawners: vec![AliasSpawner {
                capital: spawner.position,
                vitals_id: TEST_MOB.to_owned(),
                looks: LOOKS
                    .iter()
                    .map(|asset| SpawnLook {
                        slice: String::new(),
                        asset: *asset,
                        percent: 100,
                    })
                    .collect(),
            }],
        };
        let looks = SpawnLooks::of(&table, LEVEL, &level_spawns);
        let mut mobs = mobs(looks.kept(&level_spawns));
        mobs.set_spawn_looks(Arc::new(looks));
        assert_eq!(mobs.set_cells(every).spawned, 2);
        let entity = mob_entity(0);
        assert_eq!(mobs.asset(mob_entity(1)), None);
        mobs.wake(entity);
        let ghost = mobs
            .awake_states()
            .find(|(awake, _, _)| *awake == entity)
            .map(|(_, _, state)| state.asset);
        assert_eq!(ghost, Some(mobs.asset(entity)));
        let respawn_ms = test_combat().mob_respawn_ms;
        let mut seen = BTreeSet::new();
        for respawn in 0..RESPAWNS {
            let look = mobs.asset(entity).expect("a look");
            assert!(LOOKS.contains(&look));
            seen.insert(look);
            let mob = mobs.get_mut(entity).expect("mob");
            mob.health.take(mob.health.max());
            let died_ms = respawn * respawn_ms;
            mobs.died(entity, died_ms);
            tick(&mut mobs, &[], died_ms + respawn_ms);
            assert_eq!(mobs.take_respawned(), [entity]);
        }
        assert_eq!(seen.len(), LOOKS.len());
    }

    /// An expedition's instance sim: a dead world mob stays dead
    /// ([`CombatSettings::world_mobs_respawn`]).
    #[test]
    fn a_dead_world_mob_of_an_expedition_stays_dead() {
        let mut combat = test_combat();
        combat.world_mobs_respawn = false;
        let spawns: Arc<[VitalsSpawn]> = Arc::from(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        let mut mobs = Mobs::new(spawns, &combat);
        mobs.set_cells(every);
        let entity = mob_entity(0);
        let mob = mobs.get_mut(entity).expect("mob");
        mob.health.take(mob.health.max());
        mobs.died(entity, 0);
        let long_after_ms = 10 * combat.mob_respawn_ms;
        tick(&mut mobs, &[], long_after_ms);
        assert!(mobs.take_respawned().is_empty());
        assert_eq!(mobs.state(entity), Some(MobState::Dead));
    }

    #[test]
    fn mobs_of_owned_cells_spawn_and_lost_cells_remove_them() {
        let mut mobs = mobs(vec![
            spawn_at(100.0, TEST_MOB, TEST_LEVEL),
            spawn_at(900.0, TEST_MOB, TEST_LEVEL),
        ]);
        let west = mobs.set_cells(|position| position.x < 500.0);
        assert_eq!((west.spawned, west.removed), (1, 0));
        assert!(mobs.get_mut(mob_entity(0)).is_some());
        let east = mobs.set_cells(|position| position.x >= 500.0);
        assert_eq!((east.spawned, east.removed), (1, 1));
        assert!(mobs.get_mut(mob_entity(0)).is_none());
        assert!(mobs.get_mut(mob_entity(1)).is_some());
        assert_eq!(mobs.len(), 1);
    }

    #[test]
    fn a_spawn_without_rows_is_not_spawned_and_counted() {
        let mut mobs = mobs(vec![
            spawn_at(100.0, "Nobody", TEST_LEVEL),
            spawn_at(200.0, TEST_MOB, 0),
            spawn_at(300.0, TEST_MOB, TEST_LEVEL),
        ]);
        let first = mobs.set_cells(every);
        assert_eq!((first.spawned, first.unspawned), (1, 2));
        let again = mobs.set_cells(every);
        assert_eq!((again.spawned, again.unspawned), (0, 0), "counted once");
    }

    #[test]
    fn a_mob_without_a_tree_stands() {
        const OTHER_MOB: &str = "Test_Treeless";
        let mut combat = test_combat();
        let mut source = crate::combat::test_support::test_source();
        source
            .base_types
            .push((OTHER_MOB.to_owned(), nw_content::combat::MobType::PLAIN));
        combat.data = Arc::new(
            CombatData::build(source, &nw_content::combat::CombatRows::default()).expect("rows"),
        );
        let mut mobs = Mobs::new(
            vec![spawn_at(SPAWN_X, OTHER_MOB, TEST_LEVEL)].into(),
            &combat,
        );
        mobs.set_cells(every);
        assert!(mobs.tree(mob_entity(0)).is_none(), "no slice look: no tree");
        assert!(run(&mut mobs, &[player_at(SPAWN_X + 1.0)], 0, 5_000).is_empty());
        assert_eq!(at(&mobs, 0).x, SPAWN_X);
    }

    #[test]
    fn mob_numbers_hold_the_spawn_index() {
        assert_eq!(mob_entity(5), MOB_ENTITY_BASE + FIRST_MOB_OFFSET + 5);
        // No mob number has its low 32 bits all zero (the client does not show such a mob).
        for index in [0, 1, 5, u32::MAX - 1] {
            assert_ne!(mob_entity(index) & u64::from(u32::MAX), 0, "index {index}");
        }
        assert_eq!(spawn_index(MOB_ENTITY_BASE), None, "below the first mob");
        assert_eq!(spawn_index(mob_entity(5)), Some(5));
        assert_eq!(spawn_index(42), None);
        /// The most bits of an entity number in a bundle member (the 5-byte prefix code).
        const BUNDLE_NUMBER_BITS: u32 = 35;
        /// Far more spawns than any level has.
        const MANY_SPAWNS: u32 = 10_000_000;
        assert!(mob_entity(MANY_SPAWNS) < 1 << BUNDLE_NUMBER_BITS);
        let mut mobs = mobs(vec![spawn_at(100.0, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let mob = mobs.get_mut(mob_entity(0)).expect("mob");
        assert_eq!(mob.health.max(), 1000, "level health times the plain mod");
    }

    #[test]
    fn only_awake_mobs_think() {
        let mut mobs = mobs(vec![
            spawn_at(100.0, TEST_MOB, TEST_LEVEL),
            spawn_at(100.0 + FAR_M, TEST_MOB, TEST_LEVEL),
            spawn_at(100.0 + 2.0 * FAR_M, TEST_MOB, TEST_LEVEL),
        ]);
        mobs.set_cells(every);
        tick(&mut mobs, &[], 0);
        assert_eq!(mobs.brain_runs(), 0, "no player, no thought");
        tick(&mut mobs, &[player_at(150.0)], TICK_MS);
        assert_eq!(mobs.brain_runs(), 1, "only the mob near the player");
        let sleep_ms = test_combat().sleep_after_ms;
        run(&mut mobs, &[player_at(FAR_M * 4.0)], 2 * TICK_MS, sleep_ms);
        assert_eq!(
            mobs.state(mob_entity(0)),
            Some(MobState::Idle),
            "awake until its sleep time"
        );
        // It falls asleep at its next tree tick after the sleep time.
        let next_tick_ms = sleep_ms + crate::mob_ai::RETAIL_AI_RATES.idle_interval_ms;
        run(
            &mut mobs,
            &[player_at(FAR_M * 4.0)],
            sleep_ms + TICK_MS,
            next_tick_ms + TICK_MS,
        );
        assert_eq!(mobs.state(mob_entity(0)), Some(MobState::Asleep));
        assert!(
            mobs.take_slept().contains(&mob_entity(0)),
            "its clients see it spawn again"
        );
        let awake = mobs
            .counts()
            .into_iter()
            .find(|(state, _)| *state == MobState::Asleep);
        assert_eq!(awake, Some((MobState::Asleep, 3)));
    }

    #[test]
    fn a_mob_away_from_home_does_not_fall_asleep() {
        const AWAY_M: f32 = 30.0;
        let mut mobs = mobs(vec![
            spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL),
            spawn_at(SPAWN_X + FAR_M, TEST_MOB, TEST_LEVEL),
        ]);
        mobs.set_cells(every);
        tick(
            &mut mobs,
            &[player_at(SPAWN_X), player_at(SPAWN_X + FAR_M)],
            0,
        );
        mobs.get_mut(mob_entity(1)).expect("mob").position.x += AWAY_M;
        let sleep_ms = test_combat().sleep_after_ms;
        let next_tick_ms = sleep_ms + crate::mob_ai::RETAIL_AI_RATES.idle_interval_ms;
        let nobody = [player_at(FAR_M * 4.0)];
        run(&mut mobs, &nobody, TICK_MS, next_tick_ms + TICK_MS);
        assert_eq!(mobs.state(mob_entity(0)), Some(MobState::Asleep), "at home");
        assert_ne!(mobs.state(mob_entity(1)), Some(MobState::Asleep), "away");
    }

    /// Patrol sweep 2026-12-11 (walk map on): 320 of 21,764 mobs fell asleep in their reset
    /// within 10 m of home (some 3 to 7 m below it) and kept the reset status: no hit landed on
    /// them when a player came back.
    #[test]
    fn a_mob_that_cannot_end_its_reset_near_home_does_not_sleep_in_it() {
        const NEAR_HOME_M: f32 = 9.0;
        const STEP_MS: u64 = 1_000;
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let entity = mob_entity(0);
        mobs.get_mut(entity).expect("mob").position.x += TEST_LEASH_M + 5.0;
        let nobody = [player_at(FAR_M * 4.0)];
        // A player past the leash wakes it; then the player leaves.
        tick(&mut mobs, &[player_at(SPAWN_X + 2.0 * TEST_LEASH_M)], 0);
        assert_eq!(mobs.state(entity), Some(MobState::Return));
        let returning = |mobs: &Mobs| mobs.get(entity).is_some_and(|mob| mob.returning(&mobs.ai));
        let mut now_ms = STEP_MS;
        while now_ms <= STRANDED_MS + STEP_MS {
            // Something holds the mob near its home: it cannot end its walk.
            if returning(&mobs) {
                mobs.get_mut(entity).expect("mob").position.x = SPAWN_X + NEAR_HOME_M;
            }
            tick(&mut mobs, &nobody, now_ms);
            assert!(
                !(mobs.state(entity) == Some(MobState::Asleep) && returning(&mobs)),
                "asleep in its reset at {now_ms} ms"
            );
            now_ms += STEP_MS;
        }
        assert!(!returning(&mobs), "made anew at home at its sleep time");
        let near = player_at(SPAWN_X + 1.0);
        tick(&mut mobs, std::slice::from_ref(&near), now_ms);
        assert!(
            mobs.hurt(entity, PLAYER, near.position, 1, now_ms + TICK_MS),
            "a player's hit lands again"
        );
    }

    /// Game VM 2026-11-28: 287 mobs away from their spawns stayed awake with no player online.
    #[test]
    fn a_mob_that_stays_away_from_home_with_no_player_near_is_made_anew_at_home_and_sleeps() {
        const AWAY_M: f32 = 30.0;
        const STEP_MS: u64 = 1_000;
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        tick(&mut mobs, &[player_at(SPAWN_X)], 0);
        let home = mobs.get_mut(mob_entity(0)).expect("mob").position;
        let nobody = [player_at(FAR_M * 4.0)];
        // Something holds the mob away from its home: it finds no way back.
        let hold_away = |mobs: &mut Mobs| {
            if let Some(mob) = mobs.get_mut(mob_entity(0)).filter(|mob| mob.awake) {
                mob.position.x = home.x + AWAY_M;
            }
        };
        let mut now_ms = STEP_MS;
        while now_ms < STRANDED_MS {
            hold_away(&mut mobs);
            tick(&mut mobs, &nobody, now_ms);
            now_ms += STEP_MS;
        }
        assert_ne!(
            mobs.state(mob_entity(0)),
            Some(MobState::Asleep),
            "it stays awake for its walk home"
        );
        hold_away(&mut mobs);
        tick(&mut mobs, &nobody, STRANDED_MS + STEP_MS);
        tick(&mut mobs, &nobody, STRANDED_MS + 2 * STEP_MS);
        assert_eq!(mobs.state(mob_entity(0)), Some(MobState::Asleep));
        let at = mobs.get_mut(mob_entity(0)).expect("mob").position;
        assert!(
            at.horizontal_distance(home) <= AWAY_FROM_HOME_M,
            "at its spawn again: {at:?}"
        );
    }

    #[test]
    fn the_snapshot_lists_awake_mobs_and_counts_every_state() {
        let mut mobs = mobs(vec![
            spawn_at(100.0, TEST_MOB, TEST_LEVEL),
            spawn_at(100.0 + FAR_M, TEST_MOB, TEST_LEVEL),
            spawn_at(100.0 + 2.0 * FAR_M, TEST_MOB, TEST_LEVEL),
        ]);
        mobs.set_cells(every);
        tick(&mut mobs, &[player_at(150.0)], TICK_MS);
        let (awake, counts) = mobs.snapshot();
        assert_eq!(
            awake.iter().map(|mob| mob.entity).collect::<Vec<_>>(),
            vec![mob_entity(0)]
        );
        let expected = mobs
            .counts()
            .map(|(_, count)| u32::try_from(count).expect("count"));
        assert_eq!(counts, expected);
        assert_eq!(counts.iter().sum::<u32>(), 3);
        assert_eq!(counts[usize::from(state_index(MobState::Asleep))], 2);
    }

    /// Admin tools spec 1.3 B3: run with
    /// `cargo test --release -p sim snapshot_speed -- --ignored --nocapture`.
    #[test]
    #[ignore = "release-mode timing of the admin snapshot"]
    fn snapshot_speed_of_many_awake_mobs() {
        /// Awake mobs of the busiest sim in the live panel exit test (one sim, 1,000 bots).
        const AWAKE: u32 = 23_000;
        const SPACING_M: f32 = 0.004;
        const ROUNDS: u32 = 100;
        const LIMIT: Duration = Duration::from_micros(500);
        let spawns = (0..AWAKE)
            .map(|index| spawn_at(100.0 + index as f32 * SPACING_M, TEST_MOB, TEST_LEVEL))
            .collect();
        let mut mobs = mobs(spawns);
        mobs.set_cells(every);
        mobs.tick(&[player_at(150.0)], TICK_MS, &Flat, 1);
        assert_eq!(
            mobs.snapshot().0.len(),
            AWAKE as usize,
            "every mob is awake"
        );
        let started = Instant::now();
        for _ in 0..ROUNDS {
            std::hint::black_box(mobs.snapshot());
        }
        let average = started.elapsed() / ROUNDS;
        println!("snapshot of {AWAKE} awake mobs: {average:?}");
        assert!(average < LIMIT, "{average:?}");
    }

    #[test]
    fn a_paced_mob_with_moves_swings_them_and_waits_for_their_end() {
        const COOLDOWN_MS: u64 = 1_000;
        const FIRST: MobMove = MobMove {
            fragment: MoveFragment {
                fragment: 58,
                action: 28,
                tail: 0xa5,
            },
            length_ms: 2_000,
            hits: &[],
        };
        const SECOND: MobMove = MobMove {
            length_ms: 500,
            ..FIRST
        };
        const FIRST_MOVES: [MobMove; 1] = [FIRST];
        const SECOND_MOVES: [MobMove; 1] = [SECOND];
        const PACE: Pace = Pace {
            attack_factor: 0.25,
            swing_gap_ms: (COOLDOWN_MS, COOLDOWN_MS),
            speed_mps: 5.5,
            hit_delay_ms: 0,
            attack: TEST_ATTACK,
            gait: GAIT,
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: DEFAULT_MOB_CAPSULE,
            reach: None,
            moves: &FIRST_MOVES,
            phase_two: Some(PhaseTwo {
                moves: &SECOND_MOVES,
                damage_mult: 2.2,
            }),
        };
        const START: u64 = 1_000;
        let mut mobs = mobs(Vec::new());
        let boss = mobs
            .spawn_personal(
                spawn_at(100.0, TEST_MOB, TEST_LEVEL),
                PLAYER,
                false,
                Some(PACE),
                None,
                START,
            )
            .expect("rows");
        let mut swings = Vec::new();
        let mut now = START;
        while swings.len() < 2 {
            for intent in tick(&mut mobs, &[player_at(101.0)], now) {
                swings.push((now, intent.mob_move));
            }
            now += TICK_MS;
        }
        assert_eq!(swings[0].1, Some(FIRST));
        assert!(swings[1].0 - swings[0].0 >= FIRST.length_ms + COOLDOWN_MS);
        assert_eq!(mobs.phase_two(boss), None);
        mobs.enter_phase_two(boss);
        assert!(mobs.phase_two(boss).is_some());
        let next = (0..)
            .map(|tick_number| now + tick_number * TICK_MS)
            .find_map(|at| tick(&mut mobs, &[player_at(101.0)], at).first().cloned())
            .expect("a swing");
        assert_eq!(next.mob_move, Some(SECOND));
    }

    /// The test paces' attack.
    const TEST_ATTACK: PaceAttack = PaceAttack {
        table: "TestTable",
        row: "Test_Attack",
        weapon: "TestWeapon",
    };
    /// A pace's gait: swings at 3 m, else runs.
    const GAIT: Gait = Gait {
        swing_start_m: 3.0,
        run_beyond_m: 3.0,
        walk_speed_mps: 5.5,
    };

    /// Live 2026-11-17: the tutorial's second legionnaire, kept at its spawn floor's height,
    /// walked inside the hill of its courtyard after the player.
    #[test]
    fn a_paced_mob_lands_on_the_floor_and_follows_it_up_a_slope() {
        const PACE: Pace = Pace {
            attack_factor: 1.0,
            swing_gap_ms: (6_000, 7_000),
            speed_mps: 5.5,
            hit_delay_ms: 456,
            attack: TEST_ATTACK,
            gait: GAIT,
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: DEFAULT_MOB_CAPSULE,
            reach: None,
            moves: &[],
            phase_two: None,
        };
        // Its spawn place lies 0.6 m under the slope.
        const SPAWN_UP_M: f32 = 2.0;
        const PLAYER_UP_M: f32 = 12.0;
        const CHASE_TICKS: u64 = 60;
        let mut mobs = mobs(Vec::new());
        let mob = mobs
            .spawn_personal(
                spawn_at(SPAWN_X + SPAWN_UP_M, TEST_MOB, TEST_LEVEL),
                PLAYER,
                false,
                Some(PACE),
                None,
                0,
            )
            .expect("rows");
        let player = Seen {
            position: Position {
                z: Slope
                    .height_at(SPAWN_X + PLAYER_UP_M, ROW_Y)
                    .expect("ground"),
                ..player_at(SPAWN_X + PLAYER_UP_M).position
            },
            ..player_at(SPAWN_X + PLAYER_UP_M)
        };
        let start_x = SPAWN_X + SPAWN_UP_M;
        let mut moved = false;
        for tick_number in 0..CHASE_TICKS {
            mobs.tick(&[player], tick_number * TICK_MS, &Slope, 1);
            let at = mobs.get_mut(mob).expect("mob").position;
            let floor = Slope.height_at(at.x, at.y).expect("ground");
            assert!((at.z - floor).abs() < 1e-3, "tick {tick_number}: {at:?}");
            moved |= at.x > start_x + 1.0;
        }
        assert!(moved, "it chased up the slope");
    }

    #[test]
    fn a_paced_mob_waits_one_interval_after_its_fight_starts_and_between_hits() {
        const GAP_MS: u64 = 6_000;
        const SPREAD_MS: u64 = 1_000;
        const PACE: Pace = Pace {
            attack_factor: 0.25,
            swing_gap_ms: (GAP_MS, GAP_MS + SPREAD_MS),
            speed_mps: 5.5,
            hit_delay_ms: 456,
            attack: TEST_ATTACK,
            gait: GAIT,
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: DEFAULT_MOB_CAPSULE,
            reach: None,
            moves: &[],
            phase_two: None,
        };
        const START: u64 = 1_000;
        let mut mobs = mobs(Vec::new());
        let held = mobs
            .spawn_personal(
                spawn_at(100.0, TEST_MOB, TEST_LEVEL),
                PLAYER,
                true,
                Some(PACE),
                None,
                0,
            )
            .expect("rows");
        assert_eq!(mobs.get_mut(held).map(|mob| mob.attack.factor), Some(0.25));
        mobs.release(PLAYER, START);
        let mut hits = Vec::new();
        let mut now = START;
        while now < START + 3 * PACE.swing_gap_ms.0 {
            if !tick(&mut mobs, &[player_at(101.0)], now).is_empty() {
                hits.push(now);
            }
            now += TICK_MS;
        }
        assert!(hits.len() >= 2, "{hits:?}");
        assert!(hits[0] >= START + PACE.swing_gap_ms.0, "{hits:?}");
        assert!(hits[1] - hits[0] >= PACE.swing_gap_ms.0, "{hits:?}");
        let at_once = mobs
            .spawn_personal(
                spawn_at(100.0, TEST_MOB, TEST_LEVEL),
                PLAYER,
                false,
                Some(PACE),
                None,
                now,
            )
            .expect("rows");
        let ticks_to_try = 3 * PACE.swing_gap_ms.0 / TICK_MS;
        let first = (0..ticks_to_try)
            .map(|tick_number| now + tick_number * TICK_MS)
            .find(|at| {
                tick(&mut mobs, &[player_at(101.0)], *at)
                    .iter()
                    .any(|intent| intent.mob == at_once)
            })
            .expect("it hits");
        assert!(first >= now + PACE.swing_gap_ms.0);
    }

    #[test]
    fn a_player_that_stands_still_does_not_rescan() {
        let mut mobs = mobs(vec![spawn_at(100.0, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        tick(&mut mobs, &[player_at(150.0)], 0);
        assert_eq!(mobs.wake_scans(), 1);
        tick(
            &mut mobs,
            &[player_at(150.0 + WAKE_RESCAN_M - 1.0)],
            TICK_MS,
        );
        assert_eq!(mobs.wake_scans(), 1, "still near its last scan");
        tick(
            &mut mobs,
            &[player_at(150.0 + WAKE_RESCAN_M + 1.0)],
            2 * TICK_MS,
        );
        assert_eq!(mobs.wake_scans(), 2, "moved far enough");
        mobs.set_cells(|_| false);
        mobs.set_cells(every);
        tick(
            &mut mobs,
            &[player_at(150.0 + WAKE_RESCAN_M + 1.0)],
            3 * TICK_MS,
        );
        assert_eq!(mobs.wake_scans(), 3, "new mobs: everyone scans again");
    }

    #[test]
    fn a_mob_forgets_a_player_who_left() {
        let mut mobs = mobs(vec![spawn_at(SPAWN_X, TEST_MOB, TEST_LEVEL)]);
        mobs.set_cells(every);
        let player = player_at(SPAWN_X + 2.0);
        tick(&mut mobs, &[player], 0);
        assert_eq!(mobs.target(mob_entity(0)), Some(PLAYER));
        mobs.forget(PLAYER);
        tick(&mut mobs, &[], TICK_MS);
        assert_eq!(mobs.target(mob_entity(0)), None);
    }

    #[test]
    fn the_spawn_list_is_shared() {
        let spawns: Arc<[VitalsSpawn]> = vec![spawn_at(100.0, TEST_MOB, TEST_LEVEL)].into();
        let mobs = Mobs::new(Arc::clone(&spawns), &test_combat());
        assert_eq!(Arc::strong_count(&spawns), 2);
        assert_eq!(mobs.len(), 0, "nothing spawns before the cells are known");
    }
}

/// Mobs that run the game's own trees (the AI data file of `local-data/content`; run
/// `content-tool ai-data` first).
#[cfg(all(test, feature = "local-data"))]
mod retail_tests {
    use std::time::{Duration, Instant};

    use nw_ai::AiData;
    use nw_content::combat::{CombatRows, MobType};
    use nw_formats::objectstream::lowercase_crc32;

    use super::tests::{Flat, HEIGHT, PLAYER, SPAWN_X, TICK_MS, at, every, player_at, spawn_at};
    use super::*;
    use crate::combat::test_support::{TEST_LEVEL, test_source};
    use crate::combat::tests::test_combat;
    use crate::mob_ai::{AiRates, LookAssets};

    /// The slice assets of the beach boar, the tutorial's swarmer and the risen (their
    /// creature animation rows).
    const BOAR: &str = "db96d765b50459d98c9e04adaa9c9485";
    const SWARMER: &str = "e06d1bb7311f5acb9857cc20464ce4df";
    const RISEN: &str = "a8b60bc7feaf574cbe7ae3c2d8a48dec";

    fn asset(hex: &str) -> [u8; ASSET_ID_LEN] {
        hex::decode(hex)
            .expect("hex")
            .try_into()
            .expect("an asset id")
    }

    /// The retail bear slice has the stagger: its grit is its stamina, it spawns with
    /// `AI_Enable_Stagger`, its grid runs `ActivateGrit` (grit on) and has `Reaction_Staggered`
    /// (`r_Stagger`, `r_Stagger_F` for a hit from ahead and `r_Stagger_B` from behind);
    /// Commander Loth's slice holds the effect but its grid has no grit action
    /// (Observed: none of its 92 own hits in the ledgers lowered its child 44).
    #[test]
    fn the_retail_bear_has_the_stagger_and_commander_loth_has_no_grit() {
        let data = retail_data();
        let arch = |slice: &str| {
            data.archetypes
                .iter()
                .find(|arch| data.name(arch.slice) == slice)
                .expect(slice)
        };
        let grid_action = |arch: &nw_ai::data::Archetype, name: &str| {
            let grid = &data.grids[arch.grid.expect("a grid") as usize];
            grid.actions
                .iter()
                .find(|(action, _)| data.name(*action) == name)
                .map(|(_, index)| &data.cage_actions[*index as usize])
        };
        let bear = arch("slices/characters/bear.dynamicslice");
        assert!(bear.grit_uses_stamina);
        assert!(
            bear.initial_effects
                .iter()
                .any(|effect| data.name(*effect) == "AI_Enable_Stagger")
        );
        let grit = grid_action(bear, "ActivateGrit").expect("the grit action");
        assert!(grit.grit_on.is_some() && grit.activation.is_some());
        let stagger = grid_action(bear, "Reaction_Staggered").expect("the stagger");
        assert_eq!(data.name(stagger.fragment), "r_Stagger");
        // Its `ChangeActionFragment`: `r_Stagger_F` ahead, `r_Stagger_B` behind.
        let cases: Vec<&str> = stagger
            .fragment_cases
            .iter()
            .map(|case| data.name(case.fragment))
            .collect();
        assert_eq!(cases, ["r_Stagger_F", "r_Stagger_B"]);
        let loth = arch("slices/characters/evil_knight_heavy_commanderloth_boss.dynamicslice");
        assert!(grid_action(loth, "ActivateGrit").is_none());
    }

    /// The retail bear and withered brute slices name the large status effect FX list (their
    /// grit takes hits as a large body); the Motherwell stag and the Mute Seraph name only
    /// `fxscriptlist_npc_statuseffects` (the stag is a large body through its `Beast` row).
    #[test]
    fn the_retail_bear_and_brute_slices_hold_the_large_status_effect_fx_list() {
        let data = retail_data();
        let large = |slice: &str| {
            data.archetypes
                .iter()
                .find(|arch| data.name(arch.slice) == slice)
                .expect(slice)
                .large_status_effects_fx
        };
        assert!(large("slices/characters/bear.dynamicslice"));
        assert!(large("slices/characters/undead_brute.dynamicslice"));
        assert!(!large("slices/characters/elk_motherwell_stag.dynamicslice"));
        assert!(!large(
            "slices/characters/trials/seraphim/trial_quest_seraphim_boss_mute_seraph.dynamicslice"
        ));
    }

    /// The retail stagger resist takes half of a hit's stagger off, and it follows the
    /// stagger's tracker (`AI_Staggered_Tracker` `OnEndStatusEffect`).
    #[test]
    fn the_retail_stagger_resist_halves_the_stagger_after_the_tracker() {
        let bundle = nw_content::ContentBundle::load(&nw_content::layout::repo_layout())
            .expect("the content bundle");
        let rules = nw_content::status_effects::StatusEffectRules::from_tables(&bundle.tables);
        let resist = rules
            .by_id("AI_Staggered_StaggerDamageResist")
            .expect("the resist");
        assert!((resist.stagger_reduction - 0.5).abs() < f64::EPSILON);
        let tracker = rules.by_id("AI_Staggered_Tracker").expect("the tracker");
        assert_eq!(tracker.on_end, vec![resist.crc]);
    }

    fn retail_data() -> AiData {
        AiData::load(&nw_content::layout::repo_layout()).expect("run `content-tool ai-data` first")
    }

    /// Mobs of the vitals ids `kinds`, each shown with its slice asset, on the retail trees.
    fn retail_mobs(spawns: Vec<VitalsSpawn>, kinds: &[(&str, [u8; ASSET_ID_LEN])]) -> Mobs {
        designed_retail_mobs(spawns, kinds, Arc::default())
    }

    /// [`retail_mobs`] with the design AI `design_ai` of their level spawns, set before the mobs
    /// are made, as the live sim sets it (`SimWorld::set_mob_ai`).
    fn designed_retail_mobs(
        spawns: Vec<VitalsSpawn>,
        kinds: &[(&str, [u8; ASSET_ID_LEN])],
        design_ai: Arc<[Option<SpawnAi>]>,
    ) -> Mobs {
        let looks: LookAssets = kinds
            .iter()
            .map(|(id, asset)| (lowercase_crc32(id), *asset))
            .collect();
        let mut source = test_source();
        source.base_types.extend(
            kinds
                .iter()
                .map(|(id, _)| ((*id).to_owned(), MobType::PLAIN)),
        );
        let mut combat = test_combat();
        combat.data = Arc::new(CombatData::build(source, &CombatRows::default()).expect("rows"));
        combat.ai = Arc::new(MobAi::new(retail_data(), AiRates::default(), looks));
        let mut mobs = Mobs::new(spawns.into(), &combat);
        mobs.set_ai(design_ai);
        mobs.set_cells(every);
        mobs
    }

    /// The names of the fragments mob `entity` started, in order.
    fn played(mobs: &Mobs, entity: u64, seen: &mut Option<u32>, out: &mut Vec<String>) {
        if let Some((shown, _, fragment)) = mobs.shown(entity)
            && *seen != Some(shown.serial)
        {
            *seen = Some(shown.serial);
            out.push(fragment.to_owned());
        }
    }

    /// Retail: the invasion siege grunt shares `Invasion_Grunt`'s vitals but shows
    /// `invasion_grunt_cowlauncher.dynamicslice` (mob prefab table, build 25810808): a GM mob
    /// spawned with that slice shows it on its card and runs the slice's tree; one spawned
    /// without shows the vitals id's most seen look.
    #[test]
    fn a_gm_mob_shows_its_own_slice_and_runs_its_tree() {
        const ID: &str = "Invasion_Grunt";
        const PLAIN: &str = "1d607a8e69625e18a309ad9500e85138";
        const COW_LAUNCHER: &str = "312cc027e57a5b7a9484d54b0a1e28b4";
        let mut mobs = retail_mobs(Vec::new(), &[(ID, asset(PLAIN))]);
        let siege = mobs
            .spawn_gm(
                spawn_at(SPAWN_X, ID, TEST_LEVEL),
                None,
                Some(asset(COW_LAUNCHER)),
            )
            .expect("siege grunt");
        let plain = mobs
            .spawn_gm(spawn_at(SPAWN_X, ID, TEST_LEVEL), None, None)
            .expect("plain grunt");
        assert_eq!(mobs.asset(siege), Some(asset(COW_LAUNCHER)));
        assert_eq!(mobs.asset(plain), None, "the vitals id's look");
        let archetype = mobs.ai.archetype_of(&asset(COW_LAUNCHER));
        assert!(archetype.is_some(), "the cow launcher slice has a tree");
        assert_eq!(mobs.tree(siege).map(TreeMind::archetype), archetype);
        assert_eq!(
            mobs.tree(plain).map(TreeMind::archetype),
            mobs.ai.archetype_of(&asset(PLAIN))
        );
        assert!(mobs.remove_gm(siege));
        assert_eq!(mobs.asset(siege), None, "a removed mob keeps no slice");
    }

    #[test]
    fn a_retail_shield_soldier_blocks_in_a_fight_and_its_attacks_spend_no_guard_stamina() {
        // Retail: `Dryad_Soldier_32` raised its block 90 times in the captures (all-capture
        // sweep 2026-11-09); its type's guard (`VitalsBaseData`, build 25810808).
        const ID: &str = "Dryad_Soldier_32";
        const ASSET: &str = "692a1f1462025e428fe568e45ed9c8d6";
        const FIGHT_MS: u64 = 60_000;
        let guard = nw_content::combat::MobGuard::of((50, 50, 2, 1), 1).expect("guard");
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, ID, TEST_LEVEL)],
            &[(ID, asset(ASSET))],
        );
        mobs.set_guard(mob_entity(0), guard);
        let (mut rises, mut was, mut attacks) = (0, false, 0);
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            attacks += mobs.tick(&[player_at(SPAWN_X + 2.0)], now, &Flat, 1).len();
            let up = mobs.blocking(mob_entity(0));
            rises += u32::from(up && !was);
            was = up;
            // Its own attacks spend no guard stamina (Observed: Arvaysa empyrean M1 run 4
            // interest 34, `Evil_Knight_Mace_DG_GreatCleave01_00`: its `Attack_Charge` at
            // 78.25 s and 104.85 s, `Attack_Swing_L` at 81.12 s and 118.19 s and
            // `Attack_Shield_Bash` at 73.22 s and 96.92 s left child 44 at 40 or rising one
            // segment at a time; each of its falls came with a block reaction, `r_B2_F` at
            // 59.29 s and 85.09 s, `r_B3_F` at 99.72 s, of a blocked hit of another player,
            // whose 2071 goes to that player only).
            assert_eq!(
                mobs.guard_stamina(mob_entity(0)),
                Some(guard.stamina_max),
                "unhit at {now} ms"
            );
        }
        assert!(rises > 0, "it raises its block while it fights");
        assert!(attacks > 0, "it attacks while it fights");
    }

    #[test]
    fn the_beach_boar_wanders_inside_its_wander_distance() {
        const BOAR_ID: &str = "Retail_Boar";
        // Slice `boar`: `WanderDistanceMax` 25 m; its `Wander` nav config arrives within 0.1 m.
        const WANDER_MAX_M: f32 = 25.0;
        const MINUTE_MS: u64 = 60_000;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, BOAR_ID, TEST_LEVEL)],
            &[(BOAR_ID, asset(BOAR))],
        );
        // Out of its ambient sight (12 m) and in the wake radius.
        let watcher = player_at(SPAWN_X + 2.0 * WANDER_MAX_M);
        let spawn = at(&mobs, 0);
        let mut farthest: f32 = 0.0;
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..MINUTE_MS).step_by(TICK_MS as usize) {
            mobs.tick(&[watcher], now, &Flat, 1);
            farthest = farthest.max(at(&mobs, 0).horizontal_distance(spawn));
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        assert!(farthest > 1.0, "its tree wanders: {fragments:?}");
        assert!(farthest <= WANDER_MAX_M + 1.0, "{farthest}");
        assert!(
            fragments.iter().any(|fragment| fragment == "Move"),
            "{fragments:?}"
        );
        assert_eq!(
            mobs.target(mob_entity(0)),
            None,
            "a passive boar takes no target by sight"
        );
        assert_eq!(at(&mobs, 0).z, HEIGHT);
    }

    /// A risen of the Preiddeu Farms defence (`Risen_Grunt_15_12MB03`, shown as
    /// `risen_left_arm`) with an attack objective and no target walks to the objective and
    /// strikes it: its tree's `Base_ObjectiveBehaviors` plays `Attack_Structure_CAGE_Task`
    /// within 2.25 m (the grid's `BaseAI_Objectives.actionlist`), whose fragment in
    /// `npc_risen_anims.adb` holds a `CAGE-Damage` clip of row `Attack_Structure`. Observed
    /// (shared retail capture of the event, record time 1781615888 s on): the risen of the first
    /// sub wave spawned 45.9 m from the nearest supply at 585.5 s, and it took its first hit at
    /// 597.105 s.
    #[test]
    fn a_retail_risen_walks_to_its_attack_objective_and_strikes_it() {
        const ID: &str = "Risen_Grunt_15_12MB03";
        const LEFT_ARM: &str = "35ffb984091c5b64a2a9b2cd0294c3f2";
        const STRUCTURE_ROW: &str = "Attack_Structure";
        const OBJECTIVE: u64 = 1 << 44;
        const AWAY_M: f32 = 20.0;
        /// Out of its sight behind it, in the wake radius.
        const WATCHER_M: f32 = 50.0;
        const RUN_MS: u64 = 30_000;
        /// The tree's melee range of the objective, and a body's slack.
        const STRIKE_M: f32 = 2.25 + 0.5;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, ID, TEST_LEVEL)],
            &[(ID, asset(LEFT_ARM))],
        );
        let spawn = at(&mobs, 0);
        let objective = Position {
            x: spawn.x + AWAY_M,
            ..spawn
        };
        mobs.tree_mut(mob_entity(0))
            .expect("a tree")
            .set_attack_objective(Some((OBJECTIVE, objective)));
        let watcher = player_at(SPAWN_X - WATCHER_M);
        let (mut strikes, mut fragments, mut serial) = (Vec::new(), Vec::new(), None);
        for now in (0..RUN_MS).step_by(TICK_MS as usize) {
            strikes.extend(mobs.tick(&[watcher], now, &Flat, 1));
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        assert_eq!(mobs.target(mob_entity(0)), None, "{fragments:?}");
        let first = strikes
            .first()
            .unwrap_or_else(|| panic!("no strike: {fragments:?}"));
        assert_eq!(first.target, OBJECTIVE);
        assert_eq!(
            first.strike.as_ref().map(|strike| strike.row.as_str()),
            Some(STRUCTURE_ROW)
        );
        assert!(
            strikes.iter().all(|strike| strike.target == OBJECTIVE),
            "only the objective"
        );
        assert!(
            at(&mobs, 0).horizontal_distance(objective) <= STRIKE_M,
            "{:?}",
            at(&mobs, 0)
        );
        assert!(
            fragments.iter().any(|fragment| fragment == STRUCTURE_ROW),
            "{fragments:?}"
        );
    }

    #[test]
    fn the_tutorials_swarmer_and_risen_fight_with_their_trees() {
        const SWARMER_ID: &str = "Corruption_Entity_Crawler_FTUE";
        const RISEN_ID: &str = "Corruption_Entity";
        const FIGHT_MS: u64 = 20_000;
        const OWNER: u64 = PLAYER;
        let mut mobs = retail_mobs(
            Vec::new(),
            &[(SWARMER_ID, asset(SWARMER)), (RISEN_ID, asset(RISEN))],
        );
        let swarmer = mobs
            .spawn_personal(
                spawn_at(SPAWN_X, SWARMER_ID, TEST_LEVEL),
                OWNER,
                false,
                None,
                None,
                0,
            )
            .expect("swarmer");
        let risen = mobs
            .spawn_personal(
                spawn_at(SPAWN_X, RISEN_ID, TEST_LEVEL),
                OWNER,
                false,
                None,
                None,
                0,
            )
            .expect("risen");
        // In front of them: a spawn faces north (the world file keeps no spawn rotation), and
        // their ambient vision cones reach 65 and 75 degrees to each side (slices).
        let player = Seen {
            entity: PLAYER,
            position: Position {
                y: super::tests::ROW_Y + 4.0,
                ..player_at(SPAWN_X).position
            },
        };
        let mut strikes: Vec<(u64, MobAttackIntent)> = Vec::new();
        let mut fragments = [Vec::new(), Vec::new()];
        let mut serials = [None, None];
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            strikes.extend(
                mobs.tick(&[player], now, &Flat, 1)
                    .into_iter()
                    .map(|hit| (now, hit)),
            );
            for (index, mob) in [swarmer, risen].into_iter().enumerate() {
                played(&mobs, mob, &mut serials[index], &mut fragments[index]);
            }
        }
        // Retail (trace finding b; capture fragments of these slices): the swarmer slashed with
        // `Attack_Crawler_Slash_R`/`_L` from `CorruptedSwarmerDamageTable`, the risen swiped and
        // smashed from `CorruptionEntityDamageTable`.
        let tables = |mob: u64| -> Vec<(String, String)> {
            strikes
                .iter()
                .filter(|(_, hit)| hit.mob == mob)
                .filter_map(|(_, hit)| hit.strike.as_ref())
                .map(|strike| (strike.table.clone(), strike.row.clone()))
                .collect()
        };
        let swarmer_hits = tables(swarmer);
        assert!(!swarmer_hits.is_empty(), "{:?}", fragments[0]);
        assert!(
            swarmer_hits
                .iter()
                .all(|(table, _)| table == "CorruptedSwarmerDamageTable")
        );
        assert!(
            fragments[0]
                .iter()
                .any(|fragment| fragment.starts_with("Attack_Crawler_Slash")),
            "{:?}",
            fragments[0]
        );
        let risen_hits = tables(risen);
        assert!(!risen_hits.is_empty(), "{:?}", fragments[1]);
        assert!(
            risen_hits
                .iter()
                .all(|(table, _)| table == "CorruptionEntityDamageTable")
        );
        assert!(
            fragments[1]
                .iter()
                .any(|fragment| fragment.starts_with("Attack_Stretch")),
            "{:?}",
            fragments[1]
        );
    }

    /// Mobs of the vitals ids `kinds`, each shown with its slice asset, on the retail trees and
    /// the content's own mob types and levels.
    fn content_mobs(kinds: &[(&str, [u8; ASSET_ID_LEN])]) -> Mobs {
        let looks: LookAssets = kinds
            .iter()
            .map(|(id, asset)| (lowercase_crc32(id), *asset))
            .collect();
        let bundle = nw_content::bundle::ContentBundle::load(&nw_content::layout::repo_layout())
            .expect("bundle");
        let mut combat = test_combat();
        combat.data = Arc::new(
            CombatData::from_tables(&bundle.tables, &CombatRows::default()).expect("rows"),
        );
        combat.ai = Arc::new(MobAi::new(retail_data(), AiRates::default(), looks));
        let mut mobs = Mobs::new(Vec::new().into(), &combat);
        mobs.set_cells(every);
        mobs
    }

    /// Valoth, Tempest High Priest, and his swarmer as the retail fights showed them (findings
    /// `2026-11-30-valoth-retail-fight.md`): level 5, 2340 and 156 health, base hits 178 and 27;
    /// Valoth stabs (`1H_Knife_Stab_Attack1`, 0.3), slashes twice (`1H_Knife_Slash_Attack1`,
    /// 0.25, the two hits about 0.5 s apart) and casts his mark (`Cultist_MarkOfCorruption`,
    /// 0.7, which weakens), and never his `Cultist_CorruptingLight` (his row's difficulty tier 1).
    #[test]
    fn valoth_and_his_swarmer_have_their_retail_health_hits_and_attacks() {
        const VALOTH_ID: &str = "Damned_Cultist_Named_03";
        const VALOTH_ASSET: &str = "f507b0c320b35746a35ab40b54c43904";
        const SWARMER_ID: &str = "Corruption_Swarmer_Chaplain_Minion";
        const LEVEL: u32 = 5;
        const TABLE: &str = "DamnedCultistDamageTable";
        const RETAIL_ROWS: [&str; 3] = [
            "1H_Knife_Stab_Attack1",
            "1H_Knife_Slash_Attack1",
            "Cultist_MarkOfCorruption",
        ];
        const FIGHT_MS: u64 = 90_000;
        let mut mobs = content_mobs(&[
            (VALOTH_ID, asset(VALOTH_ASSET)),
            (SWARMER_ID, asset(SWARMER)),
        ]);
        let spawn = |mobs: &mut Mobs, id: &str| {
            mobs.spawn_personal(spawn_at(SPAWN_X, id, LEVEL), PLAYER, false, None, None, 0)
                .expect(id)
        };
        let valoth = spawn(&mut mobs, VALOTH_ID);
        let swarmer = spawn(&mut mobs, SWARMER_ID);
        let health_and_hit = |mobs: &mut Mobs, mob: u64| {
            mobs.get_mut(mob)
                .map(|mob| (mob.health.max(), mob.attack.base_damage))
        };
        assert_eq!(health_and_hit(&mut mobs, valoth), Some((2340, 178.0)));
        assert_eq!(health_and_hit(&mut mobs, swarmer), Some((156, 27.0)));
        mobs.remove_personal(swarmer);
        let player = Seen {
            entity: PLAYER,
            position: Position {
                y: super::tests::ROW_Y + 2.0,
                ..player_at(SPAWN_X).position
            },
        };
        let mut rows: Vec<String> = Vec::new();
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            for hit in mobs.tick(&[player], now, &Flat, 1) {
                if let Some(strike) = hit.strike.filter(|_| hit.mob == valoth) {
                    assert_eq!(strike.table, TABLE);
                    rows.push(strike.row);
                }
            }
            played(&mobs, valoth, &mut serial, &mut fragments);
        }
        for row in RETAIL_ROWS {
            assert!(rows.iter().any(|own| own == row), "{row}: {rows:?}");
        }
        assert!(
            rows.iter().all(|row| RETAIL_ROWS.contains(&row.as_str())),
            "{rows:?}"
        );
        assert!(
            !fragments
                .iter()
                .any(|fragment| fragment == "Cultist_CorruptingLight"),
            "{fragments:?}"
        );
        // His mark weakens its target for 20 s (retail: `AI_Weaken` from the mark at 58.726 s
        // to 1796043273.140 s, its second application).
        const MARK: &str = "Cultist_MarkOfCorruption";
        const WEAKEN: &str = "AI_Weaken";
        const WEAKEN_MS: u64 = 20_000;
        let bundle = nw_content::bundle::ContentBundle::load(&nw_content::layout::repo_layout())
            .expect("bundle");
        let effects = nw_content::status_effects::StatusEffectRules::from_tables(&bundle.tables);
        let weaken = effects.by_id(WEAKEN).expect(WEAKEN);
        assert_eq!(weaken.duration_ms, Some(WEAKEN_MS));
        assert_eq!(
            effects.on_hit(nw_content::status_effects::RowKey::of(TABLE, MARK)),
            [weaken.crc]
        );
    }

    #[test]
    fn an_idle_mob_walks_its_wander_steps_to_their_ends() {
        // Retail `12-5_survivors`: an idle sailor's `Move` is followed by its next `Move` after
        // 3.98 s at the least. Live 2026-11-10: the storm priest (`Damned_Cultist_Named_03`)
        // started a new wander walk about every 0.35 s and never ended one.
        const ID: &str = "Damned_Cultist_Named_03";
        const ASSET: &str = "f507b0c320b35746a35ab40b54c43904";
        const IDLE_MS: u64 = 60_000;
        /// The least mean time from one action to the next (before the fix: one think of the
        /// tree, 363 ms).
        const MIN_MEAN_MS: u64 = 2_000;
        /// How far the player is: out of every sense of the mob.
        const FAR_M: f32 = 40.0;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, ID, TEST_LEVEL)],
            &[(ID, asset(ASSET))],
        );
        let far = Seen {
            entity: PLAYER,
            position: Position {
                y: super::tests::ROW_Y + FAR_M,
                ..player_at(SPAWN_X).position
            },
        };
        let mut fragments = Vec::new();
        let mut serial = None;
        let mut starts = Vec::new();
        for now in (0..IDLE_MS).step_by(TICK_MS as usize) {
            mobs.tick(&[far], now, &Flat, 1);
            let before = fragments.len();
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
            if fragments.len() != before {
                starts.push(now);
            }
        }
        assert!(starts.len() > 2, "it wanders: {fragments:?}");
        assert!(
            (starts.len() as u64) < IDLE_MS / MIN_MEAN_MS,
            "starts {starts:?} of {fragments:?}"
        );
    }

    /// The mob of vitals id `vitals_id`, shown with slice asset `slice`, on the level spawn of
    /// the open world at `place`, with the path and profile of that spawn, and that spawn.
    fn mob_at_its_spawn(
        ground: &RealGround,
        vitals_id: &str,
        slice: &str,
        place: [f32; 2],
        kind: MobType,
    ) -> (Mobs, VitalsSpawn) {
        const SAME_PLACE_M: f32 = 1.0;
        let world = ground.ground().terrain();
        let id = lowercase_crc32(vitals_id);
        let index = world
            .vitals
            .iter()
            .position(|spawn| {
                spawn.vitals_id == id
                    && (spawn.position[0] - place[0]).hypot(spawn.position[1] - place[1])
                        < SAME_PLACE_M
            })
            .expect("the mob's spawn");
        // The test's combat rows hold one level.
        let spawn = VitalsSpawn {
            level: TEST_LEVEL,
            ..world.vitals[index].clone()
        };
        let looks: LookAssets = [(id, asset(slice))].into_iter().collect();
        let mut source = test_source();
        source.base_types.push((vitals_id.to_owned(), kind));
        let mut combat = test_combat();
        combat.data = Arc::new(CombatData::build(source, &CombatRows::default()).expect("rows"));
        combat.ai = Arc::new(MobAi::new(
            crate::mob_ai::with_task_names(retail_data(), world.waypoint_tasks()),
            AiRates::default(),
            looks,
        ));
        let overrides = crate::mob_ai::resolve_ai(world, &combat.ai);
        let mut mobs = Mobs::new(vec![spawn.clone()].into(), &combat);
        mobs.set_ai(vec![overrides[index].clone()].into());
        mobs.set_cells(every);
        (mobs, spawn)
    }

    /// The mob of [`mob_at_its_spawn`]: what it plays in `idle_ms` with no player near and in
    /// `near_ms` more with a player in its sight.
    fn idle_at_its_spawn(
        ground: &RealGround,
        vitals_id: &str,
        slice: &str,
        place: [f32; 2],
        (idle_ms, near_ms): (u64, u64),
    ) -> Vec<String> {
        /// How far the player is: out of every sense of the mob.
        const FAR_M: f32 = 40.0;
        /// Where the player then is from the spawn: where a sleeping navigator of this server
        /// saw a player (live 2026-11-30 19:28:09 UTC: the player at 6857.0, 2217.0, 41.84 and
        /// the mob at 6861.80, 2208.43, 43.11).
        const NEAR_OFFSET_M: [f32; 3] = [-4.80, 8.57, -1.27];
        let (mut mobs, spawn) = mob_at_its_spawn(ground, vitals_id, slice, place, MobType::PLAIN);
        let far = Seen {
            entity: PLAYER,
            position: Position {
                x: spawn.position[0] + FAR_M,
                y: spawn.position[1],
                z: spawn.position[2],
            },
        };
        let [east_m, north_m, up_m] = NEAR_OFFSET_M;
        let near = Seen {
            position: Position {
                x: far.position.x - FAR_M + east_m,
                y: far.position.y + north_m,
                z: far.position.z + up_m,
            },
            ..far
        };
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..idle_ms + near_ms).step_by(TICK_MS as usize) {
            let seen = if now < idle_ms { far } else { near };
            mobs.tick(&[seen], now, ground, 1);
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        fragments
    }

    #[test]
    fn a_mob_plays_the_task_of_its_waypoint_at_its_spawn() {
        // Each mob stands on a spawner whose waypoint names a task that no tree names.
        // - Retail `12-6_pillageship` (68.92 s): the boar at (7029.51, 3129.06) plays
        //   `POI_Lay_Down_On_Side_LOOP` with the action `POI_Waypoint`. Live 2026-11-09: the
        //   beach boars of "Lessons of a Pirate's Life" stood.
        // - Retail `12-4_crewmates` (73.35 s): Boatswain Bridget plays `POI_LookAround` at
        //   (7170.98, 3146.52). Her spawner (`PointSpawner_1wp_Stand`) names its one waypoint
        //   `wp-nopath`; the server's Bridget wandered.
        const IDLE_MS: u64 = 20_000;
        let ground = real_ground();
        for (vitals_id, slice, place, task) in [
            (
                "Boar_StarterBeach",
                "db96d765b50459d98c9e04adaa9c9485",
                [7029.51, 3129.06],
                "POI_Lay_Down_On_Side_LOOP",
            ),
            (
                "Corrupted_Sailor_1H_Sword_Named_00",
                "9cdc9dfea35f575fadc0fca2f7f0d29b",
                [7170.98, 3146.52],
                "POI_LookAround",
            ),
        ] {
            let fragments = idle_at_its_spawn(&ground, vitals_id, slice, place, (IDLE_MS, 0));
            assert_eq!(
                fragments.last().map(String::as_str),
                Some(task),
                "{vitals_id}: {fragments:?}"
            );
        }
    }

    /// A mob at its place's task wakes with the alert of the place (the game's
    /// `damned_poi_alert` tree, [`nw_ai::keys::PLAYING_TASK_STATE`]).
    /// - Retail (own capture of 2026-11-30): a sleeping navigator at (6780.0, 2192.0) played
    ///   `POI_Sleep` (fragment 48, action `POI_Waypoint`), then `Alert_Sleep` (fragment 322,
    ///   action 11), then its blade combo 1.93 s later.
    /// - Live 2026-11-30 19:11:47 and 19:28:09 UTC: the sleeping navigator at
    ///   (6861.80, 2208.43) took a player by sight, this server played the plain `Alert`, and
    ///   the game client of each of the two players failed about one second later.
    #[test]
    fn a_navigator_at_its_place_task_wakes_with_the_alert_of_that_task() {
        const NAVIGATOR: &str = "Undead_Navigator_23";
        const SLICE: &str = "c50eb4e1d9075f23b8bb57fe52888a6f";
        const IDLE_MS: u64 = 20_000;
        const NEAR_MS: u64 = 4_000;
        let ground = real_ground();
        // The sleeper of the live fault, and a navigator that bends down: the tree names its
        // task `POI_Interact_LOW`, its spawner `POI_Interact_Low` (retail: the mob at
        // 6878.78, 2231.98 played `Alert_Interact_Low`, fragment 324, action 13).
        for (place, task, alert) in [
            ([6861.80, 2208.43], "POI_Sleep", "Alert_Sleep"),
            ([6878.78, 2231.98], "POI_Interact_Low", "Alert_Interact_Low"),
        ] {
            let fragments = idle_at_its_spawn(&ground, NAVIGATOR, SLICE, place, (IDLE_MS, NEAR_MS));
            let at_task = fragments
                .iter()
                .rposition(|fragment| fragment == task)
                .unwrap_or_else(|| panic!("it plays {task}: {fragments:?}"));
            assert_eq!(
                fragments.get(at_task + 1).map(String::as_str),
                Some(alert),
                "the alert of its place comes first: {fragments:?}"
            );
            // Live 2026-12-01 02:00:25 UTC: a teleport woke the camp and the sleeper saw the
            // player in its first tick, before it played its task.
            let seen_at_once = idle_at_its_spawn(&ground, NAVIGATOR, SLICE, place, (0, NEAR_MS));
            let first_alert = seen_at_once
                .iter()
                .find(|fragment| fragment.starts_with("Alert"));
            assert_eq!(
                first_alert.map(String::as_str),
                Some(alert),
                "a mob seen at once is at its place task: {seen_at_once:?}"
            );
        }
    }

    /// The captain of the pirate shore camp of Monarch's Bluffs (`Undead_Berserker_Named_07`,
    /// `DifficultyTierOverride` 3) rages once and then fights.
    /// - Retail (own capture of 2026-11-30, 3648221.97 s to 3648246.82 s): `Alert_Turn`,
    ///   `Combat_Turn`, `Reaction_Breakout` (0.47 s), `Berserk_Rage_On` (1.50 s) once, then
    ///   `Move_Combat`, `Berserk_Run_Sword_Attack`, sword swings, `Combat_Idle`,
    ///   `Berserk_Sword_360`, and `Berserk_Hook_Swing_Right` with `Berserk_Sword_Straight_Close`
    ///   0.87 s later (3648238.02 s and 3648244.15 s), to its death.
    /// - Live 2026-12-01 13:10:44 UTC: this server's captain played `Berserk_Rage_On` again and
    ///   again for 57 s ([`crate::mob_ai`] `HAS_ATTACK_TARGET_TEST`), and with that fixed it
    ///   stood in `Combat_Idle` (`INNER_TICKET`).
    #[test]
    fn the_camp_captain_rages_once_and_then_fights() {
        const CAPTAIN: &str = "Undead_Berserker_Named_07";
        const SLICE: &str = "465680915d0c5efc985422702159aa2b";
        const PLACE: [f32; 2] = [6771.84, 2284.26];
        const HARD_TIER: u32 = 3;
        const RAGE_ON: &str = "Berserk_Rage_On";
        const ATTACK_PREFIX: &str = "Berserk_";
        const HOOK: &str = "Berserk_Hook_Swing_Right";
        const STAB: &str = "Berserk_Sword_Straight_Close";
        /// How far east of the spawn the player stands.
        const PLAYER_EAST_M: f32 = 3.0;
        const FIGHT_MS: u64 = 30_000;
        /// Retail played 12 attacks in the 20 s after its rage; half of that count.
        const MIN_ATTACKS: usize = 6;
        let ground = real_ground();
        let kind = MobType {
            difficulty_tier: Some(HARD_TIER),
            ..MobType::PLAIN
        };
        let (mut mobs, spawn) = mob_at_its_spawn(&ground, CAPTAIN, SLICE, PLACE, kind);
        let player = Seen {
            entity: PLAYER,
            position: Position {
                x: spawn.position[0] + PLAYER_EAST_M,
                y: spawn.position[1],
                z: spawn.position[2],
            },
        };
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            mobs.tick(&[player], now, &ground, 1);
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        let rages: Vec<usize> = fragments
            .iter()
            .enumerate()
            .filter(|(_, fragment)| *fragment == RAGE_ON)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(rages.len(), 1, "it rages once: {fragments:?}");
        let after = &fragments[rages[0] + 1..];
        let attacks = after
            .iter()
            .filter(|fragment| fragment.starts_with(ATTACK_PREFIX))
            .count();
        assert!(attacks >= MIN_ATTACKS, "it attacks: {fragments:?}");
        assert!(
            after
                .windows(2)
                .any(|pair| pair[0] == HOOK && pair[1] == STAB),
            "the hook and stab combo: {fragments:?}"
        );
    }

    /// The explosive barrel group of the pirate shore camp of Monarch's Bluffs, as the content
    /// holds it, against retail (own capture of 2026-11-30, `world::seasonal_spawns` module
    /// doc): every place a retail barrel stood at is a location of the group, height too; the
    /// level has the group's spawn at the capital; the encounter objects table has the card of
    /// each group's slice; and the combat rows hold the explosion's row and the barrel's.
    #[test]
    fn the_camp_s_barrel_group_is_retail_s() {
        const BARREL: &str = "Explosive_Barrel_10_12MB06";
        const BARREL_LEVEL: u32 = 10;
        const CAPITAL: [f32; 2] = [6855.0, 2286.0];
        const SAME_PLACE_M: f32 = 0.05;
        /// How far a location's raw height may be from the one retail sent.
        const RAW_HEIGHT_TOLERANCE: u16 = 1;
        /// Where retail showed a barrel of the group: x, y and the raw height of its position
        /// state.
        const RETAIL_BARRELS: [(f32, f32, u16); 17] = [
            (6852.7754, 2314.3828, 4445),
            (6869.896, 2286.361, 4487),
            (6878.2163, 2274.2053, 4568),
            (6845.356, 2278.0994, 4437),
            (6823.3184, 2232.8804, 4416),
            (6809.145, 2314.8855, 4479),
            (6850.0, 2243.0, 4421),
            (6832.0728, 2239.5186, 4417),
            (6860.478, 2201.0073, 4424),
            (6885.8647, 2197.418, 4415),
            (6867.216, 2220.2813, 4390),
            (6794.191, 2215.7139, 4716),
            (6828.302, 2161.706, 4424),
            (6799.276, 2154.9097, 4424),
            (6739.5728, 2164.2205, 4395),
            (6879.4844, 2254.7954, 4627),
            (6791.2866, 2140.671, 4452),
        ];
        let layout = nw_content::layout::repo_layout();
        let table = nw_world::seasonal_spawns::SeasonalSpawns::load(&layout).expect("the file");
        let group = table
            .gimmicks
            .iter()
            .find(|group| {
                (group.capital[0] - CAPITAL[0]).hypot(group.capital[1] - CAPITAL[1]) < SAME_PLACE_M
            })
            .expect("the camp's group");
        assert_eq!(
            (
                group.spawns.locations.len(),
                group.spawns.live_count,
                group.spawns.respawn_s
            ),
            (21, 18, [8.0, 10.0])
        );
        let mut off: Vec<String> = Vec::new();
        for (x, y, raw_height) in RETAIL_BARRELS {
            let sent = group
                .spawns
                .locations
                .iter()
                .find(|location| {
                    (location.position[0] - x).hypot(location.position[1] - y) < SAME_PLACE_M
                })
                .and_then(|location| {
                    let [x, y, z] = location.position;
                    nw_messages::position::WorldPosition::from_metres(x, y, z)
                });
            if sent.is_none_or(|sent| sent.z_raw.abs_diff(raw_height) > RAW_HEIGHT_TOLERANCE) {
                off.push(format!("{sent:?} at {x}, {y}, retail {raw_height}"));
            }
        }
        assert!(off.is_empty(), "{off:?}");
        // The level lists the group's spawn at the capital.
        let world = open_world_file();
        let id = lowercase_crc32(BARREL);
        assert!(world.vitals.iter().any(|spawn| {
            spawn.vitals_id == id
                && spawn.level == BARREL_LEVEL
                && (spawn.position[0] - CAPITAL[0]).hypot(spawn.position[1] - CAPITAL[1])
                    <= SPAWN_GROUP_M
        }));
        // The slice of each gimmick group is a start object of the encounter objects table,
        // with the group's asset: retail's own card (`world::encounter_roots`).
        let objects =
            nw_content::town_props::TownProps::load(&layout, nw_content::layout::ENCOUNTER_OBJECTS)
                .expect("the encounter objects");
        for gimmick in &table.gimmicks {
            assert!(
                objects.iter().any(|row| {
                    row.asset == gimmick.asset
                        && row.slice.as_deref() == Some(gimmick.spawns.slice.as_str())
                }),
                "{}",
                gimmick.spawns.slice
            );
        }
        // The explosion's row.
        let explosion = group.explosion.as_ref().expect("an explosion");
        let bundle = nw_content::ContentBundle::load(&layout).expect("the content bundle");
        let data = CombatData::from_tables(&bundle.tables, &CombatRows::default()).expect("rows");
        let row = data
            .mob_attack(&explosion.table, &explosion.row)
            .expect("the explosion's row");
        assert!(row.coefficient > 0.0, "{row:?}");
        assert!(data.mob_type(id).is_some() && data.level(BARREL_LEVEL).is_some());
    }

    /// The mobs of the pirate shore camp of Monarch's Bluffs against retail (own capture of
    /// 2026-11-30, 3648073 s to 3648999 s; findings note of 2026-12-01 on this camp): retail
    /// showed 147 mobs within 150 m of 6857, 2217. Each came at a level vitals spawn of its
    /// vitals id (64 spawns, 5.1 m or less from the first place it was seen at, never two
    /// living mobs of one spawn), so the camp has no mob of a spawn group or an encounter. Each
    /// of these places is a level spawn that the open map keeps (no encounter spawn), with its
    /// combat rows and a look.
    #[test]
    fn the_camp_s_retail_mobs_all_stand_at_level_spawns_the_sim_keeps() {
        use crate::player_content::MobLooks;
        use nw_content::mob_prefabs::MobPrefabs;
        /// How far from its spawn retail first showed a mob, at most (whole metres of a mob
        /// that may walk).
        const NEAR_M: f32 = 6.0;
        /// Where retail first showed a mob of each spawn: its vitals id CRC, x and y.
        const RETAIL_MOBS: [(u32, f32, f32); 64] = [
            (0x66b320b3, 6872.0, 2331.0),
            (0xbabebd30, 6846.0, 2341.0),
            (0xcfb3901e, 6849.0, 2315.0),
            (0x7b2684bf, 6842.0, 2339.0),
            (0xb2f7229c, 6863.0, 2280.0),
            (0xb2f7229c, 6827.0, 2301.0),
            (0x5162cee7, 6814.0, 2330.0),
            (0xcfb3901e, 6882.0, 2256.0),
            (0x7b2684bf, 6850.0, 2270.0),
            (0x66b320b3, 6864.0, 2256.0),
            (0x48483403, 6812.0, 2294.0),
            (0x9599f0fc, 6813.0, 2260.0),
            (0x7b2684bf, 6786.0, 2306.0),
            (0xbabebd30, 6832.0, 2238.0),
            (0xb2f7229c, 6779.0, 2302.0),
            (0x0566c868, 6828.0, 2232.0),
            (0x48483403, 6899.0, 2249.0),
            (0xb2f7229c, 6879.0, 2232.0),
            (0xb605bbbf, 6775.0, 2283.0),
            (0x21e237aa, 6832.0, 2213.0),
            (0x66b320b3, 6883.0, 2231.0),
            (0xb2f7229c, 6862.0, 2208.0),
            (0xb2f7229c, 6899.0, 2230.0),
            (0xb2f7229c, 6757.0, 2297.0),
            (0x7b2684bf, 6797.0, 2214.0),
            (0x9599f0fc, 6773.0, 2232.0),
            (0x48483403, 6861.0, 2259.0),
            (0x7b2684bf, 6890.0, 2269.0),
            (0x9599f0fc, 6856.0, 2228.0),
            (0x21e237aa, 6894.0, 2212.0),
            (0xb2f7229c, 6853.0, 2191.0),
            (0x66b320b3, 6824.0, 2190.0),
            (0x9599f0fc, 6844.0, 2188.0),
            (0x66b320b3, 6795.0, 2202.0),
            (0x92cdb74e, 6888.0, 2186.0),
            (0x9599f0fc, 6791.0, 2258.0),
            (0xbabebd30, 6795.0, 2199.0),
            (0xb2f7229c, 6826.0, 2163.0),
            (0xb2f7229c, 6780.0, 2192.0),
            (0x66b320b3, 6800.0, 2175.0),
            (0x21e237aa, 6790.0, 2144.0),
            (0xb63da7c4, 6861.0, 2158.0),
            (0x2a044dbf, 6884.0, 2172.0),
            (0x83447f5c, 6895.0, 2175.0),
            (0xcb17fa05, 6868.0, 2139.0),
            (0x7b2684bf, 6799.0, 2131.0),
            (0xb2f7229c, 6719.0, 2181.0),
            (0x9599f0fc, 6748.0, 2131.0),
            (0x5162cee7, 6798.0, 2112.0),
            (0xcd62f29d, 6868.0, 2136.0),
            (0xcd62f29d, 6880.0, 2142.0),
            (0x2a044dbf, 6883.0, 2147.0),
            (0x48483403, 6809.0, 2083.0),
            (0x92cdb74e, 6912.0, 2121.0),
            (0x608c1c20, 6882.0, 2121.0),
            (0x5c3db5d9, 6898.0, 2138.0),
            (0x2a044dbf, 6905.0, 2123.0),
            (0x52148a70, 6890.0, 2082.0),
            (0xcd62f29d, 6919.0, 2140.0),
            (0xb63da7c4, 6911.0, 2147.0),
            (0xcd62f29d, 6917.0, 2167.0),
            (0x5c3db5d9, 6927.0, 2145.0),
            (0xcd62f29d, 6931.0, 2117.0),
            (0xcb17fa05, 6898.0, 2080.0),
        ];
        let layout = nw_content::layout::repo_layout();
        let world = open_world_file();
        let bundle = nw_content::ContentBundle::load(&layout).expect("the content bundle");
        let data = CombatData::from_tables(&bundle.tables, &CombatRows::default()).expect("rows");
        let (looks, _) = MobLooks::of(&MobPrefabs::load(&layout).expect("the prefab table"));
        let off: Vec<(u32, f32, f32)> = RETAIL_MOBS
            .into_iter()
            .filter(|(vitals_id, x, y)| {
                !world.vitals.iter().any(|spawn| {
                    spawn.vitals_id == *vitals_id
                        && !spawn.is_encounter
                        && (spawn.position[0] - x).hypot(spawn.position[1] - y) <= NEAR_M
                        && data.mob_type(spawn.vitals_id).is_some()
                        && data.level(spawn.level).is_some()
                        && looks.look(spawn.vitals_id, None).is_some()
                })
            })
            .collect();
        assert!(off.is_empty(), "{off:?}");
    }

    #[test]
    fn a_boar_charge_strikes_the_player_it_runs_into() {
        // The boar tree's charge (`Attack_Charge_Start`, the run `Attack_Charge`, then
        // `Attack_Charge_End`) comes for a target 3 to 7 m away, when the attack cooldown and
        // the charge cooldown (6 to 8 s from the alert) are over. The run's `CAGE-Damage` clip
        // (`DamageTableRow` `Attack_Charge`) is open from 0 s without an end. Live 2026-11-10:
        // Torok the Beast (`Boar_Named_00`) struck with `Attack_Gore` only.
        const ID: &str = "Boar_Named_00";
        const ASSET: &str = "60c339cf008e57d0822fa82fd9472955";
        const CHARGE: &str = "Attack_Charge";
        /// Boars far apart, each with its own player, so that some draw the charge.
        const BOARS: u32 = 60;
        const APART_M: f32 = 60.0;
        const CLOSE_M: f32 = 2.0;
        const CLOSE_MS: u64 = 9_000;
        const BACK_M: f32 = 5.5;
        const FIGHT_MS: u64 = 40_000;
        // A row of a few boars.
        #[allow(clippy::cast_precision_loss)]
        let spawns: Vec<VitalsSpawn> = (0..BOARS)
            .map(|boar| spawn_at(SPAWN_X + APART_M * boar as f32, ID, TEST_LEVEL))
            .collect();
        let mut mobs = retail_mobs(spawns, &[(ID, asset(ASSET))]);
        let mut stands: Vec<Option<Position>> = vec![None; BOARS as usize];
        let mut serials = vec![None; BOARS as usize];
        let mut charged = vec![false; BOARS as usize];
        let mut struck = vec![false; BOARS as usize];
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            let seen: Vec<Seen> = (0..BOARS)
                .map(|boar| {
                    let mob = at(&mobs, boar);
                    let position = if now < CLOSE_MS {
                        Position {
                            y: mob.y + CLOSE_M,
                            ..mob
                        }
                    } else {
                        *stands[boar as usize].get_or_insert(Position {
                            y: mob.y + BACK_M,
                            ..mob
                        })
                    };
                    Seen {
                        entity: PLAYER + u64::from(boar),
                        position,
                    }
                })
                .collect();
            for hit in mobs.tick(&seen, now, &Flat, 1) {
                if hit.strike.is_some_and(|strike| strike.row == CHARGE) {
                    struck[(hit.target - PLAYER) as usize] = true;
                }
            }
            for boar in 0..BOARS {
                let mut started = Vec::new();
                played(
                    &mobs,
                    mob_entity(boar),
                    &mut serials[boar as usize],
                    &mut started,
                );
                charged[boar as usize] |= started.iter().any(|fragment| fragment == CHARGE);
            }
        }
        assert!(charged.contains(&true), "no boar charged");
        assert_eq!(struck, charged, "each charge strikes its player");
    }

    /// The content's structure boxes go to their level spawns: the Monarch's Bluffs veil (spawn
    /// at 7347.94, 2887.39, `Darkness_Hive_Membrane_5`) has its box around 7346.71, 2886.25,
    /// 1.67 m off its spawn point, and the place where the live player stood to hit it
    /// (7346.30, 2884.60) is at its face.
    #[test]
    fn the_content_s_veil_box_goes_to_its_level_spawn() {
        const VEIL_SPAWN: [f32; 2] = [7347.94, 2887.39];
        const LIVE_PLAYER: Position = Position {
            x: 7346.30,
            y: 2884.60,
            z: 64.19,
        };
        let layout = nw_content::layout::repo_layout();
        let world = open_world_file();
        let boxes =
            nw_world::structure_boxes::StructureBoxes::load(&layout).expect("structure boxes");
        let index = world
            .vitals
            .iter()
            .position(|spawn| {
                spawn.vitals_id == lowercase_crc32("Darkness_Hive_Membrane_5")
                    && (spawn.position[0] - VEIL_SPAWN[0]).hypot(spawn.position[1] - VEIL_SPAWN[1])
                        < 1.0
            })
            .and_then(|index| u32::try_from(index).ok())
            .expect("the veil's spawn");
        let mut mobs = Mobs::new(world.vitals.clone().into(), &test_combat());
        assert_eq!(mobs.set_structure_boxes(&boxes), boxes.boxes.len());
        let veil = mobs.hit_box(mob_entity(index)).expect("its box");
        let spawn = Position {
            x: VEIL_SPAWN[0],
            y: VEIL_SPAWN[1],
            z: veil.centre.z,
        };
        assert!((veil.centre.horizontal_distance(spawn) - 1.67).abs() < 0.01);
        let (face, _) = veil.stand_in(LIVE_PLAYER);
        assert!(face.horizontal_distance(LIVE_PLAYER) < 0.1, "{face:?}");
        assert_eq!(mobs.respawn_ms_of(index), 10_000);
    }

    /// A body's middle sits its offset (right, forward) from its place, turned by its facing.
    #[test]
    fn a_body_middle_turns_with_its_facing() {
        let place = Position {
            x: 10.0,
            y: 20.0,
            z: 5.0,
        };
        let offset_m = [0.1, 0.55];
        let north = body_centre(place, 0.0, offset_m);
        assert!((north.x - 10.1).abs() < 1e-5 && (north.y - 20.55).abs() < 1e-5);
        // Facing west (a quarter turn left): ahead is west, right is north.
        let west = body_centre(place, std::f32::consts::FRAC_PI_2, offset_m);
        assert!(
            (west.x - 9.45).abs() < 1e-5 && (west.y - 20.1).abs() < 1e-5,
            "{west:?}"
        );
        assert_eq!(west.z, place.z);
    }

    /// A creature's body is its creature's capsule at its model's scale, around the middle its
    /// offset gives (the young alligator: 1 m at `CharacterScale` 0.4, findings 2026-12-11).
    #[test]
    fn a_mob_body_takes_its_scale_and_its_offset() {
        const ID: &str = "Boar_Named_00";
        const ASSET: &str = "60c339cf008e57d0822fa82fd9472955";
        const RADIUS_M: f32 = 1.0;
        const AHEAD_M: f32 = 0.5;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, ID, TEST_LEVEL)],
            &[(ID, asset(ASSET))],
        );
        mobs.set_bodies(Arc::new(MobBodies::new(
            [],
            [(
                lowercase_crc32(ID),
                MobBody {
                    radius_m: RADIUS_M,
                    offset_m: [0.0, AHEAD_M],
                    half_line_m: UPRIGHT,
                },
            )],
        )));
        mobs.set_cells(every);
        mobs.tick(&[], 0, &Flat, 1);
        let mob = mob_entity(0);
        let scale = mobs.model_scale(mob);
        assert!((mobs.capsule(mob).radius_m - RADIUS_M * scale).abs() < 1e-5);
        let place = at(&mobs, 0);
        let yaw = mobs.facing(mob).expect("a tree");
        let middle = mobs.body_centre(mob, place);
        assert!(
            (middle.horizontal_distance(place) - AHEAD_M * scale).abs() < 1e-4,
            "{middle:?}"
        );
        assert_eq!(middle, body_centre(place, yaw, [0.0, AHEAD_M * scale]));
    }

    #[test]
    fn a_charging_and_goring_boar_stops_in_front_of_its_player() {
        // Live 2026-11-30 16:55:54 to 16:56:03 (a player blocking): a beach boar ended its charge
        // 0.04 m from the player, went on 5 m past it, ran back and gored from 0.21 and 0.34 m;
        // the player saw it jump back and forth through its body. Retail beach boars (newchar
        // 2026-09-18, Windsward 2026-11-30) played every `Attack_Gore` 1.60 m or more from the
        // player. The boar tree's charge comes for a target 3 to 7 m away
        // ([`a_boar_charge_strikes_the_player_it_runs_into`]).
        const ID: &str = "Boar_Named_00";
        const ASSET: &str = "60c339cf008e57d0822fa82fd9472955";
        /// Boars far apart, each with its own player standing still north of it.
        const BOARS: u32 = 30;
        const APART_M: f32 = 60.0;
        const CLOSE_M: f32 = 2.0;
        const CLOSE_MS: u64 = 9_000;
        const BACK_M: f32 = 5.5;
        const FIGHT_MS: u64 = 40_000;
        /// Our engineering margin on the stop distance.
        const SLACK_M: f32 = 0.05;
        // A row of a few boars.
        #[allow(clippy::cast_precision_loss)]
        let spawns: Vec<VitalsSpawn> = (0..BOARS)
            .map(|boar| spawn_at(SPAWN_X + APART_M * boar as f32, ID, TEST_LEVEL))
            .collect();
        let mut mobs = retail_mobs(spawns, &[(ID, asset(ASSET))]);
        let homes: Vec<Position> = (0..BOARS).map(|boar| at(&mobs, boar)).collect();
        let stop_m = mobs.capsule(mob_entity(0)).radius_m + nw_sim_core::character::PLAYER_RADIUS_M;
        let mut nearest = f32::INFINITY;
        let mut beyond = Vec::new();
        let mut struck = 0;
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            let ahead_m = if now < CLOSE_MS { CLOSE_M } else { BACK_M };
            let seen: Vec<Seen> = (0..BOARS)
                .zip(&homes)
                .map(|(boar, home)| Seen {
                    entity: PLAYER + u64::from(boar),
                    position: Position {
                        y: home.y + ahead_m,
                        ..*home
                    },
                })
                .collect();
            struck += mobs
                .tick(&seen, now, &Flat, 1)
                .iter()
                .filter(|hit| hit.strike.is_some())
                .count();
            for (boar, player) in (0..BOARS).zip(&seen) {
                let place = at(&mobs, boar);
                nearest = nearest.min(place.horizontal_distance(player.position));
                // North of its player: it went through the player's body.
                if place.y > player.position.y + stop_m {
                    beyond.push((boar, now, place.y - player.position.y));
                }
            }
        }
        assert!(struck > 0, "the boars fight");
        assert!(
            nearest >= stop_m - SLACK_M,
            "a boar came {nearest} m near its player"
        );
        assert!(
            beyond.is_empty(),
            "boars went through their players: {beyond:?}"
        );
    }

    #[test]
    fn janszoon_fights_a_player_in_front_of_him() {
        // Live 2026-10-29: First Mate Janszoon took a combat stance next to the player and never
        // swung (retail newchar: `Attack_Far_2H_Axe_01`, `Attack_Close_2H_Axe_04`). His slice's
        // `DifficultyTier` picks his attack tree; his weapon's database holds the hits.
        const FIGHT_MS: u64 = 20_000;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, JANSZOON_ID, TEST_LEVEL)],
            &[(JANSZOON_ID, asset(JANSZOON))],
        );
        let player = Seen {
            entity: PLAYER,
            position: Position {
                y: super::tests::ROW_Y + 2.0,
                ..player_at(SPAWN_X).position
            },
        };
        // His damage table's rows of the great axe attacks and of the anchor slam
        // (`javelindata_damagetable_damned_firstmate`).
        const AXE_ROW_PREFIX: &str = "Damned_2H_GreatAxe_Melee_";
        const SLAM_ROW_SUFFIX: &str = "_FirstMate_AnchorSlam";
        let mut rows = Vec::new();
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            rows.extend(
                mobs.tick(&[player], now, &Flat, 1)
                    .into_iter()
                    .filter_map(|hit| hit.strike.map(|strike| (strike.table, strike.row))),
            );
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        assert_eq!(mobs.target(mob_entity(0)), Some(PLAYER), "{fragments:?}");
        assert!(!rows.is_empty(), "{fragments:?}");
        assert!(
            rows.iter()
                .all(|(table, row)| table == "DamnedFirstMateDamageTable"
                    && (row.starts_with(AXE_ROW_PREFIX) || row.ends_with(SLAM_ROW_SUFFIX))),
            "{rows:?}"
        );
    }

    #[test]
    fn janszoon_slams_and_mixes_his_attacks_on_a_player_next_to_him() {
        // Retail (Linux main quest playthrough, part 1): `Attack_Combo_GreatAxeman_3` at
        // 813217 ms, `Officer_AnchorSlam` at 819480 ms. Before the client's keep rule (a
        // UtilitySelector keeps its last pick only while it is in the executing plan), one
        // random pick of `Attack_Close_2H_Axe_04` came back for minutes.
        const FIGHT_MS: u64 = 180_000;
        const SLAM: &str = "Officer_AnchorSlam";
        const HEAVY: &str = "Attack_Close_2H_Axe_02";
        const ATTACK_PREFIX: &str = "Attack_";
        const MIN_ATTACK_KINDS: usize = 4;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, JANSZOON_ID, TEST_LEVEL)],
            &[(JANSZOON_ID, asset(JANSZOON))],
        );
        let player = Seen {
            entity: PLAYER,
            position: Position {
                y: super::tests::ROW_Y + 2.0,
                ..player_at(SPAWN_X).position
            },
        };
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            mobs.tick(&[player], now, &Flat, 1);
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        assert!(
            fragments.iter().any(|fragment| fragment == SLAM),
            "{fragments:?}"
        );
        let heavies = fragments
            .iter()
            .filter(|fragment| *fragment == HEAVY)
            .count();
        assert!(heavies > 1, "the heavy attack comes back: {fragments:?}");
        let kinds: std::collections::HashSet<&String> = fragments
            .iter()
            .filter(|fragment| fragment.starts_with(ATTACK_PREFIX))
            .collect();
        assert!(kinds.len() >= MIN_ATTACK_KINDS, "{fragments:?}");
    }

    #[test]
    fn janszoon_lands_most_close_attacks_on_a_player_who_circles_him() {
        // Live 2026-11-26: the first mate missed a player who moved around him (00:21 to 00:23
        // UTC: 13 hits, 13 `out of reach`). A close attack lands when the player stands in the
        // reach of its damage window from his body's middle while the window is open (the sim's
        // swing judge, `SimWorld::mob_swing_reaches`). The player walks a circle of 2.5 m around
        // his spawn. Sim check 2026-11-26: 20 of 20 close strikes land with the strafe facing of
        // `nw_sim_core::steering::StrafeFacing::Converge`, and 23 of 23 with the config's turn
        // cap, so at a walk the facing rule does not decide it; at the default speed of 5.5 m/s
        // both land 6 of 18 (Unknown: the retail rate against a player that fast).
        const FIGHT_MS: u64 = 120_000;
        const CIRCLE_M: f32 = 2.5;
        const CLOSE_PREFIX: &str = "Attack_Close_";
        const MIN_CLOSE_STRIKES: usize = 5;
        const MS_PER_S: f32 = 1_000.0;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, JANSZOON_ID, TEST_LEVEL)],
            &[(JANSZOON_ID, asset(JANSZOON))],
        );
        let mob = mob_entity(0);
        let body_m = mobs.capsule(mob).radius_m;
        let mut fragments = Vec::new();
        let mut serial = None;
        // The open close strikes: until when each is judged, and its reach.
        let mut open: Vec<(u64, f32)> = Vec::new();
        let (mut landed, mut missed) = (0_usize, 0_usize);
        let centre = at(&mobs, 0);
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            #[allow(clippy::cast_precision_loss, reason = "ms of a two-minute fight")]
            let angle = nw_sim_core::character::WALK_SPEED_MPS / CIRCLE_M * now as f32 / MS_PER_S;
            let player = Seen {
                entity: PLAYER,
                position: Position {
                    x: centre.x - CIRCLE_M * angle.sin(),
                    y: centre.y + CIRCLE_M * angle.cos(),
                    ..centre
                },
            };
            let close = fragments
                .last()
                .is_some_and(|fragment: &String| fragment.starts_with(CLOSE_PREFIX));
            for strike in mobs
                .tick(&[player], now, &Flat, 1)
                .into_iter()
                .filter_map(|hit| hit.strike)
                .filter(|_| close)
            {
                open.push((
                    strike.open_until_ms.unwrap_or(now),
                    strike.reach.reach_m + body_m + nw_sim_core::character::PLAYER_RADIUS_M,
                ));
            }
            played(&mobs, mob, &mut serial, &mut fragments);
            let distance = at(&mobs, 0).horizontal_distance(player.position);
            open.retain(|(until_ms, reach_m)| {
                if distance <= *reach_m {
                    landed += 1;
                    false
                } else if now >= *until_ms {
                    missed += 1;
                    false
                } else {
                    true
                }
            });
        }
        assert!(landed + missed >= MIN_CLOSE_STRIKES, "{fragments:?}");
        assert!(
            landed > missed,
            "landed {landed}, missed {missed}: {fragments:?}"
        );
    }

    /// One play of a fragment: where the mob stood and faced at its start, where it stood when
    /// the next fragment started, and the root totals of its action's body entries (the length
    /// of each entry's last root offset times the action's multiplier, m).
    struct FragmentMove {
        from: Position,
        yaw: f32,
        to: Position,
        root_totals_m: Vec<f32>,
    }

    impl FragmentMove {
        /// How far it went against its facing at the start.
        fn backward_m(&self) -> f32 {
            let (dx, dy) = (self.to.x - self.from.x, self.to.y - self.from.y);
            -(dx * -self.yaw.sin() + dy * self.yaw.cos())
        }

        /// Whether it went one of its action's root totals, within `margin_m`.
        fn went_its_root(&self, margin_m: f32) -> bool {
            let went = self.from.horizontal_distance(self.to);
            self.root_totals_m
                .iter()
                .any(|total| (went - total).abs() <= margin_m)
        }
    }

    /// The plays of fragment `fragment` by mob `entity` while `player` stands still on `ground`
    /// for `fight_ms`.
    fn fragment_moves(
        mobs: &mut Mobs,
        entity: u64,
        (player, ground): (Seen, &(dyn Ground + Sync)),
        fight_ms: u64,
        fragment: &str,
    ) -> Vec<FragmentMove> {
        let mut moves = Vec::new();
        let mut playing: Option<(u32, Position, f32, u32)> = None;
        for now in (0..fight_ms).step_by(TICK_MS as usize) {
            mobs.tick(&[player], now, ground, 1);
            let here = mobs.get(entity).expect("the mob").position;
            let Some((shown, _, name)) = mobs.shown(entity) else {
                continue;
            };
            if playing.is_some_and(|(serial, ..)| serial == shown.serial) {
                continue;
            }
            if let Some((_, from, yaw, action)) = playing.take() {
                let cage = mobs.ai().cage_action(action).expect("its action");
                let multiplier = cage.motion_multiplier.unwrap_or_default();
                let root_totals_m = cage
                    .variants
                    .iter()
                    .filter_map(|variant| variant.root_motion.as_ref()?.offsets.last())
                    .map(|end| end[0].hypot(end[1]) * multiplier)
                    .collect();
                moves.push(FragmentMove {
                    from,
                    yaw,
                    to: here,
                    root_totals_m,
                });
            }
            if name == fragment {
                let yaw = mobs.facing(entity).expect("a tree mob");
                playing = Some((shown.serial, here, yaw, shown.action));
            }
        }
        moves
    }

    /// The root step a tick may lose or the floor may shorten: a tick of the root at its fastest
    /// (our engineering limit for the root totals; the steps are 33 ms of a few metres a second).
    const ROOT_MARGIN_M: f32 = 0.2;

    #[test]
    fn janszoon_dodges_back_by_the_root_motion_of_his_dodge() {
        // Retail mobs moved in their dodges (13 ledgers, 2026-11-26: `Dodge_B` of the grey wolves
        // 1.35 to 1.72 m backward over 7 moving starts, of the lost fencers 2.03 and 2.22 m); the
        // sim's first mate moved 0 m in 3 of 3 (live 2026-11-26 01:46 to 01:47 UTC). No retail
        // ledger holds a `Dodge_B` of the first mate: his move is his animation's root.
        const FIGHT_MS: u64 = 240_000;
        const DODGE: &str = "Dodge_B";
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, JANSZOON_ID, TEST_LEVEL)],
            &[(JANSZOON_ID, asset(JANSZOON))],
        );
        let player = Seen {
            entity: PLAYER,
            position: Position {
                y: super::tests::ROW_Y + 2.0,
                ..player_at(SPAWN_X).position
            },
        };
        let moves = fragment_moves(&mut mobs, mob_entity(0), (player, &Flat), FIGHT_MS, DODGE);
        assert!(!moves.is_empty(), "he dodges back");
        for dodge in &moves {
            assert!(
                dodge.backward_m() > 0.0 && dodge.went_its_root(ROOT_MARGIN_M),
                "{:.2} m back, {:.2} m in all, roots {:?}",
                dodge.backward_m(),
                dodge.from.horizontal_distance(dodge.to),
                dodge.root_totals_m
            );
        }
    }

    #[test]
    fn the_javelineer_dashes_back_by_the_root_motion_of_its_dash() {
        // Retail `Playthrough_Part_01` 4,692,969 ms: the ruin javelineer's `Dash_B` moved it 4.53 m
        // back (the one retail dash of this slice in 13 ledgers); the sim's moved 0 m (live
        // 2026-11-26 00:08 to 00:10 UTC, findings section 7).
        const JAVELINEER_ID: &str = "AncientGuardian_Javelineer_12";
        const JAVELINEER: &str = "32711ff8f3a15609ac62ccb18246a947";
        const FIGHT_MS: u64 = 240_000;
        const DASH: &str = "Dash_B";
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, JAVELINEER_ID, TEST_LEVEL)],
            &[(JAVELINEER_ID, asset(JAVELINEER))],
        );
        let player = Seen {
            entity: PLAYER,
            position: Position {
                y: super::tests::ROW_Y + 2.0,
                ..player_at(SPAWN_X).position
            },
        };
        let moves = fragment_moves(&mut mobs, mob_entity(0), (player, &Flat), FIGHT_MS, DASH);
        assert!(!moves.is_empty(), "it dashes back");
        for dash in &moves {
            assert!(
                dash.backward_m() > 0.0 && dash.went_its_root(ROOT_MARGIN_M),
                "{:.2} m back, {:.2} m in all, roots {:?}",
                dash.backward_m(),
                dash.from.horizontal_distance(dash.to),
                dash.root_totals_m
            );
        }
    }

    /// The run actions that mob `vitals_id` of slice `slice`, at `place` on the real ground,
    /// plays in a fight with a player who changes sides around it every few seconds: the name of
    /// each `Move_Combat` start's action, and whether the creature table numbers its fragment
    /// and its action (the numbers the client plays it by).
    fn run_actions(vitals_id: &str, slice: &str, place: [f32; 3]) -> Vec<(String, bool)> {
        const FIGHT_MS: u64 = 60_000;
        const SIDE_MS: u64 = 6_000;
        const AWAY_M: f32 = 8.0;
        const SIDES: u64 = 4;
        const RUN_FRAGMENT: &str = "Move_Combat";
        let table = nw_content::creature_animations::CreatureAnimations::load(
            &nw_content::layout::repo_layout(),
        )
        .expect("the creature table");
        let creature = table.get(&asset(slice)).expect("the slice's creature row");
        let (mut mobs, ground) = mob_on_real_ground(vitals_id, slice, place, Arc::default());
        let mut serial = None;
        let mut runs = Vec::new();
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            // A fight's seconds.
            #[allow(clippy::cast_precision_loss)]
            let bearing = std::f32::consts::TAU * ((now / SIDE_MS) % SIDES) as f32 / SIDES as f32;
            let (x, y) = (
                place[0] + AWAY_M * bearing.cos(),
                place[1] + AWAY_M * bearing.sin(),
            );
            let player = Seen {
                entity: PLAYER,
                position: Position {
                    x,
                    y,
                    z: ground.height_at(x, y).unwrap_or(place[2]),
                },
            };
            mobs.tick(&[player], now, &ground, 1);
            let Some((shown, action, fragment)) = mobs.shown(mob_entity(0)) else {
                continue;
            };
            if serial != Some(shown.serial) && fragment == RUN_FRAGMENT {
                let numbered =
                    creature.fragment(fragment).is_some() && creature.action(action).is_some();
                runs.push((action.to_owned(), numbered));
            }
            serial = Some(shown.serial);
        }
        runs
    }

    #[test]
    fn the_knife_priest_runs_with_an_action_the_client_numbers() {
        // Live 2026-11-26 05:28:32 UTC on: the knife priest (archetype 932) glided in its idle
        // pose in 18 of 18 runs, as its run task went to `Move_Combat_Blocking`, which its
        // creature's files do not number; retail `Playthrough_Part_01` (interest 52, record ms
        // 1792338599733) plays its run as `Move_Combat` (entry `355/182/45`).
        const PRIEST_ID: &str = "Damned_Cultist_Named_03";
        const PRIEST: &str = "f507b0c320b35746a35ab40b54c43904";
        /// Its spawn: the place of its first card in that live log.
        const SPAWN: [f32; 3] = [7349.177, 2917.83, 61.102];
        let runs = run_actions(PRIEST_ID, PRIEST, SPAWN);
        assert!(!runs.is_empty(), "it runs");
        assert!(
            runs.iter()
                .all(|(action, numbered)| *numbered && action == "Move_Combat"),
            "{runs:?}"
        );
    }

    #[test]
    fn the_beach_club_sailor_still_runs_with_an_action_the_client_numbers() {
        // The club sailor of archetype 134 ran with `Move_Combat` in the same live log (its
        // entries `182/26`, 112 of them) and stays so.
        const SAILOR_ID: &str = "Corrupted_Sailor_1H_Club";
        const SAILOR: &str = "4e6c3550d8ab546b95e1eb96a2bcfc51";
        /// Its spawn: the place of its first card in that live log.
        const SPAWN: [f32; 3] = [7310.742, 2862.85, 53.397];
        let runs = run_actions(SAILOR_ID, SAILOR, SPAWN);
        assert!(!runs.is_empty(), "it runs");
        assert!(
            runs.iter()
                .all(|(action, numbered)| *numbered && action == "Move_Combat"),
            "{runs:?}"
        );
    }

    #[test]
    fn root_moves_on_the_real_ground_never_end_on_a_closed_place() {
        // The first mate's dodges on his beach and the javelineer's dashes on its ruin platform:
        // a root move goes over the floor rule of every mob move, so with the walk map on
        // (`NW_TEST_WALK_MAP`) it never ends on a place the map closes.
        const JAVELINEER_ID: &str = "AncientGuardian_Javelineer_12";
        const JAVELINEER: &str = "32711ff8f3a15609ac62ccb18246a947";
        const JAVELINEER_SPAWN: [f32; 3] = [8130.161, 3566.9536, 120.903_725];
        const FIGHT_MS: u64 = 120_000;
        const NEAR_M: f32 = 2.0;
        let (mut mobs, ground) = janszoon_on_real_ground();
        let player = player_near_janszoon(&ground, NEAR_M, 0.0);
        let dodges = fragment_moves(
            &mut mobs,
            mob_entity(0),
            (player, &ground),
            FIGHT_MS,
            "Dodge_B",
        );
        let (mut mobs, ground) =
            mob_on_real_ground(JAVELINEER_ID, JAVELINEER, JAVELINEER_SPAWN, Arc::default());
        let player = Seen {
            entity: PLAYER,
            position: Position {
                x: JAVELINEER_SPAWN[0] - NEAR_M,
                y: JAVELINEER_SPAWN[1],
                z: JAVELINEER_SPAWN[2],
            },
        };
        let dashes = fragment_moves(
            &mut mobs,
            mob_entity(0),
            (player, &ground),
            FIGHT_MS,
            "Dash_B",
        );
        assert!(
            !dodges.is_empty() && !dashes.is_empty(),
            "both move by their roots"
        );
        for (kind, played) in [("dodge", &dodges), ("dash", &dashes)] {
            for one in played {
                assert!(
                    !ground.closed_by_walk_map(one.to),
                    "a {kind} ends on a closed place: {:?}",
                    one.to
                );
            }
        }
    }

    #[test]
    fn janszoon_walks_home_after_the_player_leaves() {
        // Live 2026-10-29: after the player got away, Janszoon stayed where the fight ended.
        const AGGRO_MS: u64 = 3_000;
        const FIGHT_MS: u64 = 10_000;
        const AWAY_MS: u64 = 40_000;
        /// The player runs this far from his spawn and he follows.
        const DRAWN_M: f32 = 15.0;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, JANSZOON_ID, TEST_LEVEL)],
            &[(JANSZOON_ID, asset(JANSZOON))],
        );
        let spawn = at(&mobs, 0);
        let player_at_x = |x: f32| Seen {
            entity: PLAYER,
            position: Position {
                x,
                y: super::tests::ROW_Y + 2.0,
                z: HEIGHT,
            },
        };
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
            let x = if now < AGGRO_MS {
                SPAWN_X
            } else {
                SPAWN_X + DRAWN_M
            };
            mobs.tick(&[player_at_x(x)], now, &Flat, 1);
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        let drawn = at(&mobs, 0).horizontal_distance(spawn);
        let mut nearest = drawn;
        for now in (FIGHT_MS..FIGHT_MS + AWAY_MS).step_by(TICK_MS as usize) {
            mobs.tick(&[], now, &Flat, 1);
            nearest = nearest.min(at(&mobs, 0).horizontal_distance(spawn));
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        let stays = at(&mobs, 0).horizontal_distance(spawn);
        assert!(drawn > 2.0, "the fight drew him off: {drawn} {fragments:?}");
        assert!(nearest < 2.0, "home: {nearest} m from spawn; {fragments:?}");
        assert!(
            stays < AMBIENT_WALK_M,
            "he stays near home: {stays} m; {fragments:?}"
        );
    }

    #[test]
    fn janszoon_leashes_home_past_his_combat_leash() {
        // Live 2026-10-29: Janszoon chased the player 51 m from his spawn (his
        // `CombatLeashDistance` is 45 m) and stayed there.
        const AGGRO_MS: u64 = 3_000;
        const RUN_MS: u64 = 60_000;
        /// Past his 45 m leash.
        const FAR_M: f32 = 60.0;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, JANSZOON_ID, TEST_LEVEL)],
            &[(JANSZOON_ID, asset(JANSZOON))],
        );
        let spawn = at(&mobs, 0);
        let player_at_x = |x: f32| Seen {
            entity: PLAYER,
            position: Position {
                x,
                y: super::tests::ROW_Y + 2.0,
                z: HEIGHT,
            },
        };
        let mut farthest: f32 = 0.0;
        let mut nearest: f32 = 0.0;
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..AGGRO_MS + RUN_MS).step_by(TICK_MS as usize) {
            let x = if now < AGGRO_MS {
                SPAWN_X
            } else {
                SPAWN_X + FAR_M
            };
            mobs.tick(&[player_at_x(x)], now, &Flat, 1);
            let off = at(&mobs, 0).horizontal_distance(spawn);
            if off > farthest {
                farthest = off;
                nearest = off;
            }
            nearest = nearest.min(off);
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        let stays = at(&mobs, 0).horizontal_distance(spawn);
        assert!(
            farthest > 45.0,
            "he chased past his leash: {farthest}; {fragments:?}"
        );
        assert!(nearest < 2.0, "home: {nearest} m from spawn; {fragments:?}");
        assert!(
            stays < AMBIENT_WALK_M,
            "he stays near home: {stays} m; {fragments:?}"
        );
    }

    #[test]
    fn janszoon_walks_home_after_a_chase_past_his_leash() {
        // Live 2026-10-29 (run 6): Janszoon chased the running player to 46.8 m from his spawn
        // (his `CombatLeashDistance` is 45 m), the player got away, and he stood there 5 minutes.
        const AGGRO_MS: u64 = 3_000;
        /// The player runs away at about the run speed until this time, then is gone.
        const RUN_UNTIL_MS: u64 = 16_000;
        const AFTER_MS: u64 = 60_000;
        const PLAYER_SPEED_MPS: f32 = 4.5;
        let mut mobs = retail_mobs(
            vec![spawn_at(SPAWN_X, JANSZOON_ID, TEST_LEVEL)],
            &[(JANSZOON_ID, asset(JANSZOON))],
        );
        let spawn = at(&mobs, 0);
        let mut farthest: f32 = 0.0;
        let mut nearest = f32::INFINITY;
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..RUN_UNTIL_MS + AFTER_MS).step_by(TICK_MS as usize) {
            // Seconds of a test run.
            #[allow(clippy::cast_precision_loss)]
            let run_s = now.saturating_sub(AGGRO_MS) as f32 / 1_000.0;
            let player = Seen {
                entity: PLAYER,
                position: Position {
                    x: SPAWN_X + PLAYER_SPEED_MPS * run_s,
                    y: super::tests::ROW_Y + 2.0,
                    z: HEIGHT,
                },
            };
            let seen: &[Seen] = if now < RUN_UNTIL_MS { &[player] } else { &[] };
            mobs.tick(seen, now, &Flat, 1);
            let off = at(&mobs, 0).horizontal_distance(spawn);
            farthest = farthest.max(off);
            if now >= RUN_UNTIL_MS {
                nearest = nearest.min(off);
            }
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        let stays = at(&mobs, 0).horizontal_distance(spawn);
        assert!(farthest > 20.0, "he chased: {farthest}; {fragments:?}");
        assert!(
            nearest < 2.0,
            "home: {nearest} m from spawn, farthest {farthest}; {fragments:?}"
        );
        assert!(
            stays < AMBIENT_WALK_M,
            "he stays near home: {stays} m; {fragments:?}"
        );
    }

    /// How far Janszoon's wander steps take him from his home after a reset (the wander tree
    /// walks `WanderDistanceMin` and more from the spawn; these tests reached 5.3 m).
    const AMBIENT_WALK_M: f32 = 10.0;

    /// The open world level.
    const OPEN_WORLD_LEVEL: &str = "newworld_vitaeeterna";
    /// Janszoon's spawn on the beach of the real level (live 2026-10-29).
    const JANSZOON_SPAWN: [f32; 3] = [7056.03, 3137.94, 41.63];
    /// How near a level spawn is to [`JANSZOON_SPAWN`] to be his (the level's: 1.7 m).
    const JANSZOON_SPAWN_MATCH_M: f32 = 3.0;

    /// The real ground of Janszoon's level, as the live sim's mobs have it: with the walk map
    /// layer, which is on when [`WALK_MAP_VARIABLE`] is set.
    type RealGround =
        nw_sim_core::walk_map::WalkMapGround<nw_sim_core::LevelGround<Arc<nw_world::WorldFile>>>;
    /// Set to run the real-ground tests with the walk map on (the walk map plan, gate 2: every
    /// test passes with the map off and with it on).
    const WALK_MAP_VARIABLE: &str = "NW_TEST_WALK_MAP";

    /// Janszoon's vitals id.
    const JANSZOON_ID: &str = "Corrupted_Sailor_StarterBeach_Named_00";
    /// Janszoon's slice asset.
    const JANSZOON: &str = "7214ec6831b058f2a3b60f9b5c285e6c";

    /// Janszoon at his beach spawn and the real ground of his level.
    fn janszoon_on_real_ground() -> (Mobs, RealGround) {
        mob_on_real_ground(JANSZOON_ID, JANSZOON, JANSZOON_SPAWN, Arc::default())
    }

    /// The mobs' ground of the open world, as the live sim builds it (`run::load_level`): the
    /// AI bodies of the level and its navigation marks. Read once per test program and shared
    /// by its tests: each test read the level files for itself, up to 17 times in one test
    /// (one per bearing), and side by side they took all the memory of the host.
    fn mob_ground() -> nw_sim_core::LevelGround<Arc<nw_world::WorldFile>> {
        use std::sync::OnceLock;

        use nw_sim_core::LevelGround;
        use nw_world::WorldFile;
        use nw_world::collision::LevelCollision;
        use nw_world::collision_index::CollisionIndex;
        static GROUND: OnceLock<LevelGround<Arc<WorldFile>>> = OnceLock::new();
        GROUND
            .get_or_init(|| {
                let layout = nw_content::layout::repo_layout();
                let world = WorldFile::load(&layout, OPEN_WORLD_LEVEL).expect("world file");
                let collision =
                    LevelCollision::load(&layout, OPEN_WORLD_LEVEL).expect("collision file");
                let mob_bodies = collision.bodies_for(nw_world::collision::QueryFilter::Ai);
                let nav_marks = collision.nav_marks.clone();
                let index = Arc::new(CollisionIndex::new(LevelCollision {
                    deferred: Vec::new(),
                    ..collision
                }));
                let marks = Arc::new(nw_world::collision_index::NavMarkIndex::of(
                    &index, &nav_marks,
                ));
                LevelGround::new(Arc::new(world), Arc::new(index.with_bodies(mob_bodies)))
                    .with_marks(marks)
            })
            .clone()
    }

    /// The real ground of the open world: the shared [`mob_ground`] with a walk map layer of
    /// its own.
    fn real_ground() -> RealGround {
        nw_sim_core::walk_map::WalkMapGround::new(
            mob_ground(),
            nw_sim_core::walk_map::MOB_BODY,
            std::env::var_os(WALK_MAP_VARIABLE).is_some(),
        )
    }

    /// The open world's world file, the one of the shared [`mob_ground`].
    fn open_world_file() -> Arc<nw_world::WorldFile> {
        Arc::clone(mob_ground().terrain())
    }

    /// The level spawn of `world` at index `spawn` with its design AI alone: a world file of
    /// that spawn's AI (index 0), the level's AI profiles and its paths.
    fn lone_spawn(world: &nw_world::WorldFile, spawn: usize) -> nw_world::WorldFile {
        nw_world::WorldFile {
            vitals_ai: vec![world.vitals_ai[spawn].clone()],
            ai_profiles: world.ai_profiles.clone(),
            paths: world.paths.clone(),
            ..nw_world::WorldFile::default()
        }
    }

    /// The mob of vitals id `vitals_id`, shown with slice asset `slice`, at `position` of the
    /// open world with the design AI `design_ai` of its level spawn, and the real ground of that
    /// level.
    fn mob_on_real_ground(
        vitals_id: &str,
        slice: &str,
        position: [f32; 3],
        design_ai: Arc<[Option<SpawnAi>]>,
    ) -> (Mobs, RealGround) {
        let spawn = VitalsSpawn {
            vitals_id: lowercase_crc32(vitals_id),
            level: TEST_LEVEL,
            position,
            ..VitalsSpawn::default()
        };
        (
            designed_retail_mobs(vec![spawn], &[(vitals_id, asset(slice))], design_ai),
            real_ground(),
        )
    }

    /// A player on the real ground at `distance_m` from Janszoon's spawn, toward `bearing_rad`.
    fn player_near_janszoon(ground: &RealGround, distance_m: f32, bearing_rad: f32) -> Seen {
        let x = JANSZOON_SPAWN[0] + distance_m * bearing_rad.cos();
        let y = JANSZOON_SPAWN[1] + distance_m * bearing_rad.sin();
        Seen {
            entity: PLAYER,
            position: Position {
                x,
                y,
                z: ground.height_at(x, y).unwrap_or(JANSZOON_SPAWN[2]),
            },
        }
    }

    #[test]
    fn janszoon_walks_home_over_la_roussette_after_a_chase() {
        // Live 2026-10-29 (run 6), on the real ground: Janszoon chased the player from his spawn
        // toward (7086, 3179) and stood where the chase ended: his spawn is 2.3 m above that
        // place, beyond `ResetToHome`'s 2 m vertical threshold.
        const AWAY: [f32; 2] = [7086.0, 3179.0];
        const AGGRO_MS: u64 = 3_000;
        const RUN_UNTIL_MS: u64 = 16_000;
        const AFTER_MS: u64 = 60_000;
        const PLAYER_SPEED_MPS: f32 = 4.5;
        const FIRST_STEP_M: f32 = 2.0;
        let (mut mobs, ground) = janszoon_on_real_ground();
        let home = at(&mobs, 0);
        let bearing = (AWAY[1] - JANSZOON_SPAWN[1]).atan2(AWAY[0] - JANSZOON_SPAWN[0]);
        let mut farthest: f32 = 0.0;
        let mut nearest = f32::INFINITY;
        let mut fragments = Vec::new();
        let mut serial = None;
        for now in (0..RUN_UNTIL_MS + AFTER_MS).step_by(TICK_MS as usize) {
            // Seconds of a test run.
            #[allow(clippy::cast_precision_loss)]
            let run_m =
                FIRST_STEP_M + PLAYER_SPEED_MPS * now.saturating_sub(AGGRO_MS) as f32 / 1_000.0;
            let player = player_near_janszoon(&ground, run_m, bearing);
            let seen: &[Seen] = if now < RUN_UNTIL_MS { &[player] } else { &[] };
            mobs.tick(seen, now, &ground, 1);
            let off = at(&mobs, 0).horizontal_distance(home);
            farthest = farthest.max(off);
            if now >= RUN_UNTIL_MS {
                nearest = nearest.min(off);
            }
            played(&mobs, mob_entity(0), &mut serial, &mut fragments);
        }
        let stays = at(&mobs, 0).horizontal_distance(home);
        assert!(farthest > 20.0, "he chased: {farthest}; {fragments:?}");
        assert!(
            nearest < 2.0,
            "home: {nearest} m from spawn, farthest {farthest}; {fragments:?}"
        );
        assert!(
            stays < AMBIENT_WALK_M,
            "he stays near home: {stays} m; {fragments:?}"
        );
    }

    #[test]
    fn janszoon_keeps_a_player_who_leads_him_downhill_inside_his_leash() {
        // Live 2026-10-31: the player led Janszoon toward (7075.4, 3155.1); he reset 25.5 m
        // from his waypoint and 2.1 m below it with the player 1.3 m away and reachable (tree
        // node 154, `CheckWaypointDistanceLeash`), his `CombatLeashDistance` 45 m.
        const TOWARD: [f32; 2] = [7075.4, 3155.1];
        const LEAD_M: f32 = 1.5;
        const WALK_MPS: f32 = 2.0;
        const OUT_M: f32 = 30.0;
        const HOLD_MS: u64 = 10_000;
        // His spawn's route of the real level: three points by his spawn, 41.9 to 42.5 m high.
        let world = open_world_file();
        let spawn = world
            .vitals
            .iter()
            .position(|vitals| {
                (vitals.position[0] - JANSZOON_SPAWN[0])
                    .hypot(vitals.position[1] - JANSZOON_SPAWN[1])
                    < JANSZOON_SPAWN_MATCH_M
            })
            .expect("his spawn");
        let world = lone_spawn(&world, spawn);
        let ai = MobAi::new(retail_data(), AiRates::default(), LookAssets::default());
        let (mut mobs, ground) = mob_on_real_ground(
            JANSZOON_ID,
            JANSZOON,
            JANSZOON_SPAWN,
            crate::mob_ai::resolve_ai(&world, &ai),
        );
        let route = world.vitals_ai[0]
            .path
            .as_ref()
            .and_then(|path| world.paths.get(path))
            .expect("his route");
        let waypoint_z = route
            .points
            .iter()
            .map(|point| point[2])
            .fold(f32::MIN, f32::max);
        let home = at(&mobs, 0);
        let bearing = (TOWARD[1] - JANSZOON_SPAWN[1]).atan2(TOWARD[0] - JANSZOON_SPAWN[0]);
        let mut trace = (None, Vec::new());
        let close = in_front_of_janszoon(&mobs, &ground, JANSZOON_IN_FACE_M);
        run_janszoon(
            &mut mobs,
            &ground,
            |_| Some(close),
            (0, JANSZOON_AGGRO_MS),
            &mut trace,
        );
        assert_eq!(mobs.target(mob_entity(0)), Some(PLAYER), "aggro");
        let walk_ms = (OUT_M / WALK_MPS * 1_000.0) as u64;
        let mut lowest: f32 = 0.0;
        for now in
            (JANSZOON_AGGRO_MS..JANSZOON_AGGRO_MS + walk_ms + HOLD_MS).step_by(TICK_MS as usize)
        {
            // Seconds of a test run.
            #[allow(clippy::cast_precision_loss)]
            let walked =
                (WALK_MPS * now.saturating_sub(JANSZOON_AGGRO_MS) as f32 / 1_000.0).min(OUT_M);
            let player = player_near_janszoon(&ground, walked + LEAD_M, bearing);
            mobs.tick(&[player], now, &ground, 1);
            played(&mobs, mob_entity(0), &mut trace.0, &mut trace.1);
            lowest = lowest.min(at(&mobs, 0).z - waypoint_z);
            assert_eq!(
                mobs.target(mob_entity(0)),
                Some(PLAYER),
                "kept at {now} ms, {} m from home, {} m off its height; {:?}",
                at(&mobs, 0).horizontal_distance(home),
                at(&mobs, 0).z - home.z,
                trace.1
            );
        }
        assert!(
            at(&mobs, 0).horizontal_distance(home) > 20.0,
            "he followed: {:?}",
            trace.1
        );
        assert!(
            lowest < -2.0,
            "the chase went more than 2 m below home: {lowest}"
        );
    }

    #[test]
    fn the_beach_sword_sailor_walks_home_from_every_side() {
        // Hunt test 2026-10-31 (1 run of 4): the named sword sailor of spawn `575fea06` (the
        // crc of its vitals id) stood 18.7 m from its spawn and reset every 2.8 s for minutes
        // without a step home. It is drawn out on each bearing, then the player leaves: it walks
        // home. Or the player stays beside it and hits it every second as a hunt bot does: it
        // keeps fighting, since its slice's `CombatLeashDistance` is 50 m (the leash of its
        // tree's `DistanceLeash`) and a mob never drops a target that stands beside it inside
        // its leash (player rule 2026-11-12).
        const SAILOR_ID: &str = "Corrupted_Sailor_1H_Sword_Named_00";
        const SAILOR: &str = "9cdc9dfea35f575fadc0fca2f7f0d29b";
        const SPAWN_XY: [f32; 2] = [7170.98, 3146.57];
        const SPAWN_MATCH_M: f32 = 3.0;
        const OUT_M: f32 = 18.7;
        const LEAD_M: f32 = 1.5;
        const WALK_MPS: f32 = 3.0;
        const AFTER_MS: u64 = 90_000;
        const BEARINGS: u16 = 8;
        const HOME_M: f32 = 3.0;
        const HIT_EVERY_MS: u64 = 1_000;
        /// The slice's `CombatLeashDistance` (`corrupted_sailor_1h_sword`).
        const COMBAT_LEASH_M: f32 = 50.0;
        let world = open_world_file();
        let spawn = world
            .vitals
            .iter()
            .position(|vitals| {
                vitals.vitals_id == lowercase_crc32(SAILOR_ID)
                    && (vitals.position[0] - SPAWN_XY[0]).hypot(vitals.position[1] - SPAWN_XY[1])
                        < SPAWN_MATCH_M
            })
            .expect("its spawn");
        let position = world.vitals[spawn].position;
        let world = lone_spawn(&world, spawn);
        let ai = MobAi::new(retail_data(), AiRates::default(), LookAssets::default());
        let design_ai = crate::mob_ai::resolve_ai(&world, &ai);
        let mut stuck = Vec::new();
        for (stay, step) in [false, true]
            .into_iter()
            .flat_map(|stay| (0..BEARINGS).map(move |step| (stay, step)))
        {
            let bearing = std::f32::consts::TAU * f32::from(step) / f32::from(BEARINGS);
            let (mut mobs, ground) =
                mob_on_real_ground(SAILOR_ID, SAILOR, position, Arc::clone(&design_ai));
            let home = at(&mobs, 0);
            let mut trace = (None, Vec::new());
            let close = in_front_of_janszoon(&mobs, &ground, JANSZOON_IN_FACE_M);
            run_janszoon(
                &mut mobs,
                &ground,
                |_| Some(close),
                (0, JANSZOON_AGGRO_MS),
                &mut trace,
            );
            if mobs.target(mob_entity(0)) != Some(PLAYER) {
                stuck.push(format!(
                    "bearing {bearing}, player stays {stay}: no aggro {:?}",
                    trace.1
                ));
                continue;
            }
            let walk_ms = (OUT_M / WALK_MPS * 1_000.0) as u64;
            let mut now = JANSZOON_AGGRO_MS;
            while now < JANSZOON_AGGRO_MS + walk_ms
                && at(&mobs, 0).horizontal_distance(home) < OUT_M
            {
                // Seconds of a test run.
                #[allow(clippy::cast_precision_loss)]
                let walked = WALK_MPS * now.saturating_sub(JANSZOON_AGGRO_MS) as f32 / 1_000.0;
                let x = home.x + (walked + LEAD_M) * bearing.cos();
                let y = home.y + (walked + LEAD_M) * bearing.sin();
                let player = Seen {
                    entity: PLAYER,
                    position: Position {
                        x,
                        y,
                        z: ground.height_at(x, y).unwrap_or(home.z),
                    },
                };
                mobs.tick(&[player], now, &ground, 1);
                played(&mobs, mob_entity(0), &mut trace.0, &mut trace.1);
                now += TICK_MS;
            }
            let out = at(&mobs, 0);
            let mut nearest = out.horizontal_distance(home);
            // A player who stays stands where the walk out ended, beside the mob. (Placed again
            // beside the mob at every tick, the player went on leading it: since the mobs move by
            // the root motion of their attacks, it followed such a player attack by attack, past
            // its leash, 49.7 m from home on bearing 3/4 of a turn.)
            let beside = {
                let (x, y) = (
                    out.x + LEAD_M * bearing.cos(),
                    out.y + LEAD_M * bearing.sin(),
                );
                Seen {
                    entity: PLAYER,
                    position: Position {
                        x,
                        y,
                        z: ground.height_at(x, y).unwrap_or(out.z),
                    },
                }
            };
            for later in (now..now + AFTER_MS).step_by(TICK_MS as usize) {
                let seen: Vec<Seen> = if stay { vec![beside] } else { Vec::new() };
                if stay && later % HIT_EVERY_MS < TICK_MS {
                    mobs.provoke(mob_entity(0), PLAYER, later);
                }
                mobs.tick(&seen, later, &ground, 1);
                played(&mobs, mob_entity(0), &mut trace.0, &mut trace.1);
                nearest = nearest.min(at(&mobs, 0).horizontal_distance(home));
            }
            let fights_on = mobs.target(mob_entity(0)) == Some(PLAYER)
                && at(&mobs, 0).horizontal_distance(home) <= COMBAT_LEASH_M;
            if stay && !fights_on {
                stuck.push(format!(
                    "bearing {bearing}: dropped the player beside it, target {:?}, {} m from home; {:?}",
                    mobs.target(mob_entity(0)),
                    at(&mobs, 0).horizontal_distance(home),
                    trace.1.iter().rev().take(20).collect::<Vec<_>>()
                ));
            }
            if !stay && nearest > HOME_M {
                stuck.push(format!(
                    "bearing {bearing}, player stays {stay}: out at ({}, {}, {}) {} m, nearest home {nearest} m, now ({}, {}, {}); {:?}",
                    out.x,
                    out.y,
                    out.z,
                    out.horizontal_distance(home),
                    at(&mobs, 0).x,
                    at(&mobs, 0).y,
                    at(&mobs, 0).z,
                    trace.1.iter().rev().take(20).collect::<Vec<_>>()
                ));
            }
        }
        assert!(stuck.is_empty(), "{stuck:#?}");
    }

    /// The Quartermaster of "A Most Mysterious Tablet" at its spawn in the cannon room, on the
    /// live mobs' ground, with the design overrides of its spawn.
    fn quartermaster() -> (Mobs, RealGround, Position) {
        const ID: &str = "Undead_Berserker_Named_12MB10";
        const ASSET: &str = "465680915d0c5efc985422702159aa2b";
        const SPAWN_XY: [f32; 2] = [7828.0, 3578.0];
        mob_at_spawn(ID, ASSET, SPAWN_XY)
    }

    /// The open world's mob of vitals id `id` whose spawn is at `spawn_xy`, shown with slice
    /// asset `asset`, on the live mobs' ground, with the design overrides of its spawn; and
    /// where it stands.
    fn mob_at_spawn(id: &str, asset: &str, spawn_xy: [f32; 2]) -> (Mobs, RealGround, Position) {
        let (position, design_ai) = open_world_spawn(id, spawn_xy);
        let (mobs, ground) = mob_on_real_ground(id, asset, position, design_ai);
        let home = at(&mobs, 0);
        (mobs, ground, home)
    }

    #[test]
    fn a_patrol_wolf_below_its_route_point_ends_its_reset_and_takes_hits_again() {
        // Live 2026-12-10 (sim-3, 14:45:07 to 14:47:12): this wolf chased a player east, lost
        // him, and walked back to its route point p0 (7499, 3654). It stood 0.39 m from the
        // point and 3.55 m below the point's 107.03 m: its `ResetToHome` started again every
        // 2.4 s for minutes, and a player beside it never hit it.
        const ID: &str = "Wolf_Timber_12MB10c";
        const ASSET: &str = "788f1837bcd758efaa07bd0362374253";
        const SPAWN_XY: [f32; 2] = [7504.0, 3658.0];
        chase_then_lose_ends_the_reset(ID, ASSET, SPAWN_XY);
    }

    #[test]
    fn a_patrol_wolf_that_stops_short_of_its_route_point_ends_its_reset() {
        // Live 2026-12-10 (21:30:49 to 21:31:11 and on): after a fight with a hunt bot this
        // wolf walked home to its route point p0 (10754.63, 7128.30) and stood 0.53 m from it.
        // `ResetToHome` enters beyond 0.5 m and its walk arrives within 0.2 m: the reset
        // started again every 2.4 s.
        const ID: &str = "Wolf_Elemental_Earth_51";
        const ASSET: &str = "f0c23b85f7125005a8aae7f73ac214ff";
        const SPAWN_XY: [f32; 2] = [10755.843, 7123.447];
        chase_then_lose_ends_the_reset(ID, ASSET, SPAWN_XY);
    }

    #[test]
    fn a_ghost_beside_its_route_point_ends_its_reset() {
        // Live 2026-12-10 (21:59:26 to 22:00:13): this ghost walked home after a fight with a
        // hunt bot and stood at `STOOD`, 0.51 m from its route point p4. Its `ResetToHome`
        // (node 162) enters beyond 0.5 m and picks up to 0.5 m from the point toward the mob;
        // with the 0.5 m arrival of its `RunToTarget` config every pick was reached at once,
        // the ghost never moved, and its reset started again 18 times. The node's own arrival
        // is 0.2 m.
        const ID: &str = "Ghost";
        const ASSET: &str = "ff3e23b0ae8c5f5bb8dd0129511ae5b6";
        const SPAWN_XY: [f32; 2] = [9997.439, 3229.8333];
        /// Its route point p4, where it walked home to.
        const POINT: usize = 4;
        const STOOD: Position = Position {
            x: 9997.896,
            y: 3221.591,
            z: 165.878,
        };
        /// The player it fights, and then forgets (a player who leaves the sim).
        const LEAVES_MS: u64 = 300;
        /// A player who keeps it awake, far out of its fight.
        const WATCHER_M: f32 = 60.0;
        const WATCHER: u64 = PLAYER + 1;
        const RUN_MS: u64 = 20_000;
        /// One reset, and at most one more after a pick that its 0.2 m reaches at once.
        const MAX_RESETS: u32 = 2;
        let (position, design_ai) = open_world_spawn(ID, SPAWN_XY);
        let mut spawn_ai = design_ai[0].clone().expect("its design AI");
        let mut route = (*spawn_ai.route.clone().expect("its route")).clone();
        // It walks to p4 first, as it did then.
        route.points.rotate_left(POINT);
        spawn_ai.route = Some(Arc::new(route));
        let (mut mobs, ground) =
            mob_on_real_ground(ID, ASSET, position, Arc::from(vec![Some(spawn_ai)]));
        let ghost = mob_entity(0);
        mobs.live.get_mut(&0).expect("the ghost").position = STOOD;
        let beside = Seen {
            entity: PLAYER,
            position: Position {
                x: STOOD.x + 1.0,
                ..STOOD
            },
        };
        let watcher = Seen {
            entity: WATCHER,
            position: Position {
                x: STOOD.x + WATCHER_M,
                ..STOOD
            },
        };
        let mut resets = 0;
        let mut was_returning = false;
        for now in (0..RUN_MS).step_by(TICK_MS as usize) {
            if now == 0 {
                mobs.provoke(ghost, PLAYER, now);
            }
            if now == LEAVES_MS {
                mobs.forget(PLAYER);
            }
            let seen = if now < LEAVES_MS {
                vec![beside, watcher]
            } else {
                vec![watcher]
            };
            mobs.tick(&seen, now, &ground, 1);
            let returning = mobs
                .awake_states()
                .find(|(entity, _, _)| *entity == ghost)
                .is_some_and(|(_, _, state)| state.returning);
            if returning && !was_returning {
                resets += 1;
            }
            was_returning = returning;
        }
        assert!(
            resets <= MAX_RESETS && !was_returning,
            "{resets} resets, still returning {was_returning}; it stands at {:?}",
            at(&mobs, 0)
        );
    }

    #[test]
    #[ignore = "sweep of every patrol mob; run on purpose with --ignored"]
    fn zz_sweep_patrol_resets() {
        let started = Instant::now();
        let layout = nw_content::layout::repo_layout();
        let world = open_world_file();
        let bundle = nw_content::ContentBundle::load(&layout).expect("the content bundle");
        let prefabs = nw_content::mob_prefabs::MobPrefabs::load(&layout).expect("prefabs");
        let looks: LookAssets = prefabs.default_assets().collect();
        let ai = Arc::new(MobAi::new(retail_data(), AiRates::default(), looks));
        let resolved = crate::mob_ai::resolve_ai(&world, &ai);
        let picked: Vec<usize> = (0..world.vitals.len())
            .filter(|index| {
                !world.vitals[*index].is_encounter
                    && resolved[*index]
                        .as_ref()
                        .is_some_and(|spawn| spawn.route.is_some())
            })
            .collect();
        let env_number = |name: &str, default: usize| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        let (parts, part) = (env_number("SWEEP_PARTS", 1), env_number("SWEEP_PART", 0));
        let picked: Vec<usize> = picked.into_iter().skip(part).step_by(parts).collect();
        eprintln!("SWEEP part {part} of {parts}");
        let spawns: Vec<VitalsSpawn> = picked
            .iter()
            .map(|index| world.vitals[*index].clone())
            .collect();
        let design: Arc<[Option<SpawnAi>]> = picked
            .iter()
            .map(|index| resolved[*index].clone())
            .collect();
        let config = crate::config::tests::committed();
        let data =
            Arc::new(CombatData::from_tables(&bundle.tables, &config.combat.rows()).expect("rows"));
        let combat = config.combat_settings(data, spawns.clone().into(), ai);
        let mut mobs = Mobs::new(spawns.clone().into(), &combat);
        mobs.set_ai(design);
        mobs.set_cells(every);
        const BASE: u64 = 1_000_000;
        const RUN_UNTIL_MS: u64 = 12_000;
        const AFTER_MS: u64 = 60_000;
        const SETTLED_MS: u64 = 20_000;
        const SWEEP_THREADS: usize = 16;
        const SEARCH_PROBES: usize = 40;
        const SEARCH_AHEAD_M: f32 = 12.0;
        const PROBE_RADIUS_M: f32 = 0.5;
        let ground = Arc::new(real_ground());
        // the live sim searches mob ways off the tick (`SimWorld::search_paths_off_tick`)
        mobs.search_paths_off_tick(
            Arc::clone(&ground) as Arc<dyn Ground + Send + Sync>,
            SWEEP_THREADS,
        )
        .expect("the path pool");
        eprintln!(
            "SWEEP {} patrol spawns, setup {:?}",
            picked.len(),
            started.elapsed()
        );
        let mut search_ms: Vec<f64> = Vec::new();
        for home in (0..picked.len().min(SEARCH_PROBES)).map(|i| at(&mobs, i as u32)) {
            let to = Position {
                x: home.x + SEARCH_AHEAD_M,
                ..home
            };
            let one = Instant::now();
            let _ =
                nw_sim_core::way_search::find_path(&*ground, home, to, None, PROBE_RADIUS_M, false);
            search_ms.push(one.elapsed().as_secs_f64() * 1_000.0);
        }
        search_ms.sort_by(f64::total_cmp);
        if let (Some(first), Some(last)) = (search_ms.first(), search_ms.last()) {
            eprintln!(
                "SWEEP search ms: {} searches, min {first:.1} median {:.1} max {last:.1}",
                search_ms.len(),
                search_ms[search_ms.len() / 2]
            );
        }
        let homes: Vec<Position> = (0..spawns.len()).map(|i| at(&mobs, i as u32)).collect();
        for (i, _) in homes.iter().enumerate() {
            mobs.provoke(mob_entity(i as u32), BASE + i as u64, 0);
        }
        let end_ms = RUN_UNTIL_MS + AFTER_MS;
        let mut chased = vec![false; homes.len()];
        let mut stuck_ms = vec![0u64; homes.len()];
        // real time, as live: the path pool answers in wall time
        let run_started = Instant::now();
        for now in (0..end_ms).step_by(TICK_MS as usize) {
            if let Some(wait) =
                std::time::Duration::from_millis(now).checked_sub(run_started.elapsed())
            {
                std::thread::sleep(wait);
            }
            let seen: Vec<Seen> = if now < RUN_UNTIL_MS {
                homes
                    .iter()
                    .enumerate()
                    .map(|(i, home)| {
                        let x = home.x + 3.0 + 6.0 * now as f32 / 1_000.0;
                        Seen {
                            entity: BASE + i as u64,
                            position: Position {
                                x,
                                y: home.y,
                                z: ground.height_at(x, home.y).unwrap_or(home.z),
                            },
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            mobs.tick(&seen, now, &*ground, SWEEP_THREADS);
            if now % 6_000 < TICK_MS {
                eprintln!("SWEEP at {now} ms, {:?}", started.elapsed());
            }
            for (entity, _, state) in mobs.awake_states() {
                let Some(i) = spawn_index(entity) else {
                    continue;
                };
                let i = i as usize;
                if i >= homes.len() {
                    continue;
                }
                chased[i] |= mobs.target(entity).is_some();
                if state.returning && now >= end_ms - SETTLED_MS {
                    stuck_ms[i] += TICK_MS;
                }
            }
        }
        let mut bad = 0;
        for i in 0..homes.len() {
            let stands = at(&mobs, i as u32);
            let hurt = mobs.hurt(mob_entity(i as u32), BASE, stands, 1, end_ms);
            if stuck_ms[i] > 0 || !hurt {
                bad += 1;
                eprintln!(
                    "SWEEP BAD spawn {} vitals {} chased {} stuck_ms {} hurt {hurt} home {:?} stands {:?}",
                    picked[i], spawns[i].vitals_id, chased[i], stuck_ms[i], homes[i], stands
                );
            }
        }
        eprintln!(
            "SWEEP done: {} mobs, {} chased, {bad} bad, {:?}",
            homes.len(),
            chased.iter().filter(|c| **c).count(),
            started.elapsed()
        );
    }

    /// The open world's mob of vitals id `id` whose spawn is at `spawn_xy` (slice asset
    /// `asset`, the design AI of its spawn) chases a player who runs east out of its reach. Its
    /// reset is over long before the run ends, and a hit then counts.
    fn chase_then_lose_ends_the_reset(id: &str, asset: &str, spawn_xy: [f32; 2]) {
        const PLAYER_START_M: f32 = 3.0;
        const PLAYER_SPEED_MPS: f32 = 6.0;
        const RUN_UNTIL_MS: u64 = 12_000;
        const AFTER_MS: u64 = 60_000;
        /// The last part of the run, when its walk home and its reset are long over.
        const SETTLED_MS: u64 = 20_000;
        let (mut mobs, ground, home) = mob_at_spawn(id, asset, spawn_xy);
        let mob = mob_entity(0);
        let player_at = |now: u64| {
            // Metres of a test run.
            #[allow(clippy::cast_precision_loss)]
            let x = home.x + PLAYER_START_M + PLAYER_SPEED_MPS * now as f32 / 1_000.0;
            Seen {
                entity: PLAYER,
                position: Position {
                    x,
                    y: home.y,
                    z: ground.height_at(x, home.y).unwrap_or(home.z),
                },
            }
        };
        mobs.provoke(mob, PLAYER, 0);
        let mut chased = false;
        let mut returning_ms = 0;
        let mut fragments = Vec::new();
        let mut serial = None;
        let end_ms = RUN_UNTIL_MS + AFTER_MS;
        for now in (0..end_ms).step_by(TICK_MS as usize) {
            let seen: &[Seen] = if now < RUN_UNTIL_MS {
                &[player_at(now)]
            } else {
                &[]
            };
            mobs.tick(seen, now, &ground, 1);
            chased |= mobs.target(mob) == Some(PLAYER);
            let returning = mobs
                .awake_states()
                .find(|(entity, _, _)| *entity == mob)
                .is_some_and(|(_, _, state)| state.returning);
            if returning && now >= end_ms - SETTLED_MS {
                returning_ms += TICK_MS;
            }
            played(&mobs, mob, &mut serial, &mut fragments);
        }
        let stands = at(&mobs, 0);
        assert!(chased, "it fought the player; {fragments:?}");
        assert_eq!(
            returning_ms, 0,
            "no reset in the last {SETTLED_MS} ms: it stands at {stands:?}; {fragments:?}"
        );
        assert!(
            mobs.hurt(mob, PLAYER, stands, 1, end_ms),
            "a hit counts; it stands at {stands:?}"
        );
    }

    /// The level spawn of the open world's mob of vitals id `id` whose spawn is at `spawn_xy`:
    /// its position, and the design AI of that spawn alone (index 0).
    fn open_world_spawn(id: &str, spawn_xy: [f32; 2]) -> ([f32; 3], Arc<[Option<SpawnAi>]>) {
        const SPAWN_MATCH_M: f32 = 1.0;
        let world = open_world_file();
        let spawn = world
            .vitals
            .iter()
            .position(|vitals| {
                vitals.vitals_id == lowercase_crc32(id)
                    && (vitals.position[0] - spawn_xy[0]).hypot(vitals.position[1] - spawn_xy[1])
                        < SPAWN_MATCH_M
            })
            .expect("its spawn");
        let position = world.vitals[spawn].position;
        let world = lone_spawn(&world, spawn);
        let ai = MobAi::new(retail_data(), AiRates::default(), LookAssets::default());
        (position, crate::mob_ai::resolve_ai(&world, &ai))
    }

    /// Makes a mob of vitals kind `name`, shown with slice asset `hex`, at `position` among
    /// `mobs` with the design AI `design_ai` of a level spawn (its profile, its path), as that
    /// spawn makes it: its entity; `None` without its rows.
    fn spawn_with_design_ai(
        mobs: &mut Mobs,
        name: &str,
        hex: &str,
        position: [f32; 3],
        design_ai: Option<SpawnAi>,
    ) -> Option<u64> {
        mobs.spawn_gm(
            VitalsSpawn {
                vitals_id: lowercase_crc32(name),
                level: TEST_LEVEL,
                position,
                ..VitalsSpawn::default()
            },
            design_ai,
            Some(asset(hex)),
        )
    }

    /// The Quartermaster fights a player beside it on every side, in its room, as retail (VM
    /// 2026-11-12: it turned or stabbed once and then stood; retail it hit a player 0.99 to 1.31 m
    /// away eight times in 21 s, `12a_msq_08_destroyrune` ledger 108,777 to 130,076 ms).
    #[test]
    fn the_quartermaster_fights_a_player_beside_it_on_every_side() {
        const RUN_MS: u64 = 20_000;
        /// Half the retail rate of eight hits in 21 s.
        const MIN_STRIKES: usize = 4;
        const DISTANCES_M: [f32; 3] = [1.0, 2.0, 3.0];
        const BEARINGS: u16 = 4;
        let mut idle = Vec::new();
        for distance in DISTANCES_M {
            for step in 0..BEARINGS {
                let bearing = std::f32::consts::TAU * f32::from(step) / f32::from(BEARINGS);
                let (mut mobs, ground, home) = quartermaster();
                let (x, y) = (
                    home.x + distance * bearing.cos(),
                    home.y + distance * bearing.sin(),
                );
                let player = Seen {
                    entity: PLAYER,
                    position: Position {
                        x,
                        y,
                        z: ground.height_at(x, y).unwrap_or(home.z),
                    },
                };
                mobs.provoke(mob_entity(0), PLAYER, 0);
                let mut trace = (None, Vec::new());
                let mut strikes = 0;
                for now in (0..RUN_MS).step_by(TICK_MS as usize) {
                    strikes += mobs.tick(&[player], now, &ground, 1).len();
                    played(&mobs, mob_entity(0), &mut trace.0, &mut trace.1);
                }
                if strikes < MIN_STRIKES || mobs.target(mob_entity(0)) != Some(PLAYER) {
                    idle.push(format!(
                        "{distance} m, bearing {step}: {strikes} strikes, target {:?}, {:?}",
                        mobs.target(mob_entity(0)),
                        trace.1
                    ));
                }
            }
        }
        assert!(idle.is_empty(), "{idle:#?}");
    }

    /// The undead pistoleer of "A Most Mysterious Tablet" fights a player beside it with its
    /// shots and its bash, and shoots a player farther away (retail: MSQ5-lv25 ledger, a
    /// pistoleer shot a player 1 m away every 1 to 2 s from 417,492 to 426,024 ms; retail shots
    /// came from 1.0 to 42.9 m over ten fights of the MSQ ledgers).
    #[test]
    fn the_tablet_pistoleer_shoots_near_and_far() {
        const ID: &str = "Undead_Pistoleer_12MB10";
        const ASSET: &str = "1adf682a75025ad5bded41a6d3137727";
        const SPAWN_XY: [f32; 2] = [7810.0, 3628.0];
        const RUN_MS: u64 = 20_000;
        /// Beside the player: at least one attack in five seconds, a fraction of retail's.
        const MIN_STRIKES: usize = 4;
        /// Farther away: retail shot three times in 14.5 s from 4 to 18 m (MSQ5-lv25 ledger,
        /// 627,518 to 641,984 ms).
        const MIN_FAR_SHOTS: usize = 2;
        const DISTANCES_M: [f32; 4] = [0.5, 2.0, 7.5, 12.0];
        const SHOOTS_FROM_M: f32 = 7.0;
        let mut idle = Vec::new();
        for distance in DISTANCES_M {
            let (mut mobs, ground, home) = mob_at_spawn(ID, ASSET, SPAWN_XY);
            let (x, y) = (home.x, home.y + distance);
            let player = Seen {
                entity: PLAYER,
                position: Position {
                    x,
                    y,
                    z: ground.height_at(x, y).unwrap_or(home.z),
                },
            };
            mobs.provoke(mob_entity(0), PLAYER, 0);
            let mut trace = (None, Vec::new());
            let (mut strikes, mut shots) = (0, 0);
            for now in (0..RUN_MS).step_by(TICK_MS as usize) {
                for hit in mobs.tick(&[player], now, &ground, 1) {
                    strikes += 1;
                    shots += usize::from(hit.strike.is_some_and(|strike| strike.ranged.is_some()));
                }
                played(&mobs, mob_entity(0), &mut trace.0, &mut trace.1);
            }
            let short = if distance > SHOOTS_FROM_M {
                shots < MIN_FAR_SHOTS
            } else {
                strikes < MIN_STRIKES
            };
            if short {
                idle.push(format!(
                    "{distance} m: {strikes} strikes, {shots} shots, {:?}",
                    trace.1
                ));
            }
        }
        assert!(idle.is_empty(), "{idle:#?}");
    }

    /// A grenadier of the beach camps throws at a player some metres away. Live 2026-11-26
    /// 00:20:26 (and 2026-11-24 06:12:13): its tree picked `Drowned_Miner_Throw` every 3 s and
    /// the task ended in the same tick, with no throw: every throw fragment of its animation
    /// database needs the tag `Torch_OH`, which only its torch's `OffHandMannequinTag` gives.
    #[test]
    fn a_beach_grenadier_throws_at_a_player_some_metres_away() {
        const ID: &str = "Corrupted_Sailor_Miner";
        const ASSET: &str = "39a5253b58d1517c8cd67b7a6b77fbb0";
        const THROW: &str = "Drowned_Miner_Throw";
        const DISTANCE_M: f32 = 7.5;
        const RUN_MS: u64 = 20_000;
        let spawn = open_world_file()
            .vitals
            .iter()
            .find(|vitals| vitals.vitals_id == lowercase_crc32(ID))
            .map(|vitals| [vitals.position[0], vitals.position[1]])
            .expect("a spawn of the grenadier");
        let (mut mobs, ground, home) = mob_at_spawn(ID, ASSET, spawn);
        let (x, y) = (home.x, home.y + DISTANCE_M);
        let player = Seen {
            entity: PLAYER,
            position: Position {
                x,
                y,
                z: ground.height_at(x, y).unwrap_or(home.z),
            },
        };
        mobs.provoke(mob_entity(0), PLAYER, 0);
        let mut trace = (None, Vec::new());
        let mut shots = 0;
        for now in (0..RUN_MS).step_by(TICK_MS as usize) {
            for hit in mobs.tick(&[player], now, &ground, 1) {
                shots += usize::from(hit.strike.is_some_and(|strike| strike.ranged.is_some()));
            }
            played(&mobs, mob_entity(0), &mut trace.0, &mut trace.1);
        }
        assert!(
            trace.1.iter().any(|fragment| fragment == THROW),
            "it plays its throw: {:?}",
            trace.1
        );
        assert!(shots > 0, "its throw is a shot: {:?}", trace.1);
    }

    /// A player on the real ground `distance_m` in front of Janszoon (yaw 0 faces +y).
    fn in_front_of_janszoon(mobs: &Mobs, ground: &RealGround, distance_m: f32) -> Seen {
        let here = at(mobs, 0);
        let yaw = mobs.tree(mob_entity(0)).expect("tree mob").yaw();
        let x = here.x - distance_m * yaw.sin();
        let y = here.y + distance_m * yaw.cos();
        Seen {
            entity: PLAYER,
            position: Position {
                x,
                y,
                z: ground.height_at(x, y).unwrap_or(here.z),
            },
        }
    }

    /// Ticks Janszoon from `from_ms` to `to_ms` with `player` (none when `None`), recording
    /// the fragments he plays; the strikes of his hits.
    fn run_janszoon(
        mobs: &mut Mobs,
        ground: &RealGround,
        player: impl Fn(&Mobs) -> Option<Seen>,
        (from_ms, to_ms): (u64, u64),
        trace: &mut (Option<u32>, Vec<String>),
    ) -> Vec<crate::mob_ai::Strike> {
        let mut strikes = Vec::new();
        for now in (from_ms..to_ms).step_by(TICK_MS as usize) {
            let seen: Vec<Seen> = player(mobs).into_iter().collect();
            strikes.extend(
                mobs.tick(&seen, now, ground, 1)
                    .into_iter()
                    .filter_map(|hit| hit.strike),
            );
            played(mobs, mob_entity(0), &mut trace.0, &mut trace.1);
        }
        strikes
    }

    /// The ambient vision of his slice: 120 degrees to each side and 5 m.
    const JANSZOON_IN_FACE_M: f32 = 1.5;
    /// How long he may take to aggro on a player in his face (his tree evaluates each second).
    const JANSZOON_AGGRO_MS: u64 = 3_000;

    #[test]
    fn janszoon_aggroes_on_a_player_in_his_face_on_the_beach() {
        // Live 2026-10-30: the player stood right in front of Janszoon and he did not aggro.
        // He wanders near his spawn while alone; the player steps in front of him at each time.
        const ALONE_MS: [u64; 4] = [0, 10_000, 20_000, 40_000];
        for alone_ms in ALONE_MS {
            let (mut mobs, ground) = janszoon_on_real_ground();
            let mut trace = (None, Vec::new());
            run_janszoon(&mut mobs, &ground, |_| None, (0, alone_ms), &mut trace);
            let player = in_front_of_janszoon(&mobs, &ground, JANSZOON_IN_FACE_M);
            let window = (alone_ms, alone_ms + JANSZOON_AGGRO_MS);
            run_janszoon(&mut mobs, &ground, |_| Some(player), window, &mut trace);
            assert_eq!(
                mobs.target(mob_entity(0)),
                Some(PLAYER),
                "alone {alone_ms} ms: {:?}",
                trace.1
            );
        }
    }

    #[test]
    fn janszoon_throws_his_anchor_at_a_player_who_backs_off() {
        // Retail newchar capture 1246273 ms: Janszoon threw his anchor (`Officer_AnchorToss`)
        // at the player 8.7 m away; the stand-in tree had none (live 2026-10-30).
        const TOSS: &str = "Officer_AnchorToss";
        const RETAIL_TOSS_M: f32 = 8.7;
        const THROW_WITHIN_MS: u64 = 10_000;
        let (mut mobs, ground) = janszoon_on_real_ground();
        let mut trace = (None, Vec::new());
        let close = in_front_of_janszoon(&mobs, &ground, JANSZOON_IN_FACE_M);
        run_janszoon(
            &mut mobs,
            &ground,
            |_| Some(close),
            (0, JANSZOON_AGGRO_MS),
            &mut trace,
        );
        assert_eq!(mobs.target(mob_entity(0)), Some(PLAYER), "{:?}", trace.1);
        let away = in_front_of_janszoon(&mobs, &ground, RETAIL_TOSS_M);
        let window = (JANSZOON_AGGRO_MS, JANSZOON_AGGRO_MS + THROW_WITHIN_MS);
        let strikes = run_janszoon(&mut mobs, &ground, |_| Some(away), window, &mut trace);
        assert!(
            trace.1.iter().any(|fragment| fragment == TOSS),
            "{:?}",
            trace.1
        );
        // His own damage table holds the toss's rows: the windup's damage window, and the
        // anchor his weapon's ranged profile throws (retail: the 40 of `Anchor_Toss`).
        let row_of = |row: &str| {
            strikes
                .iter()
                .find(|strike| strike.table == "DamnedFirstMateDamageTable" && strike.row == row)
        };
        assert!(row_of("Anchor_Toss_Windup").is_some(), "{strikes:?}");
        let thrown = row_of("Anchor_Toss").and_then(|strike| strike.ranged.as_ref());
        assert_eq!(
            thrown.map(|clip| (clip.attack.as_str(), clip.slice.as_deref())),
            Some((
                "Officer_Anchor",
                Some(
                    "slices/characters/spellslices/corrupted_firstmate_anchor_projectile.dynamicslice"
                )
            )),
            "{strikes:?}"
        );
    }

    #[test]
    fn janszoon_keeps_a_player_ten_meters_away_and_aggroes_again_later() {
        // Live 2026-10-30: the player backed off about 10 yards and Janszoon gave up and ran
        // home (his combat leash is 45 m); later he did not aggro on the player in his face.
        const BACKED_OFF_M: f32 = 10.0;
        const HOLD_MS: u64 = 15_000;
        const GONE_MS: u64 = 60_000;
        const BEARINGS: u16 = 8;
        for step in 0..BEARINGS {
            let bearing = std::f32::consts::TAU * f32::from(step) / f32::from(BEARINGS);
            let (mut mobs, ground) = janszoon_on_real_ground();
            let mut trace = (None, Vec::new());
            let close = in_front_of_janszoon(&mobs, &ground, JANSZOON_IN_FACE_M);
            run_janszoon(
                &mut mobs,
                &ground,
                |_| Some(close),
                (0, JANSZOON_AGGRO_MS),
                &mut trace,
            );
            assert_eq!(mobs.target(mob_entity(0)), Some(PLAYER), "{:?}", trace.1);
            let away = player_near_janszoon(&ground, BACKED_OFF_M, bearing);
            let mut now = JANSZOON_AGGRO_MS;
            while now < JANSZOON_AGGRO_MS + HOLD_MS {
                run_janszoon(
                    &mut mobs,
                    &ground,
                    |_| Some(away),
                    (now, now + TICK_MS),
                    &mut trace,
                );
                now += TICK_MS;
                assert_eq!(
                    mobs.target(mob_entity(0)),
                    Some(PLAYER),
                    "bearing {bearing}, {now} ms: {:?}",
                    trace.1
                );
            }
            run_janszoon(
                &mut mobs,
                &ground,
                |_| None,
                (now, now + GONE_MS),
                &mut trace,
            );
            now += GONE_MS;
            let window = (now, now + JANSZOON_AGGRO_MS);
            run_janszoon(
                &mut mobs,
                &ground,
                |mobs| Some(in_front_of_janszoon(mobs, &ground, JANSZOON_IN_FACE_M)),
                window,
                &mut trace,
            );
            assert_eq!(
                mobs.target(mob_entity(0)),
                Some(PLAYER),
                "bearing {bearing}, back in his face: {:?}",
                trace.1
            );
        }
    }

    /// Run with `cargo test --release -p sim --features local-data hundred_thousand -- --ignored
    /// --nocapture`. The layout: 100,000 mobs on a square of 10 km (32 m apart) and 10,000
    /// players spread on it (100 m apart), as on the open world map (14 km): each player has a
    /// few mobs in sight, every mob a few players in its wake radius. Every mob type with a tree
    /// in Server.pak takes its turn.
    #[test]
    #[ignore = "release-mode timing of 100,000 mobs on the retail trees"]
    fn a_hundred_thousand_mobs_think_within_the_tick_budget() {
        /// The scale goal: 10,000 players and 100,000 mobs on one machine.
        const MOBS: usize = 100_000;
        const PLAYERS: usize = 10_000;
        const MOB_SPACING_M: f32 = 32.0;
        const PLAYER_SPACING_M: f32 = 100.0;
        const MOB_ROW: usize = 316;
        const PLAYER_ROW: usize = 100;
        const TICKS: u64 = 300;
        /// One server tick.
        const BUDGET: Duration = Duration::from_millis(33);
        let data = retail_data();
        let with_tree: Vec<[u8; ASSET_ID_LEN]> = data
            .creatures
            .iter()
            .filter(|creature| {
                data.archetypes[creature.archetype as usize]
                    .trees
                    .iter()
                    .any(|tree| tree.tree.is_some())
            })
            .map(|creature| creature.asset)
            .collect();
        let names: Vec<String> = (0..with_tree.len())
            .map(|index| format!("Scale_Mob_{index}"))
            .collect();
        let kinds: Vec<(&str, [u8; ASSET_ID_LEN])> = names
            .iter()
            .map(String::as_str)
            .zip(with_tree.iter().copied())
            .collect();
        let grid_at = |index: usize, row: usize, spacing: f32| {
            (
                SPAWN_X + (index % row) as f32 * spacing,
                ROW_Y_OFFSET + (index / row) as f32 * spacing,
            )
        };
        let spawns: Vec<VitalsSpawn> = (0..MOBS)
            .map(|index| {
                let (x, y) = grid_at(index, MOB_ROW, MOB_SPACING_M);
                VitalsSpawn {
                    vitals_id: lowercase_crc32(kinds[index % kinds.len()].0),
                    level: TEST_LEVEL,
                    position: [x, y, HEIGHT],
                    ..VitalsSpawn::default()
                }
            })
            .collect();
        let mut mobs = retail_mobs(spawns, &kinds);
        let players: Vec<Seen> = (0..PLAYERS)
            .map(|index| {
                let (x, y) = grid_at(index, PLAYER_ROW, PLAYER_SPACING_M);
                Seen {
                    entity: index as u64 + 1,
                    position: Position {
                        x: x + PLAYER_SPACING_M / 2.0,
                        y,
                        z: HEIGHT,
                    },
                }
            })
            .collect();
        let threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let mut worst = Duration::ZERO;
        let mut total = Duration::ZERO;
        let mut measured = 0;
        for tick_number in 0..TICKS {
            let started = Instant::now();
            mobs.tick(&players, tick_number * TICK_MS, &Flat, threads);
            let took = started.elapsed();
            // The first second wakes every mob and makes every first plan.
            if tick_number * TICK_MS >= 1_000 {
                worst = worst.max(took);
                total += took;
                measured += 1;
            }
        }
        let average = total / measured;
        let (_, counts) = mobs.snapshot();
        println!(
            "{MOBS} mobs, {PLAYERS} players, {threads} threads: tick average {average:?}, worst {worst:?}, states {counts:?} (asleep, idle, chase, attack, return, dead), tree runs {}",
            mobs.brain_runs()
        );
        assert!(average < BUDGET, "{average:?}");
    }

    /// The mobs of a retail camp walk every point of their spawner's path. Live 2026-11-23
    /// 23:15 to 23:17: the crawler of spawn (8147.5, 3528.3) and the sword skeleton of spawn
    /// (8148.3, 3517.7) walked to 0.5 m from their first point and stood there for minutes: the
    /// tree's `AdvanceWayPoint` went out four times for one arrival, and their paths have four
    /// and two points.
    #[test]
    fn the_mobs_of_a_camp_walk_every_point_of_their_path() {
        const CRAWLER_ID: &str = "Skeleton_Crawler_16";
        const CRAWLER: &str = "7b6289c864f85c1290e24bca095c9471";
        const CRAWLER_SPAWN_XY: [f32; 2] = [8147.475, 3528.3394];
        const SWORD_ID: &str = "Skeleton_1H_Sword_17";
        const SWORD: &str = "67b05bb4f09e5c119e1ea9751c161480";
        const SWORD_SPAWN_XY: [f32; 2] = [8148.3164, 3517.7197];
        const SPAWN_MATCH_M: f32 = 0.1;
        /// Past the mobs' 12 m ambient vision, inside the sim's wake radius.
        const PLAYER_AWAY_M: f32 = 40.0;
        /// The tree's `IsAgentOutsideArrivalThreshold` (0.6 m) and a step of the walk.
        const AT_POINT_M: f32 = 1.0;
        const WALK_MS: u64 = 120_000;
        for (id, slice, spawn_xy) in [
            (CRAWLER_ID, CRAWLER, CRAWLER_SPAWN_XY),
            (SWORD_ID, SWORD, SWORD_SPAWN_XY),
        ] {
            let world = open_world_file();
            let spawn = world
                .vitals
                .iter()
                .position(|vitals| {
                    (vitals.position[0] - spawn_xy[0]).hypot(vitals.position[1] - spawn_xy[1])
                        < SPAWN_MATCH_M
                })
                .expect("its spawn");
            let position = world.vitals[spawn].position;
            let world = lone_spawn(&world, spawn);
            let points = world.vitals_ai[0]
                .path
                .as_ref()
                .and_then(|path| world.paths.get(path))
                .expect("its path")
                .points
                .clone();
            let ground = real_ground();
            let mut mobs = retail_mobs(Vec::new(), &[(id, asset(slice))]);
            let ai = MobAi::new(retail_data(), AiRates::default(), LookAssets::default());
            let overrides = crate::mob_ai::resolve_ai(&world, &ai)[0].clone();
            let entity = mobs
                .spawn_gm(
                    VitalsSpawn {
                        vitals_id: lowercase_crc32(id),
                        level: TEST_LEVEL,
                        position,
                        ..VitalsSpawn::default()
                    },
                    overrides,
                    Some(asset(slice)),
                )
                .expect("spawned");
            let player = Seen {
                entity: PLAYER,
                position: Position {
                    x: position[0] + PLAYER_AWAY_M,
                    y: position[1],
                    z: position[2],
                },
            };
            let mut visited = vec![false; points.len()];
            for now in (0..WALK_MS).step_by(TICK_MS as usize) {
                mobs.tick(&[player], now, &ground, 1);
                let at = mobs.get(entity).expect("the mob").position;
                for (point, seen) in points.iter().zip(&mut visited) {
                    *seen |= (point[0] - at.x).hypot(point[1] - at.y) < AT_POINT_M;
                }
            }
            assert!(
                visited.iter().all(|seen| *seen),
                "{id} walked to each point of {points:?}: {visited:?}"
            );
        }
    }

    /// With the walk map on, the javelineer of the ruin platform takes no step onto the brick
    /// piles beside its door frame, and it still walks the platform (live 2026-11-24 00:31:43:
    /// without the map it stepped up 0.36 m and 0.40 m onto them and stood at (8129.24, 3576.76)
    /// with a solid on every line to the player).
    #[test]
    fn with_the_walk_map_a_mob_does_not_climb_the_brick_piles_of_the_ruin_platform() {
        const FROM: Position = Position {
            x: 8127.51,
            y: 3570.93,
            z: 120.92,
        };
        const ONTO_THE_BRICKS: Position = Position {
            x: 8129.24,
            y: 3576.76,
            z: 121.01,
        };
        const ALONG_THE_PLATFORM: Position = Position {
            x: 8128.3,
            y: 3566.5,
            z: 120.95,
        };
        /// The slice's `m_maxSlope` (`ancientguardian_javelineer`).
        const MAX_SLOPE_DEG: f32 = 70.0;
        // The map once, over the level's own ground (`real_ground` may hold the map already).
        let level = real_ground();
        let with_map = nw_sim_core::walk_map::WalkMapGround::new(
            level.ground(),
            nw_sim_core::walk_map::MOB_BODY,
            true,
        );
        assert_eq!(
            nw_sim_core::way_search::floor_line(
                &with_map,
                FROM,
                ONTO_THE_BRICKS,
                Some(MAX_SLOPE_DEG)
            ),
            None
        );
        assert!(
            nw_sim_core::way_search::floor_line(
                &with_map,
                FROM,
                ALONG_THE_PLATFORM,
                Some(MAX_SLOPE_DEG)
            )
            .is_some()
        );
    }

    /// With the walk map on, the javelineer of the ruin platform fights a player at places all
    /// around its platform and never stands on a place that the map closes: not on the brick
    /// piles, not behind the door frame (live 2026-11-24 00:31:43: without the map it stood
    /// there for 18 s with a solid on every line to the player).
    #[test]
    fn with_the_walk_map_the_platform_javelineer_never_stands_off_the_map() {
        const JAVELINEER_ID: &str = "AncientGuardian_Javelineer_12";
        const JAVELINEER: &str = "32711ff8f3a15609ac62ccb18246a947";
        const SPAWN: [f32; 3] = [8130.161, 3566.9536, 120.903_725];
        const PLATFORM_MIDDLE: [f32; 2] = [8128.5, 3571.0];
        const PLATFORM_Z: f32 = 121.0;
        const AROUND_M: f32 = 5.0;
        const PLACES: u16 = 12;
        const ON_PLATFORM_M: f32 = 1.0;
        const FIGHT_MS: u64 = 25_000;
        /// The longest crossing of closed places out of a pocket, ms (a walk of 2 m).
        const CROSSING_MS: u64 = 1_000;
        // The map once, over the level's own ground (`real_ground` may hold the map already).
        let level = real_ground();
        let ground = nw_sim_core::walk_map::WalkMapGround::new(
            level.ground(),
            nw_sim_core::walk_map::MOB_BODY,
            true,
        );
        let mut fights = 0;
        for place in 0..PLACES {
            let bearing = std::f32::consts::TAU * f32::from(place) / f32::from(PLACES);
            let (x, y) = (
                PLATFORM_MIDDLE[0] + AROUND_M * bearing.cos(),
                PLATFORM_MIDDLE[1] + AROUND_M * bearing.sin(),
            );
            let Some(z) = ground
                .floor_at(x, y, PLATFORM_Z)
                .filter(|floor| (floor - PLATFORM_Z).abs() <= ON_PLATFORM_M)
            else {
                continue;
            };
            let player = Seen {
                entity: PLAYER,
                position: Position { x, y, z },
            };
            let mut mobs = retail_mobs(Vec::new(), &[(JAVELINEER_ID, asset(JAVELINEER))]);
            let entity = mobs
                .spawn_gm(
                    VitalsSpawn {
                        vitals_id: lowercase_crc32(JAVELINEER_ID),
                        level: TEST_LEVEL,
                        position: SPAWN,
                        ..VitalsSpawn::default()
                    },
                    None,
                    Some(asset(JAVELINEER)),
                )
                .expect("spawned");
            let mut fought = false;
            // A mob in a pocket of the map crosses closed places on its way out
            // (`way_search::find_path`): it may be off the map for that long, not longer.
            let mut off_since = None;
            for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
                mobs.tick(&[player], now, &ground, 1);
                let at = mobs.get(entity).expect("the mob").position;
                if ground.closed_by_walk_map(at) {
                    let since = *off_since.get_or_insert(now);
                    assert!(
                        now - since <= CROSSING_MS,
                        "player at ({x:.1}, {y:.1}), {since} to {now} ms: it stands off the map at {at:?}"
                    );
                } else {
                    off_since = None;
                }
                fought |= mobs.target(entity) == Some(PLAYER);
            }
            assert!(fought, "it takes the player at ({x:.1}, {y:.1})");
            fights += 1;
        }
        assert!(fights >= 6, "player places on the platform: {fights}");
    }

    #[test]
    fn the_beach_camp_sailor_under_a_low_roof_finds_its_way_home() {
        // Live 2026-11-26 00:17:08: a sailor of the beach camp gave up a player on a raised
        // object, stood under a low roof 28.5 m from its spawn and reset every 3.5 s for
        // minutes without a step home (`ResetToHome`, `reachable=false`). The map rule refuses
        // that place (a low roof); the middle of its cell has no floor near the feet, so the map
        // judges it at the feet, closes it (2026-11-29), and a way search walks out of it.
        const STOOD: Position = Position {
            x: 7161.24,
            y: 3126.70,
            z: 42.55,
        };
        const HOME: Position = Position {
            x: 7161.87,
            y: 3155.24,
            z: 43.21,
        };
        const HOME_M: f32 = 1.0;
        // The map once, over the level's own ground (`real_ground` may hold the map already).
        let level = real_ground();
        let ground = nw_sim_core::walk_map::WalkMapGround::new(
            level.ground(),
            nw_sim_core::walk_map::MOB_BODY,
            true,
        );
        assert_eq!(
            nw_sim_core::walk_map::stands(level.ground(), STOOD, &nw_sim_core::walk_map::MOB_BODY),
            Err(nw_sim_core::walk_map::Refusal::LowRoof)
        );
        assert!(ground.closed_by_walk_map(STOOD), "the map closes the place");
        // The map gives the whole way home, on places it keeps open.
        let home = nw_sim_core::way_search::find_path(
            &ground,
            STOOD,
            HOME,
            None,
            nw_sim_core::walk_map::MOB_BODY.radius_m,
            false,
        )
        .expect("a way");
        let last = home.points.last().copied().expect("its end");
        assert!(
            home.complete && !home.off_map && last.horizontal_distance(HOME) <= HOME_M,
            "the way home ends {} m from home, complete {}",
            last.horizontal_distance(HOME),
            home.complete
        );
        assert!(
            home.points
                .iter()
                .all(|point| !ground.closed_by_walk_map(*point)),
            "the way stays on the map: {:?}",
            home.points
        );
    }

    #[test]
    fn a_mob_in_a_pocket_beside_a_crate_finds_a_way_to_its_target() {
        // Live 2026-11-26 01:57:16 to 01:58:09: a sailor of a cave stood on a thin mesh inside a
        // crate's box, a player 6.5 m away and 1.3 m higher, and its run failed 1,002 times.
        const STOOD: Position = Position {
            x: 7310.26,
            y: 2861.71,
            z: 53.38,
        };
        const PLAYER_AT: Position = Position {
            x: 7310.64,
            y: 2855.23,
            z: 54.69,
        };
        const NEARER_M: f32 = 1.0;
        let level = real_ground();
        let ground = nw_sim_core::walk_map::WalkMapGround::new(
            level.ground(),
            nw_sim_core::walk_map::MOB_BODY,
            true,
        );
        let plan = nw_sim_core::way_search::find_path(
            &ground,
            STOOD,
            PLAYER_AT,
            None,
            nw_sim_core::walk_map::MOB_BODY.radius_m,
            false,
        )
        .expect("a way");
        let end = plan.points.last().copied().expect("its end");
        assert!(
            end.horizontal_distance(PLAYER_AT) + NEARER_M < STOOD.horizontal_distance(PLAYER_AT),
            "the way leaves the place: it ends {} m from the player",
            end.horizontal_distance(PLAYER_AT)
        );
    }

    #[test]
    fn a_mob_on_a_ledge_beside_a_tree_walks_off_it_by_each_way_its_search_gives() {
        // Live 2026-11-26 17:20:04 to 17:20:20: four beach mobs stood on a ledge 2 m over the
        // sand beside a tree, the map's cells closed 0.2 m around them. Their searches gave
        // ways to a player (`reachable=true`) and 341 steps of those ways failed: seen running
        // in place for 16 s. A way that the search gives from there is one that steps of a
        // tick walk off the ledge; with no way the mob's tree is told so and it does not run.
        const STOOD: Position = Position {
            x: 7196.3115,
            y: 3105.2217,
            z: 42.8279,
        };
        /// Where the player stood and ran in those seconds.
        const PLAYER_AT: [Position; 3] = [
            Position {
                x: 7198.9346,
                y: 3103.1008,
                z: 41.5718,
            },
            Position {
                x: 7206.5,
                y: 3104.9,
                z: 39.25,
            },
            Position {
                x: 7224.2046,
                y: 3092.7559,
                z: 46.2568,
            },
        ];
        /// A run of 6 m/s over a tick of 33 ms.
        const TICK_STEP_M: f32 = 0.2;
        const STEPS: usize = 400;
        const AT_POINT_M: f32 = 0.25;
        /// A mob this far from where it stood has left the ledge.
        const AWAY_M: f32 = 2.0;
        let level = real_ground();
        let ground = nw_sim_core::walk_map::WalkMapGround::new(
            level.ground(),
            nw_sim_core::walk_map::MOB_BODY,
            true,
        );
        // A way found without the map is walked without it (`mob_ai`'s moves).
        let plain = nw_sim_core::walk_map::OffMap(&ground);
        for player in PLAYER_AT {
            let Some(plan) = nw_sim_core::way_search::find_path(
                &ground,
                STOOD,
                player,
                None,
                nw_sim_core::walk_map::MOB_BODY.radius_m,
                false,
            ) else {
                continue;
            };
            let walked: &dyn Ground = if plan.off_map { &plain } else { &ground };
            let mut at = STOOD;
            'way: for point in &plan.points {
                for _ in 0..STEPS {
                    let left = at.horizontal_distance(*point);
                    if left <= AT_POINT_M {
                        break;
                    }
                    let share = TICK_STEP_M.min(left) / left;
                    let step = Position {
                        x: at.x + (point.x - at.x) * share,
                        y: at.y + (point.y - at.y) * share,
                        z: at.z,
                    };
                    match crate::mob_ai::floor_move(walked, at, step, None) {
                        Some((stepped, _)) => at = stepped,
                        None => break 'way,
                    }
                }
            }
            let end = plan.points.last().copied().expect("its end");
            assert!(
                at.horizontal_distance(STOOD) > AWAY_M || at.horizontal_distance(end) <= AT_POINT_M,
                "player at {player:?}: it stands {} m from the ledge place, {} m from its way's end",
                at.horizontal_distance(STOOD),
                at.horizontal_distance(end)
            );
        }
    }

    #[test]
    fn a_torch_mob_on_a_deck_moves_in_on_a_player_in_steps_of_its_attack_move() {
        // Live 2026-11-26 17:19:08 to 17:19:34: a named torch mob on a wreck's deck swung 12
        // times at a player 1.7 m away and every swing was out of reach: its attack's move
        // toward the player (`Homing`, `MoveToDistance` 1) did not start.
        const MOB: Position = Position {
            x: 7164.501,
            y: 3123.713,
            z: 48.730,
        };
        const PLAYER_AT: Position = Position {
            x: 7163.0015,
            y: 3124.5305,
            z: 48.748,
        };
        /// The clip's move of 1 m over 0.5 s in a tick of 33 ms.
        const MOVE_STEP_M: f32 = 0.07;
        /// The clip's `MoveToDistance`.
        const MOVE_TO_M: f32 = 1.0;
        const STEPS: usize = 20;
        let level = real_ground();
        let ground = nw_sim_core::walk_map::WalkMapGround::new(
            level.ground(),
            nw_sim_core::walk_map::MOB_BODY,
            true,
        );
        let mut at = MOB;
        for _ in 0..STEPS {
            let left = at.horizontal_distance(PLAYER_AT);
            if left <= MOVE_TO_M {
                break;
            }
            let share = MOVE_STEP_M / left;
            let step = Position {
                x: at.x + (PLAYER_AT.x - at.x) * share,
                y: at.y + (PLAYER_AT.y - at.y) * share,
                z: at.z,
            };
            at = nw_sim_core::way_search::floor_line(&ground, at, step, None)
                .unwrap_or_else(|| panic!("a step from {at:?}"));
        }
        assert!(
            at.horizontal_distance(PLAYER_AT) <= MOVE_TO_M,
            "it moved in: it stands {} m from the player",
            at.horizontal_distance(PLAYER_AT)
        );
    }

    /// The walk map plan's gate 3, the part that needs no running stack: patrol mobs of the open
    /// world walk their spawner paths as well with the walk map as without it. Run with
    /// `cargo test -p sim --lib --features local-data patrol_mobs_walk -- --ignored --nocapture`.
    /// It prints the counts of both modes and each mob it lost. It puts the map once over the
    /// level's own ground, so `NW_TEST_WALK_MAP` does not change it (2026-12-07: over
    /// [`real_ground`], which holds the map when that variable is set, the run without the map
    /// had the map's closed places with no `closed_by_walk_map` answer, and 181 mobs walked
    /// every point instead of 184).
    ///
    /// A point counts as reached at the point or where the mob goes for it: the place of the map
    /// nearest a point that the map closes for the mob's body ([`crate::mob_ai::on_map_near`]).
    /// Observed 2026-12-07: with the kinds' wider bodies (`walk_map_kinds.tsv`), a ghost's point
    /// on a ledge moved 0.5 m, and the ghost walked to the moved place, 1.06 m from the point.
    #[test]
    #[ignore = "minutes: hundreds of real patrol mobs, twice"]
    #[allow(clippy::print_stdout)]
    fn patrol_mobs_walk_their_paths_with_the_walk_map_as_without_it() {
        const MOBS: usize = 200;
        const PLAYER_AWAY_M: f32 = 40.0;
        const AT_POINT_M: f32 = 1.0;
        const WALK_MS: u64 = 120_000;
        const FIRST_PLAYER: u64 = 1_000;
        /// The most mobs that may walk their whole path without the map and not with it, of
        /// [`MOBS`] (our limit for this gate: 2 %).
        const MAY_LOSE: usize = MOBS / 50;
        let layout = nw_content::layout::repo_layout();
        let world = open_world_file();
        let prefabs: serde_json::Value = serde_json::from_slice(
            &std::fs::read(layout.file(nw_content::layout::MOB_PREFABS))
                .expect("the mob prefab table"),
        )
        .expect("json");
        let mut kind_of: std::collections::HashMap<u32, (String, String)> =
            std::collections::HashMap::new();
        for row in prefabs.as_array().expect("rows") {
            let id = row["vitals_id"].as_u64().expect("id") as u32;
            kind_of.entry(id).or_insert_with(|| {
                (
                    row["vitals_name"].as_str().expect("name").to_owned(),
                    row["asset"].as_str().expect("asset").to_owned(),
                )
            });
        }
        let candidates: Vec<usize> = (0..world.vitals.len())
            .filter(|&index| {
                kind_of.contains_key(&world.vitals[index].vitals_id)
                    && world.vitals_ai[index]
                        .path
                        .as_ref()
                        .and_then(|path| world.paths.get(path))
                        .is_some_and(|path| {
                            path.points.len() >= 2 && path.tasks.iter().all(Option::is_none)
                        })
            })
            .collect();
        let every = (candidates.len() / MOBS).max(1);
        let chosen: Vec<usize> = candidates.into_iter().step_by(every).take(MOBS).collect();
        let kinds: Vec<(&str, [u8; ASSET_ID_LEN])> = chosen
            .iter()
            .map(|&index| {
                let (name, hex) = &kind_of[&world.vitals[index].vitals_id];
                (name.as_str(), asset(hex))
            })
            .collect();
        let ai = MobAi::new(retail_data(), AiRates::default(), LookAssets::default());
        let overrides = crate::mob_ai::resolve_ai(&world, &ai);
        /// One patrol mob's walk: its level spawn, the points of its path it never reached and
        /// where it stands at the end.
        struct Walk {
            index: usize,
            missed: Vec<usize>,
            end: Option<Position>,
        }
        let mut walked = Vec::new();
        let level = real_ground();
        for with_map in [false, true] {
            let ground = nw_sim_core::walk_map::WalkMapGround::new(
                level.ground(),
                nw_sim_core::walk_map::MOB_BODY,
                with_map,
            );
            let mut mobs = retail_mobs(Vec::new(), &kinds);
            let mut entities = Vec::new();
            let mut players = Vec::new();
            for (number, &index) in chosen.iter().enumerate() {
                let spawn = &world.vitals[index];
                let (name, hex) = &kind_of[&spawn.vitals_id];
                let Some(entity) = spawn_with_design_ai(
                    &mut mobs,
                    name,
                    hex,
                    spawn.position,
                    overrides[index].clone(),
                ) else {
                    continue;
                };
                let radius_m = mobs
                    .tree(entity)
                    .map_or(nw_sim_core::walk_map::MOB_BODY.radius_m, |tree| {
                        mobs.ai.body_radius_m(tree.archetype())
                    });
                let sized = nw_sim_core::walk_map::SizedGround::new(&ground, radius_m);
                let points: Vec<[Position; 2]> = world.paths
                    [world.vitals_ai[index].path.as_ref().expect("a path")]
                .points
                .iter()
                .map(|point| {
                    let point = Position {
                        x: point[0],
                        y: point[1],
                        z: point[2],
                    };
                    [point, crate::mob_ai::on_map_near(&sized, point)]
                })
                .collect();
                entities.push((index, entity, points));
                players.push(Seen {
                    entity: FIRST_PLAYER + number as u64,
                    position: Position {
                        x: spawn.position[0] + PLAYER_AWAY_M,
                        y: spawn.position[1],
                        z: spawn.position[2],
                    },
                });
            }
            let mut visited: Vec<Vec<bool>> = entities
                .iter()
                .map(|(_, _, points)| vec![false; points.len()])
                .collect();
            for now in (0..WALK_MS).step_by(TICK_MS as usize) {
                mobs.tick(&players, now, &ground, 1);
                for ((_, entity, points), seen) in entities.iter().zip(&mut visited) {
                    let Some(mob) = mobs.get(*entity) else {
                        continue;
                    };
                    for (places, seen) in points.iter().zip(seen.iter_mut()) {
                        *seen |= places
                            .iter()
                            .any(|place| place.horizontal_distance(mob.position) < AT_POINT_M);
                    }
                }
            }
            let walks: Vec<Walk> = entities
                .iter()
                .zip(&visited)
                .map(|((index, entity, _), seen)| Walk {
                    index: *index,
                    missed: (0..seen.len()).filter(|&point| !seen[point]).collect(),
                    end: mobs.get(*entity).map(|mob| mob.position),
                })
                .collect();
            let off_the_map = entities
                .iter()
                .filter(|(_, entity, _)| {
                    mobs.get(*entity)
                        .is_some_and(|mob| ground.closed_by_walk_map(mob.position))
                })
                .count();
            println!(
                "walk map {with_map}: {} mobs, {} walked every point of their path, {} stand off the map at the end",
                entities.len(),
                walks.iter().filter(|walk| walk.missed.is_empty()).count(),
                off_the_map
            );
            walked.push(walks);
        }
        let lost: Vec<String> = walked[0]
            .iter()
            .zip(&walked[1])
            .filter(|(without, with)| without.missed.is_empty() && !with.missed.is_empty())
            .map(|(_, with)| {
                let spawn = &world.vitals[with.index];
                format!(
                    "{} from {:?}: missed points {:?} of {:?}, stands at {:?}",
                    kind_of[&spawn.vitals_id].0,
                    spawn.position,
                    with.missed,
                    world.paths[world.vitals_ai[with.index].path.as_ref().expect("a path")].points,
                    with.end
                )
            })
            .collect();
        println!(
            "walked their path without the map and not with it: {}",
            lost.len()
        );
        for walk in &lost {
            println!("  {walk}");
        }
        assert!(
            lost.len() <= MAY_LOSE,
            "{} of {MOBS} lost (listed above)",
            lost.len()
        );
    }

    /// Mobs whose behavior trees Server.pak lacked (spiders, plague rats, werebeasts, Upyr,
    /// Inquisitors) receive sibling or grid-built stand-in trees in `ai-data.bin`, chase a near
    /// player and attack with their own CAGE grid actions; the three FTUE tutorial slices keep no
    /// tree so the tutorial keeps its measured `ChaseBrain` script.
    #[test]
    fn stand_in_mobs_chase_and_attack_with_their_own_grids() {
        const PLAYER_DIST_M: f32 = 8.0;
        const FIGHT_MS: u64 = 12_000;
        const FIGHT_SLICES: [&str; 8] = [
            "slices/characters/spider_melee.dynamicslice",
            "slices/characters/spider_ranged.dynamicslice",
            "slices/characters/disabledgatherablevariants/wildlife_rat_plaguerat_nogatherable.dynamicslice",
            "slices/characters/werewolf.dynamicslice",
            "slices/characters/wereraven.dynamicslice",
            "slices/characters/werebear.dynamicslice",
            "slices/characters/upyr_thrall_grunt.dynamicslice",
            "slices/characters/inquisitor_cleric.dynamicslice",
        ];
        const FTUE_SLICES: [&str; 3] = [
            "slices/characters/ftue_corrupted/corrupted_sailor_zone3_club.dynamicslice",
            "slices/characters/ftue_legion/corrupted_legion_ftue_legionnaire_noshield_male.dynamicslice",
            "slices/characters/namedcharacters/quests/ftue_v2_thorpe.dynamicslice",
        ];

        let data = retail_data();
        let ai = MobAi::new(data, AiRates::default(), LookAssets::new());
        for ftue in FTUE_SLICES {
            if let Some(index) = ai
                .data()
                .archetypes
                .iter()
                .position(|arch| ai.data().name(arch.slice) == ftue)
            {
                assert!(
                    !ai.has_tree(index as u32),
                    "FTUE slice {ftue} must stay unbound so ChaseBrain runs"
                );
            }
        }

        for slice in FIGHT_SLICES {
            let creature = ai
                .data()
                .creatures
                .iter()
                .find(|row| {
                    ai.data()
                        .name(ai.data().archetypes[row.archetype as usize].slice)
                        == slice
                })
                .unwrap_or_else(|| panic!("missing creature for {slice}"));
            assert!(
                ai.has_tree(creature.archetype),
                "{slice} must have a stand-in tree"
            );
            let mut mobs = retail_mobs(
                vec![spawn_at(SPAWN_X, slice, TEST_LEVEL)],
                &[(slice, creature.asset)],
            );
            let start = at(&mobs, 0);
            let player = player_at(SPAWN_X + PLAYER_DIST_M);
            let mut moved = false;
            let mut acted = false;
            for now in (0..FIGHT_MS).step_by(TICK_MS as usize) {
                let intents = mobs.tick(&[player], now, &Flat, 1);
                let pos = at(&mobs, 0);
                if (pos.x - start.x).hypot(pos.y - start.y) > 0.1 {
                    moved = true;
                }
                if !intents.is_empty() || !mobs.take_casts().is_empty() {
                    acted = true;
                }
            }
            assert!(
                moved || acted,
                "{slice}: stand-in mob neither moved nor attacked in {FIGHT_MS} ms"
            );
            assert!(
                acted,
                "{slice}: stand-in mob moved={moved} but never struck or cast in {FIGHT_MS} ms (final pos {:?})",
                at(&mobs, 0)
            );
        }
    }

    /// The rows of the scale test start here.
    const ROW_Y_OFFSET: f32 = 1_000.0;

    /// With the walk map on, the pig of the Preiddeu Farms pen never stands with its middle at
    /// the face of the pen's fence. Live 2026-11-29 21:41:36 to 21:41:58 and 21:43:23 to 21:43:28:
    /// it stood at (7612.58, 2959.02), (7609.34, 2959.01) and (7610.76, 2959.08), 0 to 0.05 m in
    /// front of the fence box (top 84.69 m, 1.27 m over the pen's floor), seen half inside the
    /// fence; the walk map rule refuses those places (a ledge within the body's radius), but the
    /// middle of their cell is on the fence's top and the map kept the cell open. Retail (a shared
    /// retail capture of the Sneed's Revenge event, record time 1781616220 s, the mob that appears
    /// at this pig's spawn): it wandered the pen and left it through the open west gate at
    /// (7608.93, 2956.91), as ours may.
    #[test]
    fn with_the_walk_map_the_preiddeu_farms_pig_stands_off_its_pen_fence() {
        const PIG_ID: &str = "Pig_Domestic_19";
        const PIG: &str = "dcede3f23a4a51f09dadec029bfc3cd4";
        const SPAWN_XY: [f32; 2] = [7613.0, 2953.0];
        /// The places where the live pig stood in front of the fence.
        const AT_THE_FENCE: [Position; 4] = [
            Position {
                x: 7612.5835,
                y: 2959.0183,
                z: 83.6222,
            },
            Position {
                x: 7609.338,
                y: 2959.0105,
                z: 83.6222,
            },
            Position {
                x: 7610.76,
                y: 2959.08,
                z: 83.6222,
            },
            Position {
                x: 7612.3,
                y: 2959.05,
                z: 83.6222,
            },
        ];
        const WANDER_MS: u64 = 600_000;
        /// The longest crossing of closed places out of the pen's gate, ms (a walk of 1 m).
        const CROSSING_MS: u64 = 1_000;
        /// A player this far south of the pen keeps the pig awake and does not come near it.
        const WATCHER_SOUTH_M: f32 = 30.0;
        /// The pig wanders at least this far from its spawn in the run.
        const WANDERS_M: f32 = 1.0;
        let (mut mobs, level, home) = mob_at_spawn(PIG_ID, PIG, SPAWN_XY);
        let watcher_y = home.y - WATCHER_SOUTH_M;
        let watcher = Seen {
            entity: PLAYER,
            position: Position {
                x: home.x,
                y: watcher_y,
                z: level.height_at(home.x, watcher_y).unwrap_or(home.z),
            },
        };
        // The map once, over the level's own ground (`real_ground` may hold the map already).
        let ground = nw_sim_core::walk_map::WalkMapGround::new(
            level.ground(),
            nw_sim_core::walk_map::MOB_BODY,
            true,
        );
        for place in AT_THE_FENCE {
            assert!(
                ground.closed_by_walk_map(place),
                "the map closes {place:?} at the fence"
            );
        }
        let entity = mob_entity(0);
        let mut off_since = None;
        let mut moved: f32 = 0.0;
        for now in (0..WANDER_MS).step_by(TICK_MS as usize) {
            mobs.tick(&[watcher], now, &ground, 1);
            let stands_at = at(&mobs, 0);
            moved = moved.max(stands_at.horizontal_distance(home));
            if ground.closed_by_walk_map(stands_at) {
                let since = *off_since.get_or_insert(now);
                assert!(
                    now - since <= CROSSING_MS,
                    "{since} to {now} ms: mob {entity} stands off the map at {stands_at:?}"
                );
            } else {
                off_since = None;
            }
        }
        assert!(
            moved > WANDERS_M,
            "it wanders: {moved} m from its spawn at the most"
        );
    }

    /// With the walk map on, the beetles of the Preiddeu Farms gate keep their own body's
    /// distance from the gate's wall. Live 2026-11-29 21:44:13: a `Withered_Beetle` stood at
    /// (7659.50, 2986.24), about 0.4 m from the destroyed wall and the gate post, seen half
    /// inside the wall; the map's body of 0.25 m let it. Retail beetles of this kind keep 0.5 m
    /// from the nearest solid in 99 % of their places (`mobsteps`, 1,220 ledgers: 1,813 samples
    /// near a solid, p1 0.50 m), and the map of 0.5 m holds 99 % or more of their moving places
    /// (`mapcheck`, the walk map's kind table).
    #[test]
    fn with_the_walk_map_the_preiddeu_farms_beetle_keeps_its_body_off_the_gate_wall() {
        const BEETLE_ID: &str = "Withered_Beetle";
        const BEETLE: &str = "513a1940e64c55d08f707dd04ffd9773";
        const SPAWN_XY: [f32; 2] = [7657.143, 2977.5625];
        /// Where the live beetle stood at the wall, on the terrain: its height comes from the
        /// level, because the live height was our terrain before the client's cookie rule
        /// (86.08 m; now 86.61 m). Retail mobs stand on the terrain of the cookie rule there
        /// (`mobsnear`, 1,223 ledgers: within 3 m of this place 90 samples of 3 ledgers, all 90
        /// within 0.3 m of it and none of the terrain before).
        const AT_THE_WALL_XY: [f32; 2] = [7659.498, 2986.242];
        const BEETLE_RADIUS_M: f32 = 0.5;
        const WANDER_MS: u64 = 600_000;
        /// The longest crossing of closed places, ms (a walk of 1 m).
        const CROSSING_MS: u64 = 1_000;
        /// A player this far south keeps the beetle awake and out of its sight.
        const WATCHER_SOUTH_M: f32 = 40.0;
        const WANDERS_M: f32 = 1.0;
        let (mut mobs, level, home) = mob_at_spawn(BEETLE_ID, BEETLE, SPAWN_XY);
        let archetype = mobs
            .tree(mob_entity(0))
            .map(TreeMind::archetype)
            .expect("a tree");
        assert_eq!(mobs.ai.body_radius_m(archetype), BEETLE_RADIUS_M);
        // The map once, over the level's own ground (`real_ground` may hold the map already).
        let ground = nw_sim_core::walk_map::WalkMapGround::new(
            level.ground(),
            nw_sim_core::walk_map::MOB_BODY,
            true,
        );
        let beetle_ground = nw_sim_core::walk_map::SizedGround::new(&ground, BEETLE_RADIUS_M);
        let [wall_x, wall_y] = AT_THE_WALL_XY;
        let at_the_wall = Position {
            x: wall_x,
            y: wall_y,
            z: level
                .height_at(wall_x, wall_y)
                .expect("terrain at the wall"),
        };
        assert!(
            !ground.closed_by_walk_map(at_the_wall),
            "a body of 0.25 m fits there"
        );
        assert!(
            beetle_ground.closed_by_walk_map(at_the_wall),
            "the beetle's body does not"
        );
        let watcher_y = home.y - WATCHER_SOUTH_M;
        let watcher = Seen {
            entity: PLAYER,
            position: Position {
                x: home.x,
                y: watcher_y,
                z: level.height_at(home.x, watcher_y).unwrap_or(home.z),
            },
        };
        let mut off_since = None;
        let mut moved: f32 = 0.0;
        for now in (0..WANDER_MS).step_by(TICK_MS as usize) {
            mobs.tick(&[watcher], now, &ground, 1);
            let stands_at = at(&mobs, 0);
            moved = moved.max(stands_at.horizontal_distance(home));
            if beetle_ground.closed_by_walk_map(stands_at) {
                let since = *off_since.get_or_insert(now);
                assert!(
                    now - since <= CROSSING_MS,
                    "{since} to {now} ms: it stands where its body does not fit, {stands_at:?}"
                );
            } else {
                off_since = None;
            }
        }
        assert!(
            moved > WANDERS_M,
            "it wanders: {moved} m from its spawn at the most"
        );
    }

    /// With the walk map on, a patrol mob goes on from each point of its path within one think:
    /// from the point, or from the reachable place nearest a point that no way reaches. Retail
    /// (2026-12-07, the turns of the ledgers' patrol mobs): the lynx of the five point spawner at
    /// (8347.27, 3777.97) turned 1.62 to 1.89 m north of its p4 after 0 to 0.37 s in 4
    /// ledgers, and the rat of the four point spawner at (8838.90, 1034.53) turned 1.39 to
    /// 1.93 m from its p0 with no still sample. Ours stood for good, 1.94 and 0.73 m from those
    /// points (patrol test 2026-12-07), and the rat walked in place 0.75 to 0.85 m from its p1,
    /// a ledge of the walk map.
    #[test]
    fn with_the_walk_map_a_patrol_mob_goes_on_from_each_point_of_its_path() {
        /// A patrol mob: its kind, its asset and its spawn.
        struct Patrol {
            id: &'static str,
            asset: &'static str,
            spawn_xy: [f32; 2],
        }
        const PATROLS: [Patrol; 2] = [
            Patrol {
                id: "Lynx_16",
                asset: "2763ed71d0155f359a7bf867a16fc308",
                spawn_xy: [8347.268, 3777.972],
            },
            Patrol {
                id: "FL_Rat_HercyneRat_09FL03",
                asset: "432e6ad28d5354c8b92123e6264c30bc",
                spawn_xy: [8838.899, 1034.529],
            },
        ];
        const WALK_MS: u64 = 120_000;
        /// A mob this near a point comes to it, and a stand this near it is a turn there (retail
        /// 1.39 to 1.93 m, ours 0.73 to 1.94 m).
        const TURN_NEAR_M: f32 = 2.5;
        /// A mob that moves less than this in a tick stands.
        const STILL_M: f32 = 0.001;
        /// One think of a mob that stands without a target, the tick that takes its arrival
        /// and the tick of its first step.
        const GOES_ON_MS: u64 = crate::mob_ai::RETAIL_AI_RATES.idle_interval_ms + 2 * TICK_MS;
        /// A player this far south keeps the mob awake and out of its sight.
        const WATCHER_SOUTH_M: f32 = 40.0;
        let level = real_ground();
        // The map once, over the level's own ground (`real_ground` may hold the map already).
        let ground = nw_sim_core::walk_map::WalkMapGround::new(
            level.ground(),
            nw_sim_core::walk_map::MOB_BODY,
            true,
        );
        for patrol in PATROLS {
            let (position, design_ai) = open_world_spawn(patrol.id, patrol.spawn_xy);
            let points = design_ai[0]
                .as_ref()
                .and_then(|ai| ai.route.as_ref())
                .map(|route| route.points.clone())
                .expect("its path");
            let mut mobs = retail_mobs(Vec::new(), &[(patrol.id, asset(patrol.asset))]);
            let entity = spawn_with_design_ai(
                &mut mobs,
                patrol.id,
                patrol.asset,
                position,
                design_ai[0].clone(),
            )
            .expect("the patrol mob");
            let stands_at = |mobs: &Mobs| mobs.get(entity).expect("the patrol mob").position;
            let home = stands_at(&mobs);
            let watcher_y = home.y - WATCHER_SOUTH_M;
            let watcher = Seen {
                entity: PLAYER,
                position: Position {
                    x: home.x,
                    y: watcher_y,
                    z: level.height_at(home.x, watcher_y).unwrap_or(home.z),
                },
            };
            // Each stand: its place, its first tick and its last.
            let mut stands: Vec<(Position, u64, u64)> = Vec::new();
            let mut came = vec![false; points.len()];
            let mut last = home;
            for now in (0..WALK_MS).step_by(TICK_MS as usize) {
                mobs.tick(&[watcher], now, &ground, 1);
                let here = stands_at(&mobs);
                for (point, came) in points.iter().zip(&mut came) {
                    *came |= here.horizontal_distance(*point) <= TURN_NEAR_M;
                }
                if here.horizontal_distance(last) < STILL_M {
                    match stands.last_mut() {
                        Some((_, _, until)) if *until + TICK_MS == now => *until = now,
                        _ => stands.push((here, now, now)),
                    }
                }
                last = here;
            }
            for (number, point) in points.iter().enumerate() {
                assert!(
                    came[number],
                    "{}: it comes to its p{number} {point:?}; it stood at {stands:?}",
                    patrol.id
                );
                for (place, from, until) in stands
                    .iter()
                    .filter(|(place, ..)| place.horizontal_distance(*point) <= TURN_NEAR_M)
                {
                    assert!(
                        until - from <= GOES_ON_MS,
                        "{}: it stood {from} to {until} ms at {place:?}, {} m from its p{number}",
                        patrol.id,
                        place.horizontal_distance(*point)
                    );
                }
            }
        }
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! The server's own movement of a player's character, from the keys and the camera yaw of each
//! client input record (movement study 2026-09-20). The client never sends where its character
//! stands; retail's server moves it itself: the own place of state `n` is the place of state
//! `n - 1` moved by input record `n` (in the newchar capture the motion of a new key showed in
//! the place of the record that held it, 30 of 41 key starts).
//!
//! The direction follows the keys and the camera yaw at once (a first diagonal record already moved
//! at 45° at full speed); the speed ramps at the action lists' rates, and a record moves the body
//! at the speed of the record before (move physics study 2026-11-21). Up and down follow the floor
//! under the body (the ground's: the terrain and the level's structures, decks, roofs, stairs:
//! [`crate::LevelGround`]), and the speed is along it (retail ran 5.50 m/s along slopes, median of
//! 33 steady windows, and less over the ground). A body walks off an edge and falls to the floor
//! below, and a floor too high to step onto is an obstacle it does not climb. The body's capsule
//! slides along the sides of the solids it meets, as the client's controller moves its capsule
//! against the planes of its contacts ([`slide_along_solids`]); it steps over a step's face whose
//! top the floor search finds. With no wall at all run 15 (2026-09-22) walked the body into the
//! 4 m block under the tutorial beach's stair landing, where its client was pushed into the
//! solid and stuck.
//!
//! The movement modes (movement modes study 2026-09-20, `local-data/scratch-work/movemodes`):
//! - The posture: the crouch and prone toggles (`playeractions_postureinput.actionlist`
//!   `ToggleCrouch`, `ToggleProne`) switch between standing, crouching and lying prone, and the
//!   posture picks the action lists' speed rows (`Crouch`, `Prone`, `Crouch_Walk`, `Prone_Walk`).
//! - The walk key, held: the slow walk.
//!   A posture change holds the body for its transition fragment's time while it slows.
//! - Wading: a body on a floor whose feet are deep enough under the local water (the sea, a
//!   lake, a river: [`Ground::water_surface`]) moves at the `Wade` rows. No jump starts in water
//!   that deep, wading or swimming (`playeractions_traversal.actionlist` `Jump`, `Jump_Diagonal`,
//!   `Standing_Jump`: `Not IfWaterDepth GreaterThanOrEqual Shallow`; run 15: a jump key while
//!   swimming threw the body 0.9 m out of the sea).
//! - The road boost: sprinting on a road for long enough adds the `Traversal_RoadSprintBoost_Haste`
//!   status's `SprintSpeedMod` to the sprint speed; combat on the road ends it.
//! - The land dodge: a dodge press on a floor moves the body by the root motion of the fragment
//!   the player's script runner plays for it (the equip load class's roll, its clip by the
//!   direction tag), times the multiplier of its `AnimationDrivenMotion` entry
//!   ([`ActionMotion`]); an overburdened body neither dodges nor sprints.
//! - The facing: the facing entries of the runner's running actions turn the body
//!   ([`BodyFacing`], [`facing_step`]); out of strafe the keys move it along its facing.
//! - The jump: a moving jump holds its speed from the press to the landing; from the landing
//!   the keys move the body (the jump's sprint landing, `Land_SprintV2`, hands over to `Sprint`
//!   before its clip motion marker).
//! - The traversals: a jump press steps up onto an obstacle up to 1.25 m high (`StepUp`), and a
//!   jump press, a jump or a fall climbs one up to 3 m high (`Mantle`).

use nw_world::collision_index::{FLOOR_SEARCH_ABOVE_M, MAX_WALKABLE_SLOPE_DEG};

use nw_content::mounts::{MountMovement, MountSurface, SurfaceSpeeds, TurnRates};
use nw_content::status_effects::{JumpKind, JumpModifier};
use nw_formats::mannequin_motion::Traversal;

use crate::equip_load::EquipLoad;
use crate::footing::WaterDepth;
use crate::movement::{CapsuleContact, Ground, Position};
use crate::round_bottom::RoundBottom;
use crate::steering::turn_toward;
use crate::traversal::{TraversalFacts, edge_between, high_cast_free, top_holds_body};

/// The forward speed by default, m/s (`playeractions_sprint.actionlist`
/// `ServerValidatedCanSprint` `Speed` 5.5; retail newchar forward 5.498 m/s, median of 360 steady
/// windows, and the same with a key to the side).
pub const SPRINT_SPEED_MPS: f32 = 5.5;
/// The speed in every direction after the walk toggle, m/s (`playeractions_nav.actionlist`
/// `ServerValidatedCanRun` `Speed` 3.25; retail clean walking captures 3.235 m/s forward and back).
pub const RUN_SPEED_MPS: f32 = 3.25;
/// The speed with the back key without the walk toggle, m/s (`playeractions_nav.actionlist`
/// `Speed` 0, 4.00, 0; retail clean back captures 3.98 to 4.00 m/s).
pub const BACK_SPEED_MPS: f32 = 4.0;
/// How fast the speed rises and falls, m/s² (`playeractions_sprint.actionlist`
/// `ServerValidatedCanSprint` `Accel` and `Decel` 20; retail positions one third of a second after
/// a key change fit 20 as well as 15 to 30).
pub const ACCELERATION_MPS2: f32 = 20.0;
/// How fast the speed falls when the keys let go, m/s².
pub const DECELERATION_MPS2: f32 = 20.0;
/// The most the floor rises under a walking body in one input record, m (Observed: the largest
/// rise of the retail own place in one record while walking, 28,600 records of the newchar open
/// world). A walking player steps higher only by the automatic step-up ([`AUTO_STEP_UP_M`]).
pub const STEP_UP_M: f32 = 0.376;
/// The highest floor a walking player's body steps onto in one record without a jump, m
/// (`playeractions_traversal.actionlist` `StepUp_Automatic`: `IfTraversal` `stepup`
/// `MaxHeight` 0.65 within `MaxXYRange` 0.75 m, with no key; the `StepUp_Low` fragment's
/// `TraversalFixUp` puts the body on the step's top). [`STEP_UP_M`] is the most retail's own
/// place rose in one record; a step up to this height is the traversal's, so a higher one in a
/// record is no obstacle up to it. Inferred: the traversal's lift takes the record, not the
/// fragment's 0.5 s `BaseAnimationLengthZ`. The mobs keep [`STEP_UP_M`].
pub const AUTO_STEP_UP_M: f32 = 0.65;
/// The most the floor falls under a walking body in one input record before it falls, m
/// (Observed: the 99.9th percentile of the retail drops while walking, same records).
pub const STEP_DOWN_M: f32 = 0.282;
/// The radius of the player's capsule, m (`slices/player.dynamicslice`: the character's capsule
/// shape, radius 0.41).
pub const PLAYER_RADIUS_M: f32 = 0.41;
/// The length of the middle line of the player's standing capsule, m: it starts a radius above
/// the feet, so the body is 1.62 m high (`slices/player.dynamicslice`: the character's capsule
/// shape, `m_height` 0.8 with `m_radius` 0.41 along z).
pub const PLAYER_CAPSULE_LINE_M: f32 = 0.8;
/// Half the middle line of the crouching capsule, m (`slices/player.dynamicslice`
/// `m_characterControllerResizeParams` `m_crouchCapsuleHalfHeight` 0.17).
const CROUCH_CAPSULE_HALF_LINE_M: f32 = 0.17;
/// Half the middle line of the prone capsule, m (`m_crawlCapsuleHalfHeight` 0.01).
const PRONE_CAPSULE_HALF_LINE_M: f32 = 0.01;
/// Half the middle line of the mounted capsule, m (`m_mountCapsuleHalfHeight` 1.0).
const MOUNT_CAPSULE_HALF_LINE_M: f32 = 1.0;
/// The highest top the character controller detects as a step over the feet, m
/// (`slices/player.dynamicslice` `m_stepUpMaxDetectionHeight` 1.3): the traversal's step-up and
/// vault look no higher ([`crate::traversal`]).
pub const WALL_HEIGHT_M: f32 = FLOOR_SEARCH_ABOVE_M;
/// The upward speed of a jump, m/s, and the pull down while it rises, m/s²; a standing jump keeps
/// the pull to its landing (Observed: a least squares fit of a retail standing jump on flat
/// ground, newchar record 24187, 22 states, root mean square 0.03 m; two more jumps gave 5.26 and
/// 5.49 m/s, 14.8 and 15.5 m/s²). The rise of a moving jump fits it too: 185 retail moving jumps
/// of the own ledgers (retail server places) rose 0.99 m in 0.333 s, a median 5.50 m/s and
/// 15.1 m/s².
pub const JUMP_SPEED_MPS: f32 = 5.48;
/// See [`JUMP_SPEED_MPS`].
pub const GRAVITY_MPS2: f32 = 15.24;
/// The pull down on a body that falls without a jump, and on a moving jump from its top, m/s²
/// (Observed: a least squares fit of the retail drop into the tutorial sea after the server put
/// the player 7.6 m above it, newchar records 3073 to 3108, 36 places, root mean square 0.007 m).
/// A moving jump falls from its top as from an edge ([`MOVING_JUMP_PULL`]). Observed: the retail
/// server places of 170 moving jumps of the own ledgers (`seqmine-2026-11-17`) that fell 0.8 m
/// or more from their top fell at a median 9.71 m/s² (middle half 9.28 to 9.94); the retail
/// client (own trace `20261217a`, record 3652) fell at 9.8 m/s² from the top of a running jump
/// off the ledge that the live test of 2026-12-18 02:30 UTC jumped from (records 3853 and 4076),
/// where the server kept the rise's pull, landed a record before the client and took it over
/// into its landing roll in the air.
pub const FALL_GRAVITY_MPS2: f32 = 9.76;
/// The pulls of a moving jump with no jump pad: the jump's while it rises, a fall's from its top
/// ([`FALL_GRAVITY_MPS2`]). A standing jump's clip (`Jump_Standing`) moves the body to 867 ms
/// (`Enable_Gravity`), past its landing; a moving jump's (`Jump`) to 400 ms, near its top.
const MOVING_JUMP_PULL: AirPull = AirPull {
    rising_mps2: GRAVITY_MPS2,
    falling_mps2: FALL_GRAVITY_MPS2,
};
/// The scales of a pad jump's rise for each `JumpModType`, along the ground plane and up
/// (Observed: `FUN_1418cb800` builds the client's jump table, keyed by the CRC-32 of the lowercase
/// type name; `FUN_1423f5430` reads its first vector through `FUN_142150ae0` each update, times
/// the effect's `JumpModScalar` (`FUN_1448a71c0` stores both when the effect is gained), and
/// hands it to the scale of its animation's root motion: interface slot `0xa20`,
/// `FUN_14488c290`, stores it where `FUN_14483ed60` multiplies each axis of the sampled root
/// motion. `High` (2, 2, 15, 2) at `0x148081b00`, `Long` (7.5, 7.5, 3, 7.5) at `0x148081d00`,
/// `Super` (15, 15, 7.5, 15) at `0x148081d80`; x and y along the ground plane, z up). Observed
/// against retail: nine own launches of two `GM_JumpPad_High` pads (two retail captures of one
/// town, 2026-12-12 study) peaked 12.71 to 12.73 m over the pad 0.350 to 0.367 s after the
/// lift, where a plain jump times 15 × 0.85 peaks 12.56 m after 0.36 s. The table's second
/// vector (`FUN_1421502f0`, read by `FUN_1423fa630`) changes no part of those flights: their
/// fall is a plain one ([`JumpScale`]).
const HIGH_JUMP_SCALE: JumpScale = JumpScale {
    along: 2.0,
    up: 15.0,
};
/// See [`HIGH_JUMP_SCALE`].
const LONG_JUMP_SCALE: JumpScale = JumpScale {
    along: 7.5,
    up: 3.0,
};
/// See [`HIGH_JUMP_SCALE`].
const SUPER_JUMP_SCALE: JumpScale = JumpScale {
    along: 15.0,
    up: 7.5,
};
/// The part of a moving jump's speed along the ground plane that its animation's root motion
/// gives, m/s: a pad's scale along the ground plane adds its share over 1 of it. Observed (fit):
/// the nine retail `GM_JumpPad_High` launches ran at 5.4 to 7.0 m/s (median 5.8) and went on
/// at 6.8 to 7.1 m/s (median 7.1) in the air, 1.3 m/s more at a scale of 1.7 (2 × 0.85).
const JUMP_ROOT_SPEED_MPS: f32 = 1.86;
/// The scale of a jump with no jump pad effect.
const PLAIN_JUMP: JumpScale = JumpScale {
    along: 1.0,
    up: 1.0,
};
/// Input records between a standing jump's key and the lift (Observed: 3 in 7 of the newchar
/// standing jumps).
pub const STANDING_JUMP_WIND_UP: u8 = 3;
/// Input records between a moving jump's key and the lift, while the body goes on along the
/// floor (Observed, move physics study 2026-11-21: in 1,867 retail jumps with a key held, of 284
/// ledgers, the own place first stood 0.1 m above its place at the press a median 133 to 134 ms
/// after it, the 4th record; 15 of the 21 jumps of the 12 study ledgers in the 4th record; the
/// horizontal steps of the 3 records before kept the run's speed; the peak, 1.00 m, came a median
/// 443 ms after the press).
pub const MOVING_JUMP_WIND_UP: u8 = 4;
/// How far below the sea a swimming body's feet are, m (Observed: the retail own place at 18.59 m
/// in the tutorial sea of level 20, every record of the swim to shore).
pub const SWIM_DEPTH_M: f32 = 1.41;
/// The speed while the block key is held and a key goes forward, m/s
/// (`playeractions_nav.actionlist` `Block_Nav_Speed` `Speed` 2.0; retail newchar: 5 of the 11
/// steady forward block windows at 1.98 m/s, the others still ramping, and 3 of 3 forward and
/// right at 1.96 m/s).
pub const BLOCK_SPEED_MPS: f32 = 2.0;
/// The speed while the block key is held and no key goes forward, m/s (`playeractions_nav.
/// actionlist` `Nav` `Speed` 1.65 in every direction; retail newchar: back 1.647 m/s, median of 87
/// steady block windows with quartiles 1.647 and 1.674, back and right 1.58 of 19).
pub const BLOCK_BACK_SPEED_MPS: f32 = 1.65;
/// The speed while a ranged weapon aims (the block key held with no melee block,
/// [`Character::set_blocks_not_aims`]) in every direction, m/s (`playeractions_nav.actionlist`
/// `Stand_Walk` `Speed` 1.65; live 2026-12-07, client trace of the own predicted place: 1.66 m/s
/// median of 349 forward records of hatchet, musket and bow aims, where the forward block speed
/// gave 2.00 m/s and pulled the client back).
pub const AIM_SPEED_MPS: f32 = 1.65;
/// How fast an aiming body speeds up, m/s² (`playeractions_nav.actionlist`, aim row
/// `Aiming_Or_Shooting` `Accel` 12). Observed (retail client traces 2026-12-16 a, b and d): 58
/// of 58 aimed walk starts rose by 0.36 to 0.42 m/s a record (0.39, 0.81, 1.20, 1.59, 1.65).
pub const AIM_ACCELERATION_MPS2: f32 = 12.0;
/// How fast an aiming body with a move key slows to the aim speed, m/s² (aim row `Decel` 35).
/// Observed (retail client traces 2026-12-16 a, b and d): 7 of 7 aims from a sprint fell by
/// 1.1 to 1.2 m/s a record (5.5, 4.35, 3.15, 1.98, 1.65).
pub const AIM_DECELERATION_MPS2: f32 = 35.0;
/// How fast the speed rises and falls while blocking, m/s² (`Block_Nav_Speed` `Accel` and `Decel`
/// 25).
pub const BLOCK_ACCELERATION_MPS2: f32 = 25.0;
/// The speed of a swimming body, m/s (`playeractions_swim.actionlist` `Swim_Nav` `Speed` 3.0;
/// retail newchar tutorial swim: 3.0 m/s after the ramp).
pub const SWIM_SPEED_MPS: f32 = 3.0;
/// How fast a swimming body speeds up, m/s² (`Swim_Nav` `Accel` 3.0: retail swim windows of 10
/// records from 1.25 to 3.0 m/s as it ramps), and slows down (`Decel` 130: retail 6.1 to 3.3 m/s
/// in one record after a dash).
pub const SWIM_ACCELERATION_MPS2: f32 = 3.0;
/// See [`SWIM_ACCELERATION_MPS2`].
pub const SWIM_DECELERATION_MPS2: f32 = 130.0;
/// The speed of a swimming body's dash, a press of the dodge key in the water, m/s
/// (`playeractions_dodge.actionlist` `Dodge` `InheritVelocityMaxSpeed` 6; retail newchar tutorial:
/// 23 of the 25 steady dash windows at 6.0 m/s, from the first record of the press).
pub const SWIM_DASH_SPEED_MPS: f32 = 6.0;
/// How long a dash lasts, s (Observed: 37, 37 and 38 records of 1/30 s in the three tutorial dashes
/// that held the key to their end; the speed went back to the swim speed with the key still
/// held).
pub const SWIM_DASH_S: f32 = 37.0 / 30.0;

/// The speed of a crouching body without the walk toggle, forward and to the side, m/s
/// (`playeractions_sprint.actionlist` `Crouch` `Speed` 2.5, `Accel` and `Decel` 20; retail
/// `walk_running_crouch_prone` captures: 2.50 m/s, median of 118 and 246 steady windows).
pub const CROUCH_SPEED_MPS: f32 = 2.5;
/// The speed of a crouching body with the back key, m/s (`playeractions_nav.actionlist`
/// `Crouch_Unarmed` and `Combat_Nav_Crouch` `Speed` 1.25, `Accel` and `Decel` 25; retail
/// `walk_running_crouch_prone` records 2993 to 3257: 1.23 m/s, median of 30 steady windows).
pub const CROUCH_BACK_SPEED_MPS: f32 = 1.25;
/// How fast a crouching body's back speed rises and falls, m/s² (see [`CROUCH_BACK_SPEED_MPS`]).
pub const CROUCH_BACK_ACCELERATION_MPS2: f32 = 25.0;
/// The speed of a crouching body after the walk toggle, m/s (`playeractions_nav.actionlist`
/// `Crouch` `Speed` 1.65, `Accel` and `Decel` 10; no retail sample).
pub const CROUCH_RUN_SPEED_MPS: f32 = 1.65;
/// How fast a crouching body's speed after the walk toggle rises and falls, m/s².
pub const CROUCH_RUN_ACCELERATION_MPS2: f32 = 10.0;
/// The speed of a crouching body with the walk key held, m/s (`playeractions_nav.actionlist`
/// `Crouch_Walk` `Speed` 0.825, `Accel` and `Decel` 2.5; no retail sample).
pub const CROUCH_WALK_SPEED_MPS: f32 = 0.825;
/// How fast a crouching walk's speed rises and falls, m/s².
pub const CROUCH_WALK_ACCELERATION_MPS2: f32 = 2.5;
/// The speed of a prone body without the walk toggle, forward and to the side, m/s
/// (`playeractions_sprint.actionlist` `Prone` `Speed` 1.25, `Accel` and `Decel` 20; retail
/// `walk_running_crouch_prone` captures: 1.23 to 1.26 m/s, medians of 129 to 322 steady
/// windows).
pub const PRONE_SPEED_MPS: f32 = 1.25;
/// The speed of a prone body with the back key, m/s (Observed: retail `walk_running_crouch_prone`
/// records 1855 to 2992, 0.63 m/s, median of 64 steady windows, 0.61 back and left; no action
/// list row holds it).
pub const PRONE_BACK_SPEED_MPS: f32 = 0.63;
/// The speed of a prone body after the walk toggle, m/s (`playeractions_nav.actionlist` `Prone`
/// `Speed` 0.375, `Accel` 1, `Decel` 5; no retail sample).
pub const PRONE_RUN_SPEED_MPS: f32 = 0.375;
/// The speed of a prone body with the walk key held, m/s (`playeractions_nav.actionlist`
/// `Prone_Walk` `Speed` 0.1875, `Accel` 1, `Decel` 5; no retail sample).
pub const PRONE_WALK_SPEED_MPS: f32 = 0.1875;
/// How fast a prone body's slow speeds rise, m/s² (`Prone` and `Prone_Walk` `Accel` 1).
pub const PRONE_SLOW_ACCELERATION_MPS2: f32 = 1.0;
/// How fast a prone body's slow speeds fall, m/s² (`Prone` and `Prone_Walk` `Decel` 5).
pub const PRONE_SLOW_DECELERATION_MPS2: f32 = 5.0;
/// The speed of a standing body with the walk key held, in every direction, m/s (Observed: retail
/// `walk_running_crouch_prone` captures, 2.00 m/s forward, back and to the side, medians of 7
/// periods of 49 to 321 steady windows; the action lists' `Stand_Walk` row says 1.65).
pub const WALK_SPEED_MPS: f32 = 2.0;
/// The speed of a standing body held in `Stand_Walk` by a `ForceWalk` fragment marker, in every
/// direction, m/s (`playeractions_nav.actionlist` `Stand_Walk` `Speed` 1.65, `Accel` and `Decel`
/// 25; client trace 2026-12-04, fire staff light and heavy casts and ice gauntlet light casts:
/// 1.61 to 1.66 m/s while the cast plays, 3.20 m/s during the charge without `ForceWalk`).
pub const FORCE_WALK_SPEED_MPS: f32 = 1.65;
/// How fast a standing walk's speed rises and falls, m/s² (`playeractions_nav.actionlist`
/// `Stand_Walk` `Accel` and `Decel` 25).
pub const WALK_ACCELERATION_MPS2: f32 = 25.0;
/// The feet of a body on a floor at least this deep under the water's surface wade, m
/// (Observed: the own state's water depth went from very shallow to shallow at feet depths of
/// 0.894 to 0.945 m and back at 0.835 to 0.897 m in about 50 changes in six lakes of an
/// open-world capture, two of them both at 0.897 m; in the newchar swim to shore it went to very
/// shallow between 0.874 and 0.842 m, and the sprint started there. No hysteresis).
pub const WADE_DEPTH_M: f32 = 0.895;
/// The speed of a wading body without the walk toggle, forward and to the side, m/s
/// (`playeractions_sprint.actionlist` `Wade` `Speed` 2.5, `Accel` and `Decel` 20; retail newchar
/// swim to shore: 2.2 m/s over the ground up a slope while the feet were 1.42 to 0.89 m deep).
pub const WADE_SPEED_MPS: f32 = 2.5;
/// The speed of a crouching wading body, m/s (`playeractions_sprint.actionlist` `Wade+Crouch`
/// `Speed` 1.75).
pub const WADE_CROUCH_SPEED_MPS: f32 = 1.75;
/// The speed of a wading body with the back key, the walk toggle or the walk key, m/s
/// (`playeractions_nav.actionlist` `Wade` `Speed` 1.65, `Accel` and `Decel` 10).
pub const WADE_SLOW_SPEED_MPS: f32 = 1.65;
/// How fast a wading body's slow speed rises and falls, m/s².
pub const WADE_SLOW_ACCELERATION_MPS2: f32 = 10.0;
/// The share of road under the body from which it is on a road (`playeractions_global.actionlist`
/// `Traversal_Road_Sprint_Speed_Boost`: `IfOnRoad` `GreaterThanOrEqual` 0.1). `IfOnRoad` reads
/// the share at the place as it is (`FUN_142c41000`), not the `RoadStateComponent`'s state with
/// its 3 s on and 2 s off delays; retail `r-ow` records 11215 to 11245: the boost 0.3 to 0.8 s
/// after the own place entered the road, after 28 s of sprint off it.
pub const ROAD_SHARE_MIN: f32 = 0.1;
/// How far above or below the terrain a body may be and still be on its road, m
/// (`ActionConditionIfOnRoad` `HeightThreshold` 1.0, the default the action lists keep:
/// constructor `FUN_142c40cf0`; its check `FUN_145c52f40` gives no road when the place is
/// farther from the terrain height: a bridge, a roof, a cave).
pub const ROAD_HEIGHT_THRESHOLD_M: f32 = 1.0;
/// How long a body sprints before a road speeds it up, s (`Traversal_Road_Sprint_Speed_Boost`:
/// `Sprint_TravelMode` installed for 3 s; retail `walk_running_crouch_prone_2_freedom`: the boost
/// 3.1 to 3.3 s after the motion started, twice).
pub const ROAD_SPRINT_DELAY_S: f32 = 3.0;
/// How long a mount keeps its road speeds after it leaves a road, s
/// (`javelin.mount-remain-onroad-when-offroad-seconds`, read by `FUN_145c50570`). Inferred: no
/// client file, config or default call holds the value; retail ledgers, 22 clean mounted road
/// leaves: the road speed held a median 1.045 s (quartiles 0.75 and 1.11 s).
pub const MOUNT_ROAD_HOLD_S: f32 = 1.0;
/// How long a mount's speeds then go from the road's to the off road ones, s
/// (`javelin.mount-lerp-to-offroad-from-onroad-seconds`, `FUN_145c50570`). Inferred as
/// [`MOUNT_ROAD_HOLD_S`]: the same 22 leaves eased a median 0.95 s (quartiles 0.74 and 1.15 s);
/// the hold and the ease together a median 2.05 s (quartiles 1.90 and 2.11 s).
pub const MOUNT_ROAD_EASE_S: f32 = 1.0;
/// The road boost's `SprintSpeedMod` (`javelindata_statuseffects_common.datasheet`
/// `Traversal_RoadSprintBoost_Haste`; retail `walk_running_crouch_prone`: 6.32 m/s on a road
/// against 5.50 m/s before the boost, 1.15 times).
pub const ROAD_SPRINT_SPEED_MOD: f32 = 0.15;
/// How long the road boost lasts after its last refresh, s (`Traversal_RoadSprintBoost_Haste`
/// `BaseDuration` 3).
pub const ROAD_HASTE_S: f32 = 3.0;
/// How long the road boost stays off after combat removed it, s
/// (`Traversal_RoadSprintBoost_CombatTimer` `BaseDuration` 5; `Traversal_Road_Sprint_Speed_Boost_
/// CombatRemoval` removes the boost on an attack, a block or a dodge).
pub const ROAD_COMBAT_S: f32 = 5.0;
/// How fast the body slows while it changes its posture, m/s² (Observed: in the retail
/// `walk_running_crouch_prone` capture the prone press at record 1855 slowed the sprint from 5.4
/// to 0.3 m/s in 20 records, 1.96 m, a least squares slope of 8.0 m/s²; the crouch press at
/// record 927 slowed it from 5.5 m/s to 1.5 to 2.0 m/s at 0.5 s, then the crouch speed held).
pub const POSTURE_CHANGE_DECELERATION_MPS2: f32 = 8.0;
/// How long a posture change holds the body before its keys move it again, s
/// (`player.adb` `Sprint_PostureTransition` fragments: the `ResumeSprint` marker of
/// `Crouch+FromStand` at 0.433 s, `Prone+FromStand` and `Prone+FromCrouch` at 0.667 s,
/// `Stand+FromProne` at 0.767 s, `Crouch+FromProne` at 0.8 s; standing up from a crouch has no
/// transition fragment. Retail: a prone press with the forward key held moved the body again
/// after 0.70 s, `walk_running_crouch_prone_2` record 1328).
const POSTURE_CHANGE_S: [(Posture, Posture, f32); 5] = [
    (Posture::Stand, Posture::Crouch, 0.433_333_34),
    (Posture::Stand, Posture::Prone, 0.666_666_7),
    (Posture::Crouch, Posture::Prone, 0.666_666_7),
    (Posture::Prone, Posture::Stand, 0.766_666_65),
    (Posture::Prone, Posture::Crouch, 0.8),
];
/// Frames per second of the player clips' root motion (`Xform` bone keys at 30 fps).
const CLIP_FPS: f32 = 30.0;
/// Minimum duration of `JumpDelayTimer` after landing from a jump (`bundle.bin` `JumpDelayTimer`:
/// `0.17..0.20 s`; live 2026-12-05 `live-20261205e` c=1416 `+2` ticks, `live-20261205f` c=733
/// `+3..4` ticks and c=1780 `+3` ticks: client ignored jump presses within `0.20 s` of landing
/// and continued into `Sprint 3049`).
const JUMP_DELAY_S: f32 = 0.20;
/// How fast the way of a body that walked or ran off an edge (a fall, no jump) turns to the keys'
/// way, rad/s. Observed (2026-12-09): over 400 retail own falls off an edge whose keys' way turned
/// 20 degrees or more, a turn cap of 40 to 50 deg/s left a mean gap of 10 degrees to retail's way
/// (a turn at once 22, no turn 15); in a live fall the client's body turned 1.66 degrees a record
/// (50 deg/s) while the server took the keys' way at once and pulled the player.
const FALL_TURN_RATE_RAD_S: f32 = 50.0 * std::f32::consts::PI / 180.0;
/// Mid-air horizontal key control shares of `jump_speed_mps` in the body's frame: `3.0 / 5.5`
/// (`0.545`) forward and `1.8 / 5.5` (`0.327`) side/back, scaled by `FRAC_1_SQRT_2` on diagonals
/// (`live-20261205f` 44 airborne turning ticks: `0.098 m/s` mean error while keeping straight-ahead
/// jumps at exact `jump_speed_mps` for any liftoff speed).
const AIR_CTRL_FWD_SHARE: f32 = 3.0 / SPRINT_SPEED_MPS;
const AIR_CTRL_SIDE_SHARE: f32 = 1.8 / SPRINT_SPEED_MPS;
const AIR_CTRL_BACK_SHARE: f32 = 1.8 / SPRINT_SPEED_MPS;
/// The cosine between a record's key way and the body's heading under which the keys turn the
/// body (the velocity steps toward the new way at a turn's rate).
const TURN_DOT_MAX: f32 = 0.999;
/// How fast a turn of the camera or the stick under a right angle steps the velocity toward the
/// new way, m/s² (Inferred from the live records of key turns in [`Character::key_step`]).
const SPRINT_TURN_ACCEL_MPS2: f32 = 42.0;
/// How fast a turn of the camera or the stick past a right angle steps the velocity toward the
/// new way, m/s² (Inferred from the live records of key turns in [`Character::key_step`]).
const SHARP_TURN_ACCEL_MPS2: f32 = 84.0;
/// The time a turn of the move keys takes to bring the velocity to the new way, s: the turn's
/// rate is the velocity change it needs over this time, set when the keys change and kept to the
/// turn's end. Observed (retail key ledgers, 2026-12-15 scan of 1,183: 8,871 key turns of 30 to
/// 99 degrees from a run that followed the old keys): the ways after the first and second records
/// fit 0.085 s best (8.7 degrees root mean square; each 10-degree size alone 0.080 to 0.100 s),
/// where the old two rates (42 m/s² under a right angle, 84 past it) gave 9.9 degrees.
const KEY_TURN_BLEND_S: f32 = 0.085;
/// The forward root of the step-up clip (`unarmed_stepup`, anim start 0.05 s, 0.75 s): frame and
/// distance, m; linear between keys.
const STEP_UP_FORWARD_ROOT: [(u8, f32); 15] = [
    (0, 0.0),
    (4, 0.0),
    (5, 0.02),
    (6, 0.05),
    (7, 0.13),
    (8, 0.22),
    (9, 0.31),
    (10, 0.41),
    (11, 0.52),
    (12, 0.62),
    (13, 0.7),
    (14, 0.79),
    (15, 0.87),
    (16, 0.96),
    (22, 0.96),
];
/// The lift of the step-up clip: frame and share of the obstacle's height (the clip's root
/// rises 1.0 m; `TraversalFixUp` `FixupZ` fits it to the obstacle's top). Observed, retail
/// `12a_msq_15_defeatnavigator` 164.93 s: a jump at a 1.14 m box put the own place on its top
/// (91.42 m) 0.4 s after the press, where this lift is whole at 0.37 s.
const STEP_UP_LIFT_ROOT: [(u8, f32); 11] = [
    (0, 0.0),
    (3, 0.0),
    (4, 0.08),
    (5, 0.18),
    (6, 0.28),
    (7, 0.51),
    (8, 0.72),
    (9, 0.88),
    (10, 0.98),
    (11, 1.0),
    (22, 1.0),
];
/// The forward root of the low mantle clip (`unarmed_mantle_low`, joint `Xform`): frame and
/// distance, m; linear between keys. Observed (60 retail own `Mantle_Low` climbs, 2026-12-09):
/// from 100 ms to 600 ms after the climb's first record every climb went 0.45 m on (the root
/// 0.46 m), the speed at the press aside ([`MANTLE_KEPT_S`]); the obstacle's depth does not
/// scale it.
const MANTLE_LOW_FORWARD_ROOT: [(u8, f32); 15] = [
    (0, 0.0),
    (3, 0.014),
    (6, 0.056),
    (9, 0.124),
    (12, 0.219),
    (15, 0.338),
    (18, 0.472),
    (21, 0.59),
    (24, 0.693),
    (27, 0.782),
    (30, 0.861),
    (33, 0.927),
    (36, 0.97),
    (39, 0.993),
    (42, 1.0),
];
/// The lift of the low mantle: record of the climb and share of the obstacle's height. Observed
/// (the 60 retail climbs of [`MANTLE_LOW_FORWARD_ROOT`], median per record): the body rose 14%
/// in the climb's first record and stood on the top 18 records (600 ms) after it. The clip's own
/// root (1.25 m in 19 frames) rises later (18% at 100 ms where retail rose 45%); why is Unknown.
const MANTLE_LOW_LIFT: [(u8, f32); 19] = [
    (0, 0.14),
    (1, 0.17),
    (2, 0.33),
    (3, 0.45),
    (4, 0.5),
    (5, 0.54),
    (6, 0.6),
    (7, 0.64),
    (8, 0.68),
    (9, 0.74),
    (10, 0.78),
    (11, 0.82),
    (12, 0.87),
    (13, 0.9),
    (14, 0.93),
    (15, 0.96),
    (16, 0.98),
    (17, 0.99),
    (18, 1.0),
];
/// The forward root of the high mantle clip (`unarmed_mantle_high`, joint `Xform`): frame and
/// distance, m. Observed (40 retail own `Mantle_High` climbs, 2026-12-09): the body held still
/// from 367 ms to 700 ms as the root does, and went 0.30 to 0.42 m on from 800 ms to 1,200 ms
/// (the root 0.35 m).
const MANTLE_HIGH_FORWARD_ROOT: [(u8, f32); 16] = [
    (0, 0.0),
    (3, 0.065),
    (6, 0.15),
    (9, 0.228),
    (11, 0.25),
    (21, 0.25),
    (24, 0.273),
    (27, 0.332),
    (30, 0.412),
    (33, 0.514),
    (36, 0.626),
    (39, 0.73),
    (42, 0.818),
    (45, 0.905),
    (48, 0.973),
    (51, 1.0),
];
/// The lift of the high mantle clip (its root rises 2.5 m; `TraversalFixUp` fits it to the
/// obstacle): frame and share. Observed (the 40 retail climbs of [`MANTLE_HIGH_FORWARD_ROOT`],
/// median per record): within 0.02 of this share in every record, on the top 37 records after
/// the climb's first.
const MANTLE_HIGH_LIFT: [(u8, f32); 14] = [
    (0, 0.0),
    (3, 0.024),
    (6, 0.068),
    (9, 0.128),
    (12, 0.216),
    (15, 0.328),
    (18, 0.448),
    (21, 0.564),
    (24, 0.668),
    (27, 0.768),
    (30, 0.872),
    (33, 0.952),
    (36, 0.996),
    (37, 1.0),
];
/// The keys of a clip's root: frame and value, linear between keys ([`clip_root`]).
type ClipKeys = &'static [(u8, f32)];
/// How long a mantle keeps the speed of its press, s. Observed (the retail climbs of
/// [`MANTLE_LOW_FORWARD_ROOT`] and [`MANTLE_HIGH_FORWARD_ROOT`]): a climb pressed at 4 m/s or
/// more went 0.43 to 0.48 m past the clip's root in its first three records and no farther; one
/// pressed under 1.5 m/s went 0.0 to 0.07 m past it.
const MANTLE_KEPT_S: f32 = 0.1;
/// How long the vault's `HorizontalFixup` carries the body over the obstacle, s, by the clip the
/// runner plays (`Vault` `TraversalFixUp` with `AnimationMarkerName` `HorizontalFixup`,
/// `BaseAnimationLength`: 1.25 for `Vault_Low`, 0.8 for `Vault` (`Vault_HigherThan_1.05`,
/// `MovingBackwards`), 0.45 for `Vault_Low_Thin`). Own rule, as the mantle's: the clips' roots are
/// not read, so the body goes evenly over that time.
const VAULT_LOW_XY_S: f32 = 1.25;
/// See [`VAULT_LOW_XY_S`].
const VAULT_HIGH_XY_S: f32 = 0.8;
/// See [`VAULT_LOW_XY_S`].
const VAULT_LOW_THIN_XY_S: f32 = 0.45;
/// How long the vault lifts the body to the obstacle's top, s, by the clip the runner plays (the
/// first `Vault` `TraversalFixUp`, `ScaleZ`, `BaseAnimationLengthZ`: 0.65 for `Vault_Low`, 0.9
/// for `Vault`, 1.1 for `Vault_Low_Thin`). Own rule: the lift goes evenly over that time.
const VAULT_LOW_Z_S: f32 = 0.65;
/// See [`VAULT_LOW_Z_S`].
const VAULT_HIGH_Z_S: f32 = 0.9;
/// See [`VAULT_LOW_Z_S`].
const VAULT_LOW_THIN_Z_S: f32 = 1.1;
/// The fastest speed the step-up keeps of the body's (`StepUp` `InheritVelocityMaxSpeed` 6), m/s.
const STEP_UP_KEPT_MAX_MPS: f32 = 6.0;
/// How fast the kept speed falls in the step-up (`StepUp` `Decel` 20), m/s².
const STEP_UP_KEPT_DECEL_MPS2: f32 = 20.0;
/// The rounding of a speed taken back from a step's length, m/s (a sprint's 5.5 m/s step on flat
/// ground measures 5.4999995).
const SPEED_ROUNDING_MPS: f32 = 1e-3;
/// The stick's tilt below which a stick move goes at its row's `MinSpeed`, and above which at
/// the row's full speed; between, the speed goes from one to the other
/// (`playeractions_nav.actionlist`, `playeractions_sprint.actionlist`: the move rows'
/// `AnalogInputOverride="LeftAnalog"`, `UseAnalogInputToModulateSpeed="true"`, Min 0.2 and
/// Max 0.8).
const STICK_SLOW_TILT: f32 = 0.2;
const STICK_FULL_TILT: f32 = 0.8;
/// The move rows' `MinSpeed` (m/s) for a stick barely tilted: standing, crouched and prone.
const STICK_STAND_MIN_SPEED_MPS: f32 = 1.40;
const STICK_CROUCH_MIN_SPEED_MPS: f32 = 0.80;
/// See [`STICK_STAND_MIN_SPEED_MPS`].
const STICK_PRONE_MIN_SPEED_MPS: f32 = 0.18;
/// The share of the stick's tilt an axis needs to count as that direction's key: the sine of
/// 22.5°, half of the action lists' 45° direction sectors (Inferred).
const STICK_AXIS_SHARE: f32 = 0.383;

/// What the keys of one input record ask for.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Intent {
    /// Forward (1), back (-1) or neither (0).
    pub forward: i8,
    /// Right (1), left (-1) or neither (0).
    pub right: i8,
    /// The jump key is held.
    pub jump: bool,
    /// The walk toggle is pressed in this record.
    pub walk_toggle: bool,
    /// The block key is held.
    pub block: bool,
    /// The dodge key is held.
    pub dodge: bool,
    /// The crouch toggle is pressed in this record.
    pub crouch_toggle: bool,
    /// The prone toggle is pressed in this record.
    pub prone_toggle: bool,
    /// The walk key is held.
    pub walk: bool,
    /// A game pad's left stick: right and forward, each -1 to 1; its move replaces the keys'
    /// ([`Intent::with_stick`]).
    pub stick: Option<[f32; 2]>,
    /// The angle [`Intent::toward_stick`] turned the record's yaw by from the camera's, rad: the
    /// camera's yaw is the record's yaw plus it (0 when the stick did not turn it). The facing
    /// entries read the camera's yaw ([`Character::turn_body`]).
    pub stick_turn_rad: f32,
}

impl Intent {
    /// This intent with no move: no direction key, stick, jump or dodge; the toggles and the
    /// held block and walk keys stay.
    #[must_use]
    pub const fn without_moves(self) -> Self {
        Self {
            forward: 0,
            right: 0,
            jump: false,
            dodge: false,
            stick: None,
            ..self
        }
    }

    /// This intent with the toggles that take a body held in `body` to `desired`, and no other
    /// (each posture change is one toggle: [`Posture::crouch_toggled`],
    /// [`Posture::prone_toggled`]).
    #[must_use]
    pub fn toward_posture(self, body: Posture, desired: Posture) -> Self {
        let crouch_toggle = body != desired && body.crouch_toggled() == desired;
        Self {
            crouch_toggle,
            prone_toggle: body != desired && !crouch_toggle,
            ..self
        }
    }

    /// This intent with the left stick `stick` (`None` at rest): its move replaces the keys',
    /// and its axes stand in for the direction keys where the rules ask for a key (back,
    /// block, dodge): an axis with at least [`STICK_AXIS_SHARE`] of the tilt.
    pub fn with_stick(self, stick: Option<[f32; 2]>) -> Self {
        let Some([right, forward]) = stick else {
            return self;
        };
        let tilt = right.hypot(forward);
        let key = |axis: f32| {
            if axis.abs() >= STICK_AXIS_SHARE * tilt {
                if axis > 0.0 { 1 } else { -1 }
            } else {
                0
            }
        };
        Self {
            forward: key(forward),
            right: key(right),
            stick,
            ..self
        }
    }

    /// The intent of a game pad's move that runs where its stick points, and the yaw it faces
    /// there, from the camera yaw `camera_yaw`: a tilted stick with no block or aim becomes a
    /// forward run with the stick's tilt, facing the camera yaw turned by the stick (the client
    /// turns the stick by the camera, [`key_direction`]). Live 2026-11-17: a controller player
    /// who pulled the stick back turned round and ran on its own screen; the server read a back
    /// key, and the others saw it walk backwards facing the camera. Any other intent keeps the
    /// camera yaw.
    pub fn toward_stick(self, camera_yaw: f32) -> (Self, f32) {
        match self.stick {
            Some([right, forward]) if !self.block => {
                let stick_turn_rad = right.atan2(forward);
                (
                    Self {
                        forward: 1,
                        right: 0,
                        stick: Some([0.0, right.hypot(forward)]),
                        stick_turn_rad,
                        ..self
                    },
                    camera_yaw - stick_turn_rad,
                )
            }
            _ => (self, camera_yaw),
        }
    }

    /// The intent of the held direction keys, without a jump or a walk toggle.
    pub fn of_keys(forward: bool, back: bool, left: bool, right: bool) -> Self {
        Self {
            forward: i8::from(forward) - i8::from(back),
            right: i8::from(right) - i8::from(left),
            ..Self::default()
        }
    }

    /// Whether a direction key is held or the stick is tilted.
    pub const fn moves(self) -> bool {
        self.forward != 0 || self.right != 0 || self.stick.is_some()
    }

    /// The intent of a rider: the posture toggles, the walk toggle, the block and the dodge do
    /// not reach the body (`playeractions_mount.actionlist`: no posture or block action while
    /// `IsMounted`, and the dodge key is the mount's dash, input 67 held in 99 % of the retail
    /// records while the mount stamina drained against 21 % of the others).
    const fn mounted(self) -> Self {
        Self {
            walk_toggle: false,
            block: false,
            dodge: false,
            crouch_toggle: false,
            prone_toggle: false,
            ..self
        }
    }
}

/// One input record for the character.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharacterInput {
    /// The keys.
    pub intent: Intent,
    /// The camera yaw (radians; 0 faces north, positive turns west).
    pub yaw: f32,
    /// The record's frame time, s.
    pub dt_s: f32,
}

/// How the body holds itself (`playeractions_postureinput.actionlist`: the mannequin tags
/// `Stand`, `Crouch` and `Prone`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Posture {
    /// Standing.
    #[default]
    Stand,
    /// Crouching.
    Crouch,
    /// Lying prone.
    Prone,
}

impl Posture {
    /// The posture after a press of the crouch toggle (`ToggleCrouch`: `Crouch_Desired`, or
    /// `Stand_Desired` when crouching).
    const fn crouch_toggled(self) -> Self {
        match self {
            Self::Crouch => Self::Stand,
            Self::Stand | Self::Prone => Self::Crouch,
        }
    }

    /// The posture after a press of the prone toggle (`ToggleProne`: `Prone_Desired`, or
    /// `Stand_Desired` when prone).
    const fn prone_toggled(self) -> Self {
        match self {
            Self::Prone => Self::Stand,
            Self::Stand | Self::Crouch => Self::Prone,
        }
    }
}

/// The shapes of the player's character controller (`CharacterControllerResizeTypes`: the
/// action lists' `IfCanResizeCharacterController` `ResizeType`), in the order of the client's
/// resize type numbers (`FUN_14415c800`: 0 `Default`, 1 `Crouch`, 2 `Prone`, 3 `Mount`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapsuleShape {
    /// Standing: the capsule of the character's shape ([`PLAYER_CAPSULE_LINE_M`]).
    Default,
    /// Crouching.
    Crouch,
    /// Lying prone.
    Prone,
    /// Riding a mount.
    Mount,
}

impl CapsuleShape {
    /// Every shape, in the order of the client's resize type numbers.
    pub const ALL: [Self; 4] = [Self::Default, Self::Crouch, Self::Prone, Self::Mount];

    /// Half the shape's middle line, m: the standing shape's half of [`PLAYER_CAPSULE_LINE_M`],
    /// the others' from the resize params. Inferred: a resize param's half height is half the
    /// middle line, as the standing shape's `m_height` is its middle line (half a whole capsule
    /// could not be 0.17 m with the 0.41 m radius). The radius stays [`PLAYER_RADIUS_M`]
    /// (Inferred: the resize params hold no radius).
    const fn half_line_m(self) -> f32 {
        match self {
            Self::Default => PLAYER_CAPSULE_LINE_M / 2.0,
            Self::Crouch => CROUCH_CAPSULE_HALF_LINE_M,
            Self::Prone => PRONE_CAPSULE_HALF_LINE_M,
            Self::Mount => MOUNT_CAPSULE_HALF_LINE_M,
        }
    }

    /// The shape's height from the feet to its top, m: its middle line and a radius at each end.
    pub const fn height_m(self) -> f32 {
        2.0 * (PLAYER_RADIUS_M + self.half_line_m())
    }
}

/// A speed and how fast it is reached, from one action list row.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pace {
    speed_mps: f32,
    acceleration_mps2: f32,
    deceleration_mps2: f32,
}

impl Pace {
    /// A row whose speed rises and falls at the same rate.
    const fn even(speed_mps: f32, rate_mps2: f32) -> Self {
        Self {
            speed_mps,
            acceleration_mps2: rate_mps2,
            deceleration_mps2: rate_mps2,
        }
    }

    /// This pace of a move row for a stick tilted to `stick` (`None`: the keys) in `posture`:
    /// [`STICK_SLOW_TILT`] or less goes at the posture's `MinSpeed`, [`STICK_FULL_TILT`] or more
    /// at the row's speed, and between them the speed goes from one to the other.
    fn tilted(self, stick: Option<[f32; 2]>, posture: Posture) -> Self {
        let Some([right, forward]) = stick else {
            return self;
        };
        let min_speed_mps = match posture {
            Posture::Stand => STICK_STAND_MIN_SPEED_MPS,
            Posture::Crouch => STICK_CROUCH_MIN_SPEED_MPS,
            Posture::Prone => STICK_PRONE_MIN_SPEED_MPS,
        };
        let share = ((right.hypot(forward) - STICK_SLOW_TILT)
            / (STICK_FULL_TILT - STICK_SLOW_TILT))
            .clamp(0.0, 1.0);
        let slowest = min_speed_mps.min(self.speed_mps);
        Self {
            speed_mps: slowest + (self.speed_mps - slowest) * share,
            ..self
        }
    }
}

/// A mount's speeds on one surface (a `MountMovementData` row's `<Surface>MaxSpeed`,
/// `WalkSpeed`, `SlowWalkSpeed`, `Accel`, `Decel`, `WalkAccel` and `WalkDecel`; mounts study,
/// run 15) and its turn rates (`<Surface>TurnRate*` and `WalkTurnRate`).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MountPace {
    /// The run, m/s.
    pub run_mps: f32,
    /// With the walk key, m/s.
    pub walk_mps: f32,
    /// With the walk key and the slow walk setting (6271), m/s.
    pub slow_walk_mps: f32,
    /// How fast the run is reached, m/s².
    pub acceleration_mps2: f32,
    /// How fast the speed falls, m/s².
    pub deceleration_mps2: f32,
    /// How fast the walk is reached, m/s².
    pub walk_acceleration_mps2: f32,
    /// How fast the walk's speed falls, m/s².
    pub walk_deceleration_mps2: f32,
    /// The turn rates with keys and mouse.
    pub turn: MountTurn,
    /// The turn rates with a game pad.
    pub turn_gamepad: MountTurn,
    /// The turn rate of the walk.
    pub walk_turn_rate: f32,
}

/// A mount's turn rates on one surface for one input device: the share of the angle left to the
/// facing target that each 1/30 s turns, by the mount's speed ([`MountTurn::rate_at`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MountTurn {
    /// `TurnRateMinSpeed`, `TurnRateMidSpeed` and `TurnRateMaxSpeed`, m/s.
    pub speeds_mps: [f32; 3],
    /// `TurnRateAtMinSpeed`, `TurnRateAtMidSpeed` and `TurnRateAtMaxSpeed`.
    pub rates: [f32; 3],
}

impl MountTurn {
    /// The turn rates of one device's `rates`.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "turn speeds of a few metres per second and shares under 1"
    )]
    const fn of(rates: TurnRates) -> Self {
        let [min, mid, max] = rates.speeds;
        let [at_min, at_mid, at_max] = rates.rates;
        Self {
            speeds_mps: [min as f32, mid as f32, max as f32],
            rates: [at_min as f32, at_mid as f32, at_max as f32],
        }
    }

    /// The turn rate at the mount's speed `speed_mps` (`FUN_142b27320`, Observed): the rate at
    /// the min speed below it, the rate at the max speed from it, else linear between the rates
    /// of the min and mid speeds or of the mid and max speeds.
    pub fn rate_at(&self, speed_mps: f32) -> f32 {
        let [min, mid, max] = self.speeds_mps;
        let [at_min, at_mid, at_max] = self.rates;
        let between = |from: f32, to: f32, rate_from: f32, rate_to: f32| {
            (rate_to - rate_from) * ((speed_mps - from) / (to - from)) + rate_from
        };
        if speed_mps >= max {
            at_max
        } else if speed_mps >= mid {
            between(mid, max, at_mid, at_max)
        } else if speed_mps >= min {
            between(min, mid, at_min, at_mid)
        } else {
            at_min
        }
    }
}

/// A mount's speeds on each surface (client enum `MountMovementSurfaces`) and its dash.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MountPaces {
    /// On a road.
    pub on_road: MountPace,
    /// Off the roads.
    pub off_road: MountPace,
    /// In very shallow water ([`WaterDepth::VeryShallow`]).
    pub very_shallow_water: MountPace,
    /// In shallow water ([`WaterDepth::Shallow`]).
    pub shallow_water: MountPace,
    /// Swimming.
    pub deep_water: MountPace,
    /// `DashSpeedScaler`: the dash's share of the run.
    pub dash_speed_scale: f32,
    /// `DashAccelScaler`: the dash's share of the acceleration.
    pub dash_acceleration_scale: f32,
}

impl MountPace {
    /// The speeds of one surface's `speeds`.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "mount speeds of a few metres per second"
    )]
    pub const fn of(speeds: SurfaceSpeeds) -> Self {
        Self {
            run_mps: speeds.max_speed as f32,
            walk_mps: speeds.walk_speed as f32,
            slow_walk_mps: speeds.slow_walk_speed as f32,
            acceleration_mps2: speeds.acceleration as f32,
            deceleration_mps2: speeds.deceleration as f32,
            walk_acceleration_mps2: speeds.walk_acceleration as f32,
            walk_deceleration_mps2: speeds.walk_deceleration as f32,
            turn: MountTurn::of(speeds.turn),
            turn_gamepad: MountTurn::of(speeds.turn_gamepad),
            walk_turn_rate: speeds.walk_turn_rate as f32,
        }
    }

    /// These speeds and turn rates moved a `share` (0 to 1) of the way to `to`'s.
    fn toward(self, to: Self, share: f32) -> Self {
        let blend = |from: f32, to: f32| from + (to - from) * share;
        let turn = |from: MountTurn, to: MountTurn| MountTurn {
            speeds_mps: std::array::from_fn(|index| {
                blend(from.speeds_mps[index], to.speeds_mps[index])
            }),
            rates: std::array::from_fn(|index| blend(from.rates[index], to.rates[index])),
        };
        Self {
            run_mps: blend(self.run_mps, to.run_mps),
            walk_mps: blend(self.walk_mps, to.walk_mps),
            slow_walk_mps: blend(self.slow_walk_mps, to.slow_walk_mps),
            acceleration_mps2: blend(self.acceleration_mps2, to.acceleration_mps2),
            deceleration_mps2: blend(self.deceleration_mps2, to.deceleration_mps2),
            walk_acceleration_mps2: blend(self.walk_acceleration_mps2, to.walk_acceleration_mps2),
            walk_deceleration_mps2: blend(self.walk_deceleration_mps2, to.walk_deceleration_mps2),
            turn: turn(self.turn, to.turn),
            turn_gamepad: turn(self.turn_gamepad, to.turn_gamepad),
            walk_turn_rate: blend(self.walk_turn_rate, to.walk_turn_rate),
        }
    }

    /// The share of the angle left that its rider's body turns in 1/30 s at the mount's speed
    /// `speed_mps` (`FUN_142b27320`, Observed: the client's turn rate of an
    /// `InputRelativeFacing` with `UseMountTurnRate`): the walk's rate while it walks (Inferred:
    /// the mount's walking state, which `MountWalk`'s `MountSetWalking` sets with the walk key),
    /// else the game pad's rates while `gamepad` (bit 26 of the client's input state), else the
    /// keys' rates. Live 2026-12-11 (sim-2 to sim-4, client trace `ownaction-body-20261211a`,
    /// 11,690 mounted records in `MountNavWalk`): the client's yaw after each record was this
    /// rule's within 0.02 degrees (median; 99th percentile 0.33 degrees). The speed is the body's
    /// on the ground plane; the client's is its velocity's length (Inferred: the same on level
    /// ground).
    pub fn turn_rate(&self, speed_mps: f32, gamepad: bool, walking: bool) -> f32 {
        if walking {
            self.walk_turn_rate
        } else if gamepad {
            self.turn_gamepad.rate_at(speed_mps)
        } else {
            self.turn.rate_at(speed_mps)
        }
    }
}

impl MountPaces {
    /// The speeds of `surface`.
    const fn on(&self, surface: MountSurface) -> MountPace {
        match surface {
            MountSurface::OnRoad => self.on_road,
            MountSurface::OffRoad => self.off_road,
            MountSurface::InVeryShallowWater => self.very_shallow_water,
            MountSurface::InShallowWater => self.shallow_water,
            MountSurface::InDeepWater => self.deep_water,
        }
    }

    /// The speeds of a mount `on_s` s on `surface` after it came from `left` (`FUN_145c50570`,
    /// Observed): off the roads right after a road, the road's speeds for [`MOUNT_ROAD_HOLD_S`],
    /// then linear to the off road speeds over [`MOUNT_ROAD_EASE_S`]; else the surface's own
    /// speeds at once.
    fn after(&self, surface: MountSurface, left: MountSurface, on_s: f32) -> MountPace {
        let own = self.on(surface);
        if surface != MountSurface::OffRoad || left != MountSurface::OnRoad {
            return own;
        }
        if on_s <= MOUNT_ROAD_HOLD_S {
            self.on_road
        } else if on_s < MOUNT_ROAD_HOLD_S + MOUNT_ROAD_EASE_S {
            self.on_road
                .toward(own, (on_s - MOUNT_ROAD_HOLD_S) / MOUNT_ROAD_EASE_S)
        } else {
            own
        }
    }

    /// The speeds of the movement row `movement`.
    #[allow(clippy::cast_possible_truncation, reason = "dash scales near 1")]
    pub fn of(movement: &MountMovement) -> Self {
        Self {
            on_road: MountPace::of(movement.on(MountSurface::OnRoad)),
            off_road: MountPace::of(movement.on(MountSurface::OffRoad)),
            very_shallow_water: MountPace::of(movement.on(MountSurface::InVeryShallowWater)),
            shallow_water: MountPace::of(movement.on(MountSurface::InShallowWater)),
            deep_water: MountPace::of(movement.on(MountSurface::InDeepWater)),
            dash_speed_scale: movement.dash_speed_scale as f32,
            dash_acceleration_scale: movement.dash_acceleration_scale as f32,
        }
    }
}

/// A body on a mount: the mount's speeds, the surface under it, and the rider's dash and slow
/// walk.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct Mounted {
    paces: MountPaces,
    /// The speeds of the surface under the mount now.
    pace: MountPace,
    /// The surface under the mount now.
    surface: MountSurface,
    /// The surface it was on before.
    left: MountSurface,
    /// How long it has been on `surface`, s.
    surface_s: f32,
    dashing: bool,
    slow_walk: bool,
    /// The velocity the running mount action keeps, from the start of its fragment.
    kept: Option<KeptPlay>,
}

impl Mounted {
    /// The speed the keys of `intent` ask for (`playeractions_mount.actionlist` `MountWalk`:
    /// the walk key walks, slowly with the slow walk setting; `MountDash`: the dash scales the
    /// run).
    fn pace(&self, intent: Intent) -> Pace {
        let pace = self.pace;
        if intent.walk {
            return Pace {
                speed_mps: if self.slow_walk {
                    pace.slow_walk_mps
                } else {
                    pace.walk_mps
                },
                acceleration_mps2: pace.walk_acceleration_mps2,
                deceleration_mps2: pace.walk_deceleration_mps2,
            };
        }
        let (speed, acceleration) = if self.dashing {
            (
                pace.run_mps * self.paces.dash_speed_scale,
                pace.acceleration_mps2 * self.paces.dash_acceleration_scale,
            )
        } else {
            (pace.run_mps, pace.acceleration_mps2)
        };
        Pace {
            speed_mps: speed,
            acceleration_mps2: acceleration,
            deceleration_mps2: pace.deceleration_mps2,
        }
    }
}

/// The root of a clip of root keys `keys` (frame and distance) at `at_s` seconds, m: linear
/// between its keys, its last key after them.
fn clip_root(keys: &[(u8, f32)], at_s: f32) -> f32 {
    let frame = at_s * CLIP_FPS;
    keys.windows(2)
        .find(|pair| frame < f32::from(pair[1].0))
        .map_or(keys[keys.len() - 1].1, |pair| {
            let ((from, start), (to, end)) = (pair[0], pair[1]);
            let share = (frame - f32::from(from)) / f32::from(to - from);
            start + (end - start) * share.max(0.0)
        })
}

/// How long a clip of root keys `keys` moves, s.
fn clip_length_s(keys: &[(u8, f32)]) -> f32 {
    f32::from(keys[keys.len() - 1].0) / CLIP_FPS
}

/// A jump's step-up under way (`StepUp`): the clip's root and the speed it keeps move the body
/// along the way it pressed, onto the obstacle's top.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct StepUp {
    /// The jump's step-up, or a mantle.
    climb: Climb,
    /// The direction of the step-up (a unit vector in the ground plane).
    direction: [f32; 2],
    /// The height of its feet at the press, m.
    from_m: f32,
    /// The obstacle's height over its feet, m.
    rise_m: f32,
    /// The speed it keeps, m/s.
    kept_mps: f32,
    /// Seconds since the press.
    at_s: f32,
}

/// What a traversal climbs with.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(from = "ClimbForm", into = "ClimbForm")]
enum Climb {
    /// The jump's step-up (`StepUp`): its clip's root and the speed it keeps.
    StepUp,
    /// A mantle (`Mantle`: `ClearMotion`, `FixupZ` onto the obstacle's top): along its way by
    /// the clip's forward root (`forward`) and the press's speed for [`MANTLE_KEPT_S`], up by the
    /// clip's lift (`lift`, a share of the obstacle's height), both read at the start of each
    /// record of the climb; it ends where the runner ends the action, or at the end of the root.
    Mantle { forward: ClipKeys, lift: ClipKeys },
    /// A vault (`Vault`: `ClearMotion`, `AnimationDrivenMotion` with `DisableGravity`, then
    /// `TraversalFixUp` onto the top and `HorizontalFixup` over it): the body goes evenly over
    /// `xy_s` to `reach_m` ahead (the obstacle's face, its length and a capsule radius past it)
    /// and up to the top over `z_s`; it ends where the runner ends the action, or at the later of
    /// the two times, and falls to the floor there.
    Vault { xy_s: f32, z_s: f32, reach_m: f32 },
}

/// The carried form of a [`Climb`] (a handoff carries the body): a mantle by the clip whose
/// roots it reads ([`TraversalClip::mantle_roots`]).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
enum ClimbForm {
    StepUp,
    Mantle(TraversalClip),
    Vault { xy_s: f32, z_s: f32, reach_m: f32 },
}

impl From<Climb> for ClimbForm {
    fn from(climb: Climb) -> Self {
        match climb {
            Climb::StepUp => Self::StepUp,
            Climb::Mantle { forward, .. } => {
                let (high_forward, _) = TraversalClip::MantleHigh.mantle_roots();
                Self::Mantle(if std::ptr::eq(forward, high_forward) {
                    TraversalClip::MantleHigh
                } else {
                    TraversalClip::MantleLow
                })
            }
            Climb::Vault { xy_s, z_s, reach_m } => Self::Vault { xy_s, z_s, reach_m },
        }
    }
}

impl From<ClimbForm> for Climb {
    fn from(form: ClimbForm) -> Self {
        match form {
            ClimbForm::StepUp => Self::StepUp,
            ClimbForm::Mantle(clip) => {
                let (forward, lift) = clip.mantle_roots();
                Self::Mantle { forward, lift }
            }
            ClimbForm::Vault { xy_s, z_s, reach_m } => Self::Vault { xy_s, z_s, reach_m },
        }
    }
}

/// The carried form of a body's place (a handoff carries the body): x, y, z in metres.
mod position_form {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::movement::Position;

    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "the signature `serde(with)` asks for"
    )]
    pub(super) fn serialize<S: Serializer>(at: &Position, to: S) -> Result<S::Ok, S::Error> {
        [at.x, at.y, at.z].serialize(to)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Position, D::Error> {
        let [x, y, z] = <[f32; 3]>::deserialize(from)?;
        Ok(Position { x, y, z })
    }
}

/// The carried form of a [`Traversal`] (a handoff carries the body; the type is
/// `nw-formats`'s): its `TraversalTypes` number.
mod traversal_form {
    use nw_formats::mannequin_motion::Traversal;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::TraversalClip;

    const STEP_UP: u8 = 0;
    const VAULT: u8 = 1;
    const MANTLE: u8 = 2;
    const INVALID: u8 = 3;

    const fn number(traversal: Traversal) -> u8 {
        match traversal {
            Traversal::StepUp => STEP_UP,
            Traversal::Vault => VAULT,
            Traversal::Mantle => MANTLE,
            Traversal::Invalid => INVALID,
        }
    }

    const fn of(number: u8) -> Traversal {
        match number {
            STEP_UP => Traversal::StepUp,
            VAULT => Traversal::Vault,
            MANTLE => Traversal::Mantle,
            _ => Traversal::Invalid,
        }
    }

    #[allow(clippy::ref_option, reason = "the signature `serde(with)` asks for")]
    pub(super) fn serialize<S: Serializer>(
        traversal: &Option<Traversal>,
        to: S,
    ) -> Result<S::Ok, S::Error> {
        traversal.map(number).serialize(to)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<Option<Traversal>, D::Error> {
        Ok(Option::<u8>::deserialize(from)?.map(of))
    }

    /// A started traversal and its clip.
    pub(super) mod start {
        use nw_formats::mannequin_motion::Traversal;
        use serde::{Deserialize, Deserializer, Serialize, Serializer};

        use super::{TraversalClip, number, of};

        #[allow(clippy::ref_option, reason = "the signature `serde(with)` asks for")]
        pub(in super::super) fn serialize<S: Serializer>(
            start: &Option<(Traversal, TraversalClip)>,
            to: S,
        ) -> Result<S::Ok, S::Error> {
            start
                .map(|(traversal, clip)| (number(traversal), clip))
                .serialize(to)
        }

        pub(in super::super) fn deserialize<'de, D: Deserializer<'de>>(
            from: D,
        ) -> Result<Option<(Traversal, TraversalClip)>, D::Error> {
            Ok(Option::<(u8, TraversalClip)>::deserialize(from)?
                .map(|(traversal, clip)| (of(traversal), clip)))
        }
    }
}

/// The clip the runner plays for its vault or mantle (`Vault` and `Mantle`
/// `ChangeActionFragment`): it sets the climb's times. The runner, not the body, picks it, so the
/// body climbs in the time of the clip the client plays (live 2026-12-08, client trace: a 2.37 m
/// wall that the runner and the client both climbed with `Mantle_Low`, the body in the high
/// clip's time by its own height rule).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TraversalClip {
    /// `Vault_Low`, the vault action's own fragment.
    #[default]
    VaultLow,
    /// `Vault`: an obstacle over 1.05 m, or a vault moving back.
    Vault,
    /// `Vault_Low_Thin`: an obstacle 1.05 to 1.3 m high and under 0.5 m long.
    VaultLowThin,
    /// `Mantle_Low`, the mantle action's own fragment.
    MantleLow,
    /// `Mantle_High`: an obstacle 2.2 to 5 m high within 1.5 m.
    MantleHigh,
}

impl TraversalClip {
    /// The clip of the fragment `fragment`; `None` for a fragment of no vault or mantle.
    #[must_use]
    pub fn of(fragment: &str) -> Option<Self> {
        [
            ("Vault_Low", Self::VaultLow),
            ("Vault", Self::Vault),
            ("Vault_Low_Thin", Self::VaultLowThin),
            ("Mantle_Low", Self::MantleLow),
            ("Mantle_High", Self::MantleHigh),
        ]
        .into_iter()
        .find(|(name, _)| fragment.eq_ignore_ascii_case(name))
        .map(|(_, clip)| clip)
    }

    /// The seconds of a vault's `HorizontalFixup` and of its lift ([`VAULT_LOW_XY_S`],
    /// [`VAULT_LOW_Z_S`]); a mantle's clip gives the vault action's own fragment.
    const fn vault_seconds(self) -> (f32, f32) {
        match self {
            Self::Vault => (VAULT_HIGH_XY_S, VAULT_HIGH_Z_S),
            Self::VaultLowThin => (VAULT_LOW_THIN_XY_S, VAULT_LOW_THIN_Z_S),
            Self::VaultLow | Self::MantleLow | Self::MantleHigh => (VAULT_LOW_XY_S, VAULT_LOW_Z_S),
        }
    }

    /// The forward root and the lift of a mantle's clip ([`MANTLE_LOW_FORWARD_ROOT`],
    /// [`MANTLE_LOW_LIFT`]); a vault's clip gives the mantle action's own fragment.
    const fn mantle_roots(self) -> (ClipKeys, ClipKeys) {
        match self {
            Self::MantleHigh => (&MANTLE_HIGH_FORWARD_ROOT, &MANTLE_HIGH_LIFT),
            Self::VaultLow | Self::Vault | Self::VaultLowThin | Self::MantleLow => {
                (&MANTLE_LOW_FORWARD_ROOT, &MANTLE_LOW_LIFT)
            }
        }
    }
}

/// A land dodge under way: the player's script runner's dodge action moves the body by its
/// clip's root ([`DrivenStep`]) and turns it by its facing entries ([`BodyFacing`]).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct Dodge {
    /// It plays a back clip (`BackNav`), whose way into a forward sprint resets the speed after
    /// one `25 m/s²` frame.
    is_back: bool,
    /// The runner's clip motion moved it in a record.
    moved: bool,
}

/// How a held jump pad effect scales the body's next jump (its kind's scale, such as
/// [`HIGH_JUMP_SCALE`], times the effect's `JumpModScalar`): its rise and its speed along the
/// ground plane. The rise is its animation's root motion, which [`JUMP_SPEED_MPS`] and
/// [`GRAVITY_MPS2`] fit: the up scale multiplies both, so the height at each moment of the rise
/// is the scale times the plain jump's and the top comes as late. From the top on the body falls
/// as from an edge ([`FALL_GRAVITY_MPS2`]) and keeps its speed along the ground plane. Observed:
/// the nine retail `GM_JumpPad_High` launches fell 1.10, 2.25, 3.79 and 5.4 to 5.7 m 0.4, 0.6,
/// 0.8 and 1.0 s after their top, a plain fall from a slow start (0.8, 1.8, 3.1 and 4.9 m from
/// rest), and went on at 6.8 to 7.0 m/s along the ground.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JumpScale {
    /// The share of the jump's speed along the ground plane.
    pub along: f32,
    /// The share of the jump's rise.
    pub up: f32,
}

impl JumpScale {
    /// The scale of a jump pad effect's `JumpModType` and `JumpModScalar`.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a scalar of 1 or less in the data"
    )]
    pub fn of(modifier: JumpModifier) -> Self {
        let scalar = modifier.scalar as f32;
        let kind = match modifier.kind {
            JumpKind::High => HIGH_JUMP_SCALE,
            JumpKind::Long => LONG_JUMP_SCALE,
            JumpKind::Super => SUPER_JUMP_SCALE,
        };
        Self {
            along: kind.along * scalar,
            up: kind.up * scalar,
        }
    }
}

/// Where the character is between the floors.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
enum Vertical {
    /// On a floor.
    Grounded,
    /// A jump before the lift: records left, and whether it stands still meanwhile (a
    /// standing jump) or goes on along the floor (a moving one).
    WindUp { left: u8, standing: bool },
    /// In a jump, rising at `rise` m/s (falling below 0).
    Jumping(f32),
    /// Falling off a floor, rising at this speed (falling below 0).
    Falling(f32),
}

/// The pulls down on a body in the air, m/s²: while it rises, and from its top on.
#[derive(Debug, Clone, Copy, PartialEq)]
struct AirPull {
    rising_mps2: f32,
    falling_mps2: f32,
}

impl AirPull {
    /// The same pull up and down.
    const fn even(pull_mps2: f32) -> Self {
        Self {
            rising_mps2: pull_mps2,
            falling_mps2: pull_mps2,
        }
    }
}

/// A player's character as the server moves it.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Character {
    #[serde(with = "position_form")]
    position: Position,
    speed_mps: f32,
    /// The direction of its motion (a unit vector in the ground plane).
    heading: [f32; 2],
    /// The direction its last record's motion went before a wall turned it: the way its
    /// traversal detection looks ([`Character::traversal_way`]).
    traversal_way: [f32; 2],
    walking: bool,
    vertical: Vertical,
    jump_held: bool,
    /// The jump under way started on the move (not a standing jump).
    moving_jump: bool,
    /// The speed a moving jump holds on the ground plane ([`Character::holds_jump_speed`]).
    jump_speed_mps: f32,
    /// Horizontal velocity captured when a moving jump lifts off (`WindUp -> Jumping`), used as
    /// the base vector for CryEngine mid-air steering.
    jump_liftoff_vel: [f32; 2],
    /// Seconds left of `JumpDelayTimer` after landing from a jump ([`JUMP_DELAY_S`]).
    jump_delay_s: f32,
    /// The jump's step-up under way.
    step_up: Option<StepUp>,
    /// The traversal action its runner runs (`Vault`, `Mantle`, `StepUp`).
    #[serde(with = "traversal_form")]
    traversal: Option<Traversal>,
    /// A traversal action its runner started that the body did not take up yet.
    #[serde(with = "traversal_form::start")]
    traversal_start: Option<(Traversal, TraversalClip)>,
    /// It swims: it ended the record before at the swim depth.
    swimming: bool,
    dodge_held: bool,
    /// Seconds left of a swim dash.
    dash_s: f32,
    posture: Posture,
    /// The land dodge under way.
    dodge: Option<Dodge>,
    /// Seconds it has sprinted standing (`Sprint_TravelMode` installed).
    sprint_s: f32,
    /// Seconds left of a posture change ([`POSTURE_CHANGE_S`]).
    posture_change_s: f32,
    /// Its equip load category. A handoff does not carry it: the sim sets it from the gear
    /// before each record.
    #[serde(skip)]
    equip_load: EquipLoad,
    /// A held status effect keeps it from sprinting (`NoSprint`).
    no_sprint: bool,
    /// The scale of the held jump pad effect (`EffectCategories` `JumpPads`), if any. The sim
    /// sets it from the held effects before each record.
    #[serde(skip)]
    jump_pad: Option<JumpScale>,
    /// The jump pad scale of the jump under way: the one held at the jump's press, kept to its
    /// landing (the client keeps the modifier through the jump and fall states and clears it as
    /// the fall state ends, `FUN_1423f5430`).
    #[serde(default)]
    launch: Option<JumpScale>,
    /// The body falls from the top of a pad jump: it keeps the jump's speed along the ground.
    #[serde(default)]
    pad_fall: bool,
    /// A fragment's `ForceWalk` marker holds the body at `Stand_Walk` / `Crouch_Walk` speed
    /// ([`Character::set_force_walk`]).
    force_walk: bool,
    /// Seconds left of the road boost.
    road_haste_s: f32,
    /// The road boost's action is on (`Traversal_Road_Sprint_Speed_Boost` installed): the
    /// body is on a road and refreshes the boost.
    road_boost_on: bool,
    /// Seconds left while combat keeps the road boost off.
    combat_s: f32,
    /// Its weapon is drawn: it faces the camera and strafes ([`Character::set_faces_camera`]).
    faces_camera: bool,
    /// Right-click is a shield/weapon block rather than a ranged/throw aim
    /// ([`Character::set_blocks_not_aims`]).
    blocks_not_aims: bool,
    /// The player's runner plays `Idle` on its base layer ([`Character::set_base_idle`]).
    base_idle: bool,
    /// The block key was held on the previous `key_step` record.
    was_blocking: bool,
    /// The last record's motion was the keys' ([`Character::key_step`]): keys that reverse it
    /// slow it first. A dodge's, a landing's, a step-up's or an action's motion is none.
    keys_moved: bool,
    /// The move keys (forward, right) of the last [`Character::key_step`] record.
    #[serde(default)]
    turn_keys: (i8, i8),
    /// The rate of the turn of the move keys under way, m/s² ([`KEY_TURN_BLEND_S`]).
    #[serde(default)]
    key_turn_mps2: Option<f32>,
    /// A land dodge ended on the previous record (the next key record may brake along the dodge
    /// heading if reversing, or stop immediately at `0 m/s` if a fast roll ends with no keys).
    just_dodged: bool,
    /// The dodge that just ended was a back/no-key dodge (`BackNav`).
    just_dodged_back: bool,
    /// Decelerating from dodge speed (`~8.4..9.1 m/s`) down to key target speed with no 1-tick lag
    /// (at `25 m/s²` into back-strafe, `20 m/s²` into sprint; live 2026-12-05 `live-20261205d`
    /// c=1282, c=1521, c=1735, c=1782, c=2219, c=6011).
    post_dodge_decel: bool,
    /// Braking out of a dodge into an opposing movement key (`25 m/s²` along the old dodge
    /// heading, live 2026-12-05 `live-20261205c` c=579..582).
    dodge_braking: bool,
    /// The last keys' record moved backwards while standing (`intent.forward < 0`, `Strafe_*`):
    /// transitioning directly into a standing sprint resets client velocity to zero and accelerates
    /// from rest (live 2026-12-05 `live-20261205a` c=4798 Flail, c=6095 Hatchet, c=9306 Life
    /// Staff: all 3 dropped from `4.0 m/s` to `0.66 -> 1.32 -> 1.97 -> 2.65 m/s`).
    moving_back: bool,
    /// The body's yaw (radians, positive turns left): the facing entries of the player's script
    /// runner turn it ([`facing_step`]); a body with no runner faces the camera. `None` before
    /// its first record.
    body_yaw: Option<f32>,
    /// What the player's script runner gave for the record; `None` for a body with no runner.
    /// A handoff does not carry it: the runner gives it again with each record.
    #[serde(skip)]
    action_motion: Option<ActionMotion>,
    /// The start ([`DrivenStep::fragment_start_us`]) of the root-only fragment during which an
    /// attack's motion moved the body: the attack took that clip's root.
    attack_fragment_us: Option<u64>,
    /// An attack's motion started ([`Character::start_attack_motion`]) and has not yet moved the
    /// body: its first driven record takes the fragment it plays in as
    /// [`Character::attack_fragment_us`].
    #[serde(default)]
    attack_fragment_open: bool,
    /// What the `OnEnter` of the facing activity that turns the body saved.
    facing_enter: Option<FacingEnter>,
    /// The slide of the player's `Sprint_*_180` turn clip ([`Self::set_sprint_180_root`]); none:
    /// no turn clip, so no turn slide.
    sprint_180_root: Option<Sprint180Root>,
    /// Active direct `Sprint_LeftToRight_180` / `Sprint_RightToLeft_180` slide
    /// ([`Sprint180Root`]) `(old_heading, new_heading, next_tick_index)` (live 2026-12-05
    /// `live-20261205b` c=699..711, c=1112..1124; `live-20261205c` c=303..305, c=358..360,
    /// c=811..813).
    sprint_180_step: Option<([f32; 2], [f32; 2], u8)>,
    /// Braking inside a standing pure side-sprint 180 reversal (`Sprint_RightToLeft_180` /
    /// `Sprint_LeftToRight_180`); crossing zero arms `sprint_180_exit`.
    sprint_180_braking: bool,
    /// Remaining ticks (2 -> 1 -> 0) of `Sprint_180` root-motion push-off (`3.35 -> 5.50 m/s`,
    /// live 2026-12-05 `live-20261205b` c=609..611, c=658..660, c=708..710).
    sprint_180_exit: u8,
    /// A side reversal after a brief stop waits for the runner's side sprint 180
    /// ([`Self::set_sprint_180_turns`]) to enter its [`Sprint180Root`] slide.
    stop_180_pending: bool,
    /// The runner plays a side sprint 180 (`Sprint_RightToLeft_180`, `Sprint_LeftToRight_180`)
    /// in this record ([`Self::set_sprint_180_turns`]).
    sprint_180_turns: bool,
    /// The runner started its side sprint 180 in this record.
    sprint_180_starts: bool,
    /// Consecutive key-release stop ticks on the ground (0 while moving).
    stop_ticks: u8,
    /// Resuming movement in a new direction while still coasting from a `Nav_Stop` (`stop_ticks > 0`):
    /// blends 2D velocity at `pace.acceleration_mps2` (`20 m/s²`) rather than mid-sprint `42/84 m/s²`
    /// (`live-20261205i` c=4004..4010: `0.00 m/s` error vs `0.38 m` drift).
    resuming_from_stop: bool,
    /// The current stop began from a short move (`sprint_s < 0.27 s`, speed `< 4.5 m/s`), which
    /// decelerates at `25 m/s²` after the first release tick (live 2026-12-05 `live-20261205b`
    /// c=396/412/425).
    stopped_from_short: bool,
    /// Actual horizontal speed (m/s) integrated on the previous `key_step` tick.
    last_moved_mps: f32,
    /// Previous `key_step` tick was accelerating with 1-tick lag (`before_mps < self.speed_mps`).
    was_accelerating: bool,
    /// The previous record slid along a wall (`next != free`), so its heading deflection is wall
    /// slide rather than a player key turn.
    wall_slid: bool,
    /// The mount it rides.
    mount: Option<Mounted>,
}

/// The height of a swimming body's feet in the sea at `sea_level_m`.
pub fn swim_floor(sea_level_m: f32) -> f32 {
    sea_level_m - SWIM_DEPTH_M
}

/// The height of a swimming body's feet at (`x`, `y`) of `ground`, with the sea at
/// `sea_level_m`, when water is there (the local surface: a lake's, a river's, the sea's).
pub fn swim_floor_at(
    ground: &(impl Ground + ?Sized),
    x: f32,
    y: f32,
    sea_level_m: f32,
) -> Option<f32> {
    ground.water_surface(x, y, sea_level_m).map(swim_floor)
}

/// Wraps an angle in radians into `(-PI, PI]`.
fn wrap_angle(mut angle: f32) -> f32 {
    while angle > std::f32::consts::PI {
        angle -= std::f32::consts::TAU;
    }
    while angle <= -std::f32::consts::PI {
        angle += std::f32::consts::TAU;
    }
    angle
}

/// The most records of a `Sprint_*_180` turn's slide the body follows ([`Sprint180Root`]).
const SPRINT_180_SLIDE_MAX_RECORDS: usize = 16;
/// The first speed after a `Sprint_*_180` turn's slide, m/s: the record after the clip's root
/// turned the new way (live 2026-12-05 `live-20261205b` c=609..611, c=658..660, c=708..710).
const SPRINT_180_EXIT_FIRST_MPS: f32 = 3.35;
/// Milliseconds in a second.
const MS_PER_SECOND: f32 = 1_000.0;

/// The slide of a `Sprint_LeftToRight_180` / `Sprint_RightToLeft_180` turn: the speed of the
/// clip's root along its x axis in each record from the turn's start, m/s, negative while it
/// slides on the old heading, up to the first record that goes the new way (the content table's
/// `fragment_roots` row of `Sprint_LeftToRight_180`; the two clips mirror each other). Observed:
/// the root gives `-7.16, -6.57, -5.43, -3.76, -2.41, -1.81, -1.29, -0.86, -0.51, 0.05` m/s, and
/// the client's records of the 2026-12-10 VM test fit it as they fit the live 2026-12-05 speeds
/// (129 records: 31.0% within 0.01 m, 99.2% within 0.3 m, worst 0.305 m for both).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Sprint180Root {
    /// The speeds, m/s; the first `records` hold.
    speeds_mps: [f32; SPRINT_180_SLIDE_MAX_RECORDS],
    /// How many records the slide takes.
    records: u8,
}

impl Sprint180Root {
    /// The slide of the turn clip whose root is `motion`; `None` when its root does not slide
    /// one way and then go the other within [`SPRINT_180_SLIDE_MAX_RECORDS`] records.
    pub fn of(motion: &nw_content::player_attacks::AttackMotion) -> Option<Self> {
        let step_s = motion.step_ms / MS_PER_SECOND;
        let along = |pair: &[[f32; 2]]| (pair[1][0] - pair[0][0]) / step_s;
        let mut moves = motion.offsets.windows(2).map(along);
        let first = moves.next().filter(|speed| *speed != 0.0)?;
        let old_way = -first.signum();
        let mut speeds_mps = [0.0; SPRINT_180_SLIDE_MAX_RECORDS];
        for (record, speed) in std::iter::once(first).chain(moves).enumerate() {
            let signed = speed * old_way;
            *speeds_mps.get_mut(record)? = signed;
            if signed >= 0.0 {
                return Some(Self {
                    speeds_mps,
                    records: u8::try_from(record + 1).ok()?,
                });
            }
        }
        None
    }

    /// The speed of the turn's record `record` from its start: the slide's, then
    /// [`SPRINT_180_EXIT_FIRST_MPS`] in the record after it; `None` after that.
    fn speed_at(&self, record: u8) -> Option<f32> {
        match record.cmp(&self.records) {
            std::cmp::Ordering::Less => Some(self.speeds_mps[usize::from(record)]),
            std::cmp::Ordering::Equal => Some(SPRINT_180_EXIT_FIRST_MPS),
            std::cmp::Ordering::Greater => None,
        }
    }
}

/// The unit vector in the ground plane of camera yaw `yaw`: forward and right.
pub fn yaw_axes(yaw: f32) -> ([f32; 2], [f32; 2]) {
    let (sin, cos) = yaw.sin_cos();
    ([-sin, cos], [cos, sin])
}

/// Degrees to radians as the client's facing activities turn them (`DAT_147f41094`, Observed).
const FACING_DEG_TO_RAD: f32 = 0.017_453_3;
/// Degrees to radians as `InputRelativeFacing` turns its `ForceTurnAwayFromCameraAngleTolerance`
/// (`DAT_147f41098`, Observed).
const TURN_AWAY_DEG_TO_RAD: f32 = 0.017_453_294;
/// The frame rate an exponential `TurnRate` counts in: the share turns in each 1/30 s
/// (`_DAT_14808c56c` 30.0000286, Observed).
const EXPONENTIAL_TURN_FRAME_RATE: f32 = 30.000_028;
/// The smallest turn a `CameraRelativeFacing` with `UseCameraDirOnEnterState` takes, rad
/// (`DAT_147f4108c`, Observed: `FUN_142a92940` applies a smaller step only without the flag).
const CAMERA_DIR_ON_ENTER_MIN_STEP_RAD: f32 = 0.01;
/// The largest share of the angle an exponential turn takes in a frame: all of it.
const FULL_TURN_SHARE: f32 = 1.0;

/// How the body turns while a running action's facing activity holds
/// (`InputRelativeFacing`, `CameraRelativeFacing`): its entry as the player's script runner
/// picks it (`nw_sim_core::cage_runner::CageRunner::body_motion`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyFacing {
    /// `TurnRate`: with [`Self::exponential`] the share of the angle left that 1/30 s turns,
    /// else degrees a second ([`nw_formats::mannequin_motion::CameraFacing::turn_rate`]).
    pub turn_rate: f32,
    /// `UseExponentialTurnRate`.
    pub exponential: bool,
    /// What it turns the body toward.
    pub aim: FacingAim,
    /// The activity's install: the running action (its place in the runner's order and the
    /// runner clock it was installed at) and the activity's place in the action. A value the
    /// body did not have in the record before is the activity's `OnEnter`.
    pub activity: (usize, u64, usize),
}

/// What a [`BodyFacing`] turns the body toward.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FacingAim {
    /// `InputRelativeFacing`: the way of its move inputs as the camera sees it.
    Input {
        /// The move inputs' way now, right and forward (a unit vector, or zero for no input):
        /// the entry's `RightInput` less `LeftInput` and `ForwardInput` less `BackwardInput`,
        /// or the stick of `AnalogInputOverride` when it is tilted, turned round with
        /// `InvertAnalogInput` (`FUN_142b29fd0`, Observed).
        way: [f32; 2],
        /// `RepeatInitialInput`: the way of the activity's `OnEnter`, not the way now.
        repeat_initial_input: bool,
        /// `ForceLeftTurnWhenAngleGreaterThan`, degrees: a target on the right more than this
        /// far away turns the body left.
        force_left_above_deg: f32,
        /// `ForceTurnAwayFromCameraAngleTolerance`, degrees (0: none): a body turned more than
        /// a right angle and less than a right angle and this from the camera's way turns
        /// toward the camera's side.
        turn_away_tolerance_deg: f32,
        /// `UseMountTurnRate` 1 or 2: the mount's turn rate takes the entry's.
        mount: Option<MountFacing>,
    },
    /// `CameraRelativeFacing`: the camera's way.
    Camera {
        /// `FaceTheCamera`: the way back toward the camera.
        face_the_camera: bool,
        /// `UseCameraDirOnEnterState`: the camera's way at the activity's `OnEnter`.
        on_enter: bool,
    },
}

/// An `InputRelativeFacing` entry with `UseMountTurnRate` (`playeractions_mount.actionlist`
/// `MountNav` and `MountNavBack`): the body turns at its mount's rate ([`MountPace::turn_rate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountFacing {
    /// The record's game pad flag: the mount's game pad rates.
    pub gamepad: bool,
    /// `IsBackwardsMountMovement` with `UseMountTurnRate` 2: the target is the input way turned
    /// round (`FUN_142b277d0` times it by -1, `DAT_147f41510`, Observed).
    pub reversed: bool,
}

/// What a facing activity's `OnEnter` saved: the activity and the input way and the camera's
/// way then ([`FacingAim`]).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct FacingEnter {
    activity: (usize, u64, usize),
    way: [f32; 2],
    camera_forward: [f32; 2],
}

/// The clip-driven motion of a record (`AnimationDrivenMotion`): the root motion of the played
/// fragment's clip in the record, times the `MotionMultiplier` of the activity's entry that
/// holds, as the player's script runner gives it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrivenStep {
    /// The move in the body's frame, right and forward, m.
    pub local_m: [f32; 2],
    /// The action plays its back clip (the `BackNav` tag is on).
    pub back: bool,
    /// The clip's root alone moves the body: the entry keeps no velocity (`InheritVelocity` and
    /// `InheritXyVelocityOnly` off: its enter clears the kept velocity, `FUN_144843d30`) and no
    /// key motion activity of the action holds ([`crate::cage_runner::CageRunner::body_motion`]).
    pub root_only: bool,
    /// When the fragment whose root this is started, runner clock µs: which fragment it is.
    pub fragment_start_us: u64,
    /// The velocity the entry keeps when no key motion activity of the action holds
    /// (`InheritVelocity` or `InheritXyVelocityOnly` on): the body moves by the root plus it.
    pub kept: Option<KeptVelocity>,
    /// How the clip turns the body in this record; `None` where the server does not turn the
    /// body by the clip (every action but the runner's turning clips,
    /// [`crate::cage_runner::TURNING_CLIP_FRAGMENTS`]).
    pub turn: Option<ClipTurn>,
}

/// How a clip turns the body in one record ([`DrivenStep::turn`]), rad, counter-clockwise seen
/// from above: its root's yaw from the fragment's start at the record's start, and the yaw it
/// turns in the record (the content table's root yaws, [`nw_content::player_cage::FragmentRoot`]).
/// Inferred: the client turns the body by the root's yaw times the entry's `RotationMultiplier`
/// (1 in `Sprint_180_Turn`), as it moves it by the root's place times its `MotionMultiplier`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipTurn {
    /// The root's yaw from the fragment's start at the record's start.
    pub from_rad: f32,
    /// The yaw the root turns in the record.
    pub by_rad: f32,
}

/// The velocity an `AnimationDrivenMotion` entry keeps from the body's motion at its start
/// (`playeractions_mount.actionlist`: `MountJump` keeps up to 15 m/s less 6 m/s, `MountStop` up
/// to 15 m/s braked at 18 m/s²).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeptVelocity {
    /// The most speed it keeps, m/s (`InheritVelocityMaxSpeed`); below 0 it keeps none.
    pub max_mps: f32,
    /// The speed taken off the kept velocity at the start, m/s
    /// (`ReduceInitialInheritedXYVelocity`).
    pub reduce_initial_mps: f32,
    /// How fast the kept velocity falls, right and forward, m/s² (`Decel`).
    pub decel_mps2: [f32; 2],
}

/// The velocity a mounted body keeps through the fragment that started at `fragment_start_us`
/// ([`KeptVelocity`]), on the ground plane, m/s.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
struct KeptPlay {
    fragment_start_us: u64,
    velocity_mps: [f32; 2],
}

/// What the player's script runner gives the body for a record: its facing and its clip-driven
/// motion. A body that never gets one (no runner: a replay, a test) faces the camera.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ActionMotion {
    /// The facing entry of the running action that has one; `None`: no facing activity runs,
    /// and the body does not turn.
    pub facing: Option<BodyFacing>,
    /// The clip-driven motion of the running action that has one.
    pub driven: Option<DrivenStep>,
    /// The brake, m/s², of the last started running action whose key motion entry gives the
    /// keys no speed ([`nw_formats::mannequin_motion::KeyMotion::holds`]): the keys do not move
    /// the body while it runs. Live 2026-12-11 (client trace, records 59164 to 59168): through
    /// `Land_Normal` the client body stood (0, 0, 0, 0.21 m/s) with forward and left held; its
    /// `CharacterRelativeMovement` has `Speed` 0 and `Decel` 100.
    pub key_hold_brake_mps2: Option<f32>,
    /// The key motion of the last started running ability step whose key motion entry gives
    /// the keys a speed ([`AbilityKeys`]): the keys move the body at that speed, and the
    /// ability's fragment root does not hold it.
    pub ability_keys: Option<AbilityKeys>,
    /// The key speed of the free move action's row while the bow's hip shot plays
    /// (`Bow_Hipfire_Movespeed`: 2.25 m/s, `Accel` and `Decel` 25): the keys move the body at
    /// that speed, rising and falling at its brake (the row's `Accel` and `Decel` are equal).
    pub hip_fire_keys: Option<AbilityKeys>,
}

/// The key motion of an ability step that the keys move (`CharacterRelativeMovement` with a
/// `Speed` above 0). Observed (`playeractions_ability_greataxe.actionlist`, build 25810808):
/// `GreatAxe_Whirlwind` gives 4 m/s on its `Whirlwind_Translation` marker (8 m/s with
/// `Upgrade_Greataxe_Whirlwind_Speed`) and 0.25 m/s off it, `Decel` 10; live 2026-12-11 (VM,
/// client trace `ownaction-body-20261211a`, records 10898 to 10912) the client body went about
/// 0.26 m a record through the spin with the forward key held.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbilityKeys {
    /// `Speed` to the right and forward, m/s.
    pub speed_mps: [f32; 2],
    /// `Decel`, m/s² (the largest part).
    pub brake_mps2: f32,
}

impl AbilityKeys {
    /// The speed of the keys along the way `(right, forward)` (any length): each part of the
    /// way at its own axis's speed. Inferred: the client scales each axis of the input by its
    /// `Speed` part.
    fn speed_along(self, way: [f32; 2]) -> f32 {
        let length = way[0].hypot(way[1]);
        if length <= f32::EPSILON {
            return 0.0;
        }
        (way[0] / length * self.speed_mps[0]).hypot(way[1] / length * self.speed_mps[1])
    }
}

/// The body's yaw after `dt_s` of facing `facing` from yaw `yaw`, with the camera at
/// `camera_yaw` and `enter` saved at the activity's `OnEnter`. Observed (the C text of
/// `InputRelativeFacing::OnUpdate` `FUN_142b277d0` and `CameraRelativeFacing::OnUpdate`
/// `FUN_142a92940`, build 25810808):
///
/// - The step: linear, `TurnRate` degrees a second; exponential, `1 - (1 - TurnRate)^(dt * 30)`
///   of the angle. An exponential `TurnRate` over 1 (the sprint posture changes' 75, 125 and
///   250) gives the client a negative base, whose result is Unknown: here it turns the whole
///   angle (Inferred).
/// - Input: the target is the input way turned by the camera yaw of this frame (with
///   `RepeatInitialInput` too), turned round for a backwards mount ([`MountFacing::reversed`]);
///   no input turns nothing. The step is at most the angle. A target on the right turns the
///   body right unless it is more than `ForceLeftTurnWhenAngleGreaterThan` away, which turns it
///   left. With a `ForceTurnAwayFromCameraAngleTolerance` the force-left rule is not read, and a
///   body more than a right angle and at most a right angle and the tolerance from the camera's
///   way turns toward the camera's side (right when the camera's way is on its right).
/// - Camera: the target is the camera's way (`FaceTheCamera`: back toward the camera), or the
///   camera's way at `OnEnter` with `UseCameraDirOnEnterState`; the step is at most the angle,
///   and with `UseCameraDirOnEnterState` a step under 0.01 rad is not taken.
fn facing_step(
    yaw: f32,
    facing: &BodyFacing,
    camera_yaw: f32,
    enter: &FacingEnter,
    dt_s: f32,
) -> f32 {
    let (forward, _) = yaw_axes(yaw);
    let (camera_forward, camera_right) = yaw_axes(camera_yaw);
    let target = match facing.aim {
        FacingAim::Input {
            way,
            repeat_initial_input,
            mount,
            ..
        } => {
            let [right, ahead] = if repeat_initial_input { enter.way } else { way };
            let toward = [
                camera_right[0] * right + camera_forward[0] * ahead,
                camera_right[1] * right + camera_forward[1] * ahead,
            ];
            if mount.is_some_and(|mount| mount.reversed) {
                [-toward[0], -toward[1]]
            } else {
                toward
            }
        }
        FacingAim::Camera { on_enter: true, .. } => enter.camera_forward,
        FacingAim::Camera {
            face_the_camera, ..
        } => {
            if face_the_camera {
                [-camera_forward[0], -camera_forward[1]]
            } else {
                camera_forward
            }
        }
    };
    let length = target[0].hypot(target[1]);
    if length <= f32::EPSILON {
        return yaw;
    }
    let target = [target[0] / length, target[1] / length];
    let angle = (forward[0] * target[0] + forward[1] * target[1])
        .clamp(-1.0, 1.0)
        .acos();
    let step = if facing.exponential {
        let kept = (FULL_TURN_SHARE - facing.turn_rate.min(FULL_TURN_SHARE))
            .powf(dt_s * EXPONENTIAL_TURN_FRAME_RATE);
        (FULL_TURN_SHARE - kept) * angle
    } else {
        facing.turn_rate * FACING_DEG_TO_RAD * dt_s
    };
    let on_right = forward[1] * target[0] - forward[0] * target[1] > 0.0;
    match facing.aim {
        FacingAim::Input {
            force_left_above_deg,
            turn_away_tolerance_deg,
            ..
        } => {
            let step = step.clamp(0.0, angle);
            let turns_right = if turn_away_tolerance_deg > 0.0 {
                let camera_dot = forward[0] * camera_forward[0] + forward[1] * camera_forward[1];
                let band_edge = (turn_away_tolerance_deg * TURN_AWAY_DEG_TO_RAD
                    + std::f32::consts::FRAC_PI_2)
                    .cos();
                if camera_dot < 0.0 && camera_dot >= band_edge {
                    forward[1] * camera_forward[0] - forward[0] * camera_forward[1] > 0.0
                } else {
                    on_right
                }
            } else {
                on_right && angle <= force_left_above_deg * FACING_DEG_TO_RAD
            };
            wrap_angle(if turns_right { yaw - step } else { yaw + step })
        }
        FacingAim::Camera { on_enter, .. } => {
            let step = step.min(angle);
            let step = if on_right { -step } else { step };
            if on_enter && step.abs() <= CAMERA_DIR_ON_ENTER_MIN_STEP_RAD {
                yaw
            } else {
                wrap_angle(yaw + step)
            }
        }
    }
}

/// Where a body at `from` stops whose step to `to` meets a floor `floor` that rises more than
/// the plain step [`STEP_UP_M`] over its feet and that it does not climb. The faces of the
/// structures already stop a body short of a rise that has a face ([`slide_along_solids`]); a
/// rise that is left has no face the capsule meets. A rise of the terrain (or a slope too steep
/// to walk, [`climbs_walkable_slope`]) is an obstacle the body stays out of: it keeps its place
/// (VM 2026-11-30 05:46:18: a player climbing a slope at 8213.9 4979.8 stood 1.05 m under the
/// terrain, 68.03, with no floor over the feet). A structure's top is one the floor search
/// reads beside the path (the body passes a structure's corner): the body goes on to `to` when
/// its capsule fits there ([`capsule_fits`]), did not fit at `from` either (a body set down in a
/// solid: the slide takes it no deeper into the faces it is in) or leaves a solid it is in at
/// `from` and goes no deeper ([`leaves_solid`]); else it stays at `from`. Observed (rubber1 log 2026-12-03
/// 18:56:17, sim record 2038): a body that passed a box 1.06 m high facing it stood with its
/// feet at 44.97 m in the box, whose top was 46.01 m, where its client stood beside the box.
fn stay_out_of_rise(
    ground: &(impl Ground + ?Sized),
    from: Position,
    to: Position,
    floor: f32,
) -> Position {
    let terrain_rise = ground
        .height_at(to.x, to.y)
        .is_some_and(|terrain| (terrain - floor).abs() <= f32::EPSILON);
    let passes = !terrain_rise
        && (capsule_fits(ground, to, CapsuleShape::Default)
            || !capsule_fits(ground, from, CapsuleShape::Default)
            || leaves_solid(ground, from, to, CapsuleShape::Default));
    if passes {
        to
    } else {
        Position {
            x: from.x,
            y: from.y,
            ..to
        }
    }
}

/// Where a body in the air at `from` stops whose step goes to `to`: a top more than the plain
/// step [`STEP_UP_M`] over its feet there is the side of an obstacle, not a floor it reaches
/// ([`Character::fly`]), and the body stays out of it as a walking body does
/// ([`stay_out_of_rise`]); the faces of the structures stopped it at their sides already
/// ([`slide_along_solids`]). Observed (patched client trace, live 2026-12-09 20:39:37 UTC,
/// records 6937 to 6949, a jump at a box 1.05 m high): the client's body met the box's side in
/// the jump's fourth record and slid along it, while ours flew on into the box at the jump's
/// speed for 9 records (1.1 m apart), mantled from inside it and took the client over.
fn stop_at_side_in_air(
    ground: &(impl Ground + ?Sized),
    from: Position,
    to: Position,
    shape: CapsuleShape,
) -> Position {
    let stop = match ground.floor_at(to.x, to.y, from.z) {
        Some(floor) if floor - from.z > STEP_UP_M => stay_out_of_rise(ground, from, to, floor),
        _ => to,
    };
    keep_head_room(ground, from, stop, shape)
}

/// `to`, the end of a step from `from`, when the body has head room there ([`has_head_room`],
/// the feet at the higher of the two heights) or the step leaves a solid the body is in
/// ([`leaves_solid`]); else `from`'s place at `to`'s height: the body stays out from under a
/// solid lower than itself, as it stays out of a rise. Live 2026-12-10
/// 02:52:38 UTC (sim records 5834 to 5852 at 9585.4 2559.4): the floors under the feet let a
/// walking, then falling body go on under a rock's overhang 0.5 to 0.8 m over its feet, into
/// the hill, where the client stood beside the rock.
fn keep_head_room(
    ground: &(impl Ground + ?Sized),
    from: Position,
    to: Position,
    shape: CapsuleShape,
) -> Position {
    let feet = Position {
        z: from.z.max(to.z),
        ..to
    };
    if from.horizontal_distance(to) <= f32::EPSILON
        || has_head_room(ground, feet, shape)
        || leaves_solid(ground, from, to, shape)
    {
        to
    } else {
        Position {
            x: from.x,
            y: from.y,
            ..to
        }
    }
}

/// Whether a body at `from` with no head room there ([`has_head_room`]: it stands in a solid)
/// steps to `to` no deeper into it: the floor over its feet there (the floor search from the
/// feet, a solid's top) is no higher than at `from`. A body set down in a solid (an unstuck or
/// a teleport) is not held in it, as the client's body leaves it (live 2026-12-11, an unstuck
/// into rocks: the client's body moved out at 0.3 to 0.5 m/s; the client's push-out rule is
/// Unknown), and one that is in a solid goes no further in. The same rule as a character's
/// body ([`crate::AmongCharacters`]).
fn leaves_solid(
    ground: &(impl Ground + ?Sized),
    from: Position,
    to: Position,
    shape: CapsuleShape,
) -> bool {
    let top_over_feet = |at: Position| {
        ground
            .floor_at(at.x, at.y, from.z)
            .map_or(from.z, |floor| floor.max(from.z))
    };
    !has_head_room(ground, from, shape) && top_over_feet(to) <= top_over_feet(from)
}

/// Whether a body at `from` whose step to `to` meets a floor more than the plain step
/// [`STEP_UP_M`] over its feet goes up a walkable slope there: the step is cut into parts so
/// short that the steepest walkable slope ([`MAX_WALKABLE_SLOPE_DEG`]) rises at most a plain
/// step over each, and the floor at the end of each part (`floor_at`, searched from the floor
/// of the part before) lies at most a plain step over the floor before it. A ramp or stairs of
/// a structure that a fast motion climbs in one record rise more than a step over the feet in
/// that record, but less than a step over each part. Observed (VM sim log 2026-12-10, records
/// 5651 to 5686, stairs at 6835.8 2302.2 whose collision rises 0.8 m per metre): a charged
/// heavy's lunge moved the body 0.43 to 0.55 m in a record and the floor ahead lay 0.45 m over
/// its feet; the body stayed at 40.73 m inside the stairs while the client stood on them at
/// 41.48 m, and the corrections pulled the client into the stairs.
fn climbs_walkable_slope(
    from: Position,
    to: Position,
    floor_at: impl Fn(&Position) -> Option<f32>,
) -> bool {
    let length = from.horizontal_distance(to);
    if length <= f32::EPSILON {
        return false;
    }
    let part_m = STEP_UP_M / MAX_WALKABLE_SLOPE_DEG.to_radians().tan();
    let (mut done_m, mut feet_m) = (0.0, from.z);
    while done_m < length {
        done_m = (done_m + part_m).min(length);
        let share = done_m / length;
        let at = Position {
            x: from.x + (to.x - from.x) * share,
            y: from.y + (to.y - from.y) * share,
            z: feet_m,
        };
        match floor_at(&at) {
            Some(floor) if floor - feet_m <= STEP_UP_M => feet_m = floor,
            _ => return false,
        }
    }
    true
}

/// Whether the automatic step-up takes a body at `from` that moves along `way` (a unit vector
/// in the ground plane) onto the step whose edge is at `edge` and whose top stands at `top_m`
/// (the client's step-up detection, `FUN_1441601e0`): its high cast is free
/// ([`high_cast_free`]) and the top holds the body ([`top_holds_body`], its standing space).
/// Observed (live 2026-12-03 17:33 UTC, a loot crate 0.5 m
/// high, client trace `ownaction-body-20261203b` lines 8743 to 8754): facing the crate a capsule
/// off its face, with the crate's end 0.2 m to its side, the client did not step up; the sample
/// a radius to that side lies past the end, on the ground 0.5 m down. Inferred: the edge stands
/// for the client's contact on the face, and the floor search for its casts down.
fn auto_step_up_holds(
    ground: &(impl Ground + ?Sized),
    from: Position,
    way: [f32; 2],
    edge: Position,
    top_m: f32,
) -> bool {
    high_cast_free(ground, from, way) && top_holds_body(ground, edge, way, top_m)
}

/// The longest part of a step that [`slide_along_solids`] moves against the contact planes of
/// one place, m. Inferred: our choice, a quarter of the capsule's radius: the push of a post or
/// an edge turns little over it, a thin rail cannot pass between two parts, and a run's record
/// (0.18 m at 5.5 m/s) takes two parts.
const SLIDE_PART_M: f32 = PLAYER_RADIUS_M / 4.0;
/// How far to each side of a low face [`side_planes`] looks for the top of its solid, m: a
/// step's face has its top at the contact or over it, a steep slope or a wall none within the
/// step. Inferred: our choice, a crack.
const FACE_SIDE_M: f32 = 0.01;
/// How far a solid may reach into the capsule where the capsule still fits ([`capsule_fits`]),
/// m: a body the slide stopped at a solid touches it, within the rounding of its contact. From
/// the retail places on structures: the nearest stood 0.408 m from a solid, 0.002 m inside the
/// radius.
const CAPSULE_FIT_SKIN_M: f32 = 0.002;
/// How far a slide may pass a plane by rounding and still count as on it, m.
const PLANE_ROUNDING_M: f32 = 1e-5;

/// The radius and the rise of a round bottom that rests only on the floor right under its
/// centre ([`Ground::round_floor_at`]): the step test at a face reads that floor, also through
/// the round bottom of the character's ground. Offline 2026-12-14, open world stairs at 2765.5
/// 4480.8 (a retail capture's walk up them): the round bottom's floor at a riser's top edge
/// read the next step, 0.43 m over the feet, and the riser of a 0.31 m step stood the body.
const POINT_BOTTOM_M: f32 = 0.0;

/// The middle line of the capsule of `shape` with its feet at `feet`: its lower and its upper
/// end.
fn capsule_line(feet: Position, shape: CapsuleShape) -> [Position; 2] {
    [
        Position {
            z: feet.z + PLAYER_RADIUS_M,
            ..feet
        },
        Position {
            z: feet.z + shape.height_m() - PLAYER_RADIUS_M,
            ..feet
        },
    ]
}

/// A solid's side that a capsule meets ([`side_planes`]): the unit direction in the ground
/// plane in which it pushes the capsule, how far the capsule may go against it on the ground
/// plane before it touches it, m (negative where the solid reaches into the capsule), and
/// whether the solid is a character's body ([`CapsuleContact::of_character`]).
type SidePlane = ([f32; 2], f32, bool);

/// The sides of the solids of `ground` within `reach_m` of the capsule of `shape` with its feet
/// at `feet`: each contact ([`Ground::capsule_contacts`]) with a face that is no floor (one that
/// faces up less than the steepest walkable slope, [`MAX_WALKABLE_SLOPE_DEG`]) and pushes the
/// capsule along the ground plane, as a plane ([`SidePlane`]). A floor is the floor search's: the
/// body steps onto it or stays out of it ([`Character::walk_floor`]). A face whose contact is
/// lower than the automatic step-up's height ([`AUTO_STEP_UP_M`]) over the feet is a step's face
/// when its solid has a top at the contact or over it on either side of the face
/// ([`FACE_SIDE_M`]): no side when the top is within the plain step ([`STEP_UP_M`]) of the feet,
/// or within the automatic step-up's height and `steps_up` (the contact, the top) says the body
/// steps up onto it. A face that faces down is a solid's underside: its top is the floor under
/// the contact, as the solid's sides block the body where its top is too high. Retail tutorial
/// capture `newchar-retail-2026-09-18` 305.2 s, a low round load on the ship's deck at 578.2
/// 379.7 (top 0.35 m over the deck): its round side's faces below the top face down, the floor
/// under them lies 2 to 7 mm under the contact, and the body slid along it at 0.8 m/s where the
/// client walked on. A face too steep to stand on with no such top (a steep slope, a plank) is
/// a side down to the feet. `contacts` is the list the contacts are read into.
fn side_planes(
    ground: &(impl Ground + ?Sized),
    feet: Position,
    shape: CapsuleShape,
    reach_m: f32,
    mut steps_up: impl FnMut(&CapsuleContact, f32) -> bool,
    contacts: &mut Vec<CapsuleContact>,
) -> Vec<SidePlane> {
    let min_up = MAX_WALKABLE_SLOPE_DEG.to_radians().cos();
    contacts.clear();
    ground.capsule_contacts(
        capsule_line(feet, shape),
        PLAYER_RADIUS_M,
        reach_m,
        contacts,
    );
    let step_top = |contact: &CapsuleContact, push: [f32; 2]| {
        let [x, y, z] = contact.point;
        [FACE_SIDE_M, -FACE_SIDE_M]
            .into_iter()
            .filter_map(|side_m| {
                ground.round_floor_at(
                    x + push[0] * side_m,
                    y + push[1] * side_m,
                    feet.z,
                    POINT_BOTTOM_M,
                    POINT_BOTTOM_M,
                )
            })
            .filter(|top| {
                (*top >= z - FACE_SIDE_M || contact.face[2] < 0.0)
                    && *top <= feet.z + AUTO_STEP_UP_M
            })
            .reduce(f32::min)
    };
    contacts
        .iter()
        .filter(|contact| contact.face[2] < min_up)
        .filter_map(|contact| {
            let across = contact.normal[0].hypot(contact.normal[1]);
            if across <= f32::EPSILON {
                return None;
            }
            let push = [contact.normal[0] / across, contact.normal[1] / across];
            let step = contact.point[2] < feet.z + AUTO_STEP_UP_M
                && step_top(contact, push)
                    .is_some_and(|top| top <= feet.z + STEP_UP_M || steps_up(contact, top));
            (!step).then_some((push, contact.gap_m / across, contact.of_character))
        })
        .collect()
}

/// The part of `want` (a step on the ground plane) that goes into none of `planes` further
/// than it may: the nearest such step to `want`, its part into each plane at most the room
/// before the plane (none where a solid touches or reaches into the capsule: a capsule in a
/// solid may leave it but not go deeper). The planes cut the ground plane to a convex region
/// that holds the stand-still, so the nearest step is `want` itself, `want` slid onto one
/// plane, or a corner of two.
fn clip_to_planes(want: [f32; 2], planes: &[SidePlane]) -> [f32; 2] {
    let along = |a: [f32; 2], b: [f32; 2]| a[0] * b[0] + a[1] * b[1];
    let free = |way: [f32; 2]| {
        planes
            .iter()
            .all(|(push, room_m, _)| -along(way, *push) <= room_m.max(0.0) + PLANE_ROUNDING_M)
    };
    if free(want) {
        return want;
    }
    let on_plane = planes.iter().map(|(push, room_m, _)| {
        let off = -room_m.max(0.0) - along(want, *push);
        [want[0] + push[0] * off, want[1] + push[1] * off]
    });
    let corners = planes.iter().enumerate().flat_map(|(first, a)| {
        planes[first + 1..].iter().filter_map(move |b| {
            let determinant = a.0[0] * b.0[1] - a.0[1] * b.0[0];
            (determinant.abs() > f32::EPSILON).then(|| {
                let (room_a, room_b) = (-a.1.max(0.0), -b.1.max(0.0));
                [
                    (room_a * b.0[1] - room_b * a.0[1]) / determinant,
                    (a.0[0] * room_b - b.0[0] * room_a) / determinant,
                ]
            })
        })
    });
    let off = |way: &[f32; 2]| (way[0] - want[0]).hypot(way[1] - want[1]);
    on_plane
        .chain(corners)
        .filter(|way| free(*way))
        .min_by(|a, b| off(a).total_cmp(&off(b)))
        .unwrap_or([0.0, 0.0])
}

/// A step of [`slide_along_solids`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slide {
    /// Where the step ends: its height is the step's end's.
    pub end: Position,
    /// Whether it passed a step's face that the automatic step-up takes.
    pub stepped: bool,
    /// Whether a character's body took part of the step.
    pub met_character: bool,
}

/// Where the capsule of `shape` at `from` goes on its step to `to` on the ground plane, sliding
/// along the sides of the solids it meets ([`side_planes`]): in parts of at most
/// [`SLIDE_PART_M`], each the part of its share of the step that goes into no side further than
/// the side's room ([`clip_to_planes`]), as the client's character controller moves its capsule
/// against the planes of its contacts. A part that a side stops whole ends the slide. The height
/// stays `to`'s; `to` itself where no side takes a part. With `step_up` (the way of a body that
/// the automatic step-up may take: a move toward where it faces), a step's face up to the
/// automatic step-up's height is no side where the step-up takes the body
/// ([`auto_step_up_holds`], from the face's contact); the answer then also says whether it
/// passed such a face ([`Slide`]). Live 2026-12-03 17:33 UTC (client trace `ownaction-body-20261203b` lines
/// 8743 to 8754): facing a loot crate 0.5 m high whose top did not hold the body, the client
/// stood against its face and did not step up.
///
/// The client: its character controller (`CharacterControllerComponent`, `FUN_140953900`) keeps
/// a manifold of contact planes, each with its point, normal, velocity, the hit fraction of its
/// cast and its plane distance, and marks a plane steeper than its maximum slope as a blocker
/// (`CharacterDriller` `ManifoldUpdate` `ManifoldPlane` `HitFraction` `PlaneDistance`
/// `IsMaxSlopeBlocker`, `FUN_1410fc930`): Observed (strings of the function). Inferred: it
/// solves the motion against those planes, so a capsule that meets a face keeps the part of its
/// step along it, and one that meets an edge, a post or a rail goes round it; the solver's code
/// is Unknown.
///
/// Before, a step's walls were rays: one at 1.3 m over the feet along the step, upright lines at
/// the capsule's radius and, for the rest of a stopped step, tries turned 15° at a time. A rail,
/// a post or a fence the rays missed or met at a face turned away from the step stopped the body
/// where the client slid on. Observed: live 2026-12-14 (sim log, Prydwen and the town at
/// 7359-7380 3732-3747): a run along a railing with the forward key stood 10 to 26 records at a
/// time with its keys held, a metre apart, where the client ran on; Amrine, offline on the
/// level's collision 2026-12-13: a body walking 20° into the 1.2 m stone ridge at 671.5 693.0
/// stood there for good, and one at the door frame post at 885.3 601.2 too. Kept from the rules
/// before: a loot crate 0.5 m high stops a strafe at its face and the body slides along it (live
/// 2026-12-03 17:33:04 UTC, sim record 8785); an iron supply cart's table 0.77 m over the feet
/// stops the body at its edge (live 2026-12-09 17:12 UTC, client trace records 6748 to 6772); a
/// strafe into a plank sloped 71° stops at the plank where the round bottom meets it (live
/// 2026-12-12, sim records 21024 to 21035); a body that meets two faces at once walks on along
/// the corner as far as it is free (move physics study 2026-11-21, `mb-pirateplan` 164.9 s).
pub fn slide_along_solids(
    ground: &(impl Ground + ?Sized),
    from: Position,
    to: Position,
    shape: CapsuleShape,
    step_up: Option<[f32; 2]>,
) -> Slide {
    let step = [to.x - from.x, to.y - from.y];
    let step_m = step[0].hypot(step[1]);
    let mut slide = Slide {
        end: to,
        stepped: false,
        met_character: false,
    };
    if step_m <= f32::EPSILON {
        return slide;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a few parts of one record's step"
    )]
    let parts = (step_m / SLIDE_PART_M).ceil().max(1.0) as u32;
    #[allow(clippy::cast_precision_loss, reason = "a few parts")]
    let share = (parts as f32).recip();
    let part = [step[0] * share, step[1] * share];
    let mut contacts = Vec::new();
    // The step-up's verdict for each top it was asked about: the faces of one step share it.
    let mut verdicts: Vec<(f32, bool)> = Vec::new();
    let mut at = from;
    let mut slid = false;
    for _ in 0..parts {
        let feet = at;
        let steps_up = |contact: &CapsuleContact, top_m: f32| {
            let Some(way) = step_up else {
                return false;
            };
            let known = verdicts
                .iter()
                .find(|(known_m, _)| (known_m - top_m).abs() <= FACE_SIDE_M)
                .map(|(_, holds)| *holds);
            let holds = known.unwrap_or_else(|| {
                let edge = Position {
                    x: contact.point[0],
                    y: contact.point[1],
                    z: feet.z,
                };
                let holds = auto_step_up_holds(ground, feet, way, edge, top_m);
                verdicts.push((top_m, holds));
                holds
            });
            slide.stepped |= holds;
            holds
        };
        let planes = side_planes(ground, feet, shape, step_m * share, steps_up, &mut contacts);
        let moved = clip_to_planes(part, &planes);
        let clipped = moved != part;
        slid |= clipped;
        slide.met_character |= clipped && planes.iter().any(|(.., of_character)| *of_character);
        at.x += moved[0];
        at.y += moved[1];
        if moved == [0.0, 0.0] {
            break;
        }
    }
    if slid {
        slide.end = Position { z: to.z, ..at };
    }
    slide
}

/// Whether the character controller's capsule of `shape` fits on `ground` with its feet at
/// `feet` (`IfCanResizeCharacterController`; the client reads the controller's bit of the
/// shape, `FUN_14415c800`): no solid reaches into it further than [`CAPSULE_FIT_SKIN_M`], but a
/// floor (a face that faces up at least the steepest walkable slope) and a step's face low in
/// its bottom ([`side_planes`]); a roof or a beam over the feet (a face that faces down) does
/// count. Inferred: the overlap test of the client's character controller is Unknown; the
/// contacts find a roof, a beam or a ledge in the capsule, and a wall the body touches is not in
/// it. Its middle line, from the plain step [`STEP_UP_M`] over the feet to its top, also meets
/// no solid: a capsule wholly inside a rock touches none of its faces.
pub fn capsule_fits(ground: &(impl Ground + ?Sized), feet: Position, shape: CapsuleShape) -> bool {
    let min_up = MAX_WALKABLE_SLOPE_DEG.to_radians().cos();
    let mut contacts = Vec::new();
    let sides = side_planes(ground, feet, shape, 0.0, |_, _| false, &mut contacts);
    let roofs = contacts
        .iter()
        .filter(|contact| contact.face[2] <= -min_up)
        .map(|contact| contact.gap_m);
    let middle_line_free = || {
        let bottom = Position {
            z: feet.z + STEP_UP_M,
            ..feet
        };
        let top = Position {
            z: feet.z + shape.height_m(),
            ..feet
        };
        ground.first_solid(bottom, top).is_none()
    };
    sides
        .iter()
        .map(|(_, room_m, _)| *room_m)
        .chain(roofs)
        .all(|room_m| room_m >= -CAPSULE_FIT_SKIN_M)
        && middle_line_free()
}

/// How far from an asked place [`landing_place`] looks for a free floor, m.
const LANDING_SEARCH_M: f32 = 40.0;
/// The step between the rings of [`landing_place`] and between the places on a ring, m.
const LANDING_STEP_M: f32 = 1.0;
/// How far over the asked place a floor may lie and still be the one a body set down there
/// lands on, m.
const LANDING_ABOVE_M: f32 = 3.0;

/// Where a body set down at `asked` (a game master's teleport) stands: the nearest place, on
/// rings [`LANDING_STEP_M`] apart out to [`LANDING_SEARCH_M`], with a floor of `ground` at most
/// [`LANDING_ABOVE_M`] over the asked height, no water over that floor (the sea at
/// `sea_level_m` where the ground knows no water map), no solid round the knee or the middle
/// of the body ([`Ground::inside_solid`]: the capsule's lines start inside such a solid and do
/// not meet it) and room for a standing capsule ([`capsule_fits`]); `None` when no place within
/// the search has one.
///
/// Live 2026-12-12: three admin teleports to landmark points dropped the body 25 m into the
/// sea, held it inside a tree, and set it in a creek bed.
pub fn landing_place(
    ground: &(impl Ground + ?Sized),
    asked: Position,
    sea_level_m: f32,
) -> Option<Position> {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a few dozen rings of a few hundred places"
    )]
    let mut places = (0..=(LANDING_SEARCH_M / LANDING_STEP_M) as u32).flat_map(move |ring| {
        let radius_m = ring as f32 * LANDING_STEP_M;
        let count = ((std::f32::consts::TAU * radius_m / LANDING_STEP_M).ceil() as u32).max(1);
        (0..count).map(move |at| {
            let angle = std::f32::consts::TAU * at as f32 / count as f32;
            (
                asked.x + radius_m * angle.cos(),
                asked.y + radius_m * angle.sin(),
            )
        })
    });
    places.find_map(|(x, y)| {
        let floor = ground.floor_at(x, y, asked.z + LANDING_ABOVE_M)?;
        let dry = ground
            .water_surface(x, y, sea_level_m)
            .is_none_or(|surface| floor >= surface);
        let feet = Position { x, y, z: floor };
        let body_inside_solid = [STEP_UP_M, CapsuleShape::Default.height_m() / 2.0]
            .into_iter()
            .any(|over_m| {
                ground.inside_solid(Position {
                    z: floor + over_m,
                    ..feet
                })
            });
        (dry && !body_inside_solid && capsule_fits(ground, feet, CapsuleShape::Default))
            .then_some(feet)
    })
}

/// Whether the middle line of the capsule of `shape` with its feet at `feet` is free of the
/// solids of `ground`, from the plain step [`STEP_UP_M`] over the feet (a lower solid is one the
/// body steps onto) to the capsule's top: no roof, beam or rock over the feet lower than the
/// body ([`capsule_fits`]).
fn has_head_room(ground: &(impl Ground + ?Sized), feet: Position, shape: CapsuleShape) -> bool {
    let top = feet.z + shape.height_m();
    let from = Position {
        z: feet.z + STEP_UP_M,
        ..feet
    };
    from.z >= top
        || ground
            .first_solid(from, Position { z: top, ..feet })
            .is_none()
}

/// The unit vector in the ground plane of the keys of `intent` with camera yaw `yaw`, when they
/// ask for a direction; the tilted stick's direction instead of the keys' (the client turns the
/// stick by the camera as it turns the keys, `CamRelMotion`).
pub(crate) fn key_direction(intent: Intent, yaw: f32) -> Option<[f32; 2]> {
    if !intent.moves() {
        return None;
    }
    let (forward, right) = yaw_axes(yaw);
    let (along, side) = intent.stick.map_or_else(
        || (f32::from(intent.forward), f32::from(intent.right)),
        |[side, along]| (along, side),
    );
    let length = along.hypot(side);
    if length <= f32::EPSILON {
        return None;
    }
    Some([
        (along * forward[0] + side * right[0]) / length,
        (along * forward[1] + side * right[1]) / length,
    ])
}

impl Character {
    /// A character standing at `position`.
    pub const fn new(position: Position) -> Self {
        Self {
            position,
            speed_mps: 0.0,
            heading: [0.0, 1.0],
            traversal_way: [0.0, 1.0],
            walking: false,
            vertical: Vertical::Grounded,
            jump_held: false,
            moving_jump: false,
            jump_speed_mps: 0.0,
            jump_liftoff_vel: [0.0, 0.0],
            jump_delay_s: 0.0,
            step_up: None,
            traversal: None,
            traversal_start: None,
            swimming: false,
            dodge_held: false,
            dash_s: 0.0,
            posture: Posture::Stand,
            dodge: None,
            sprint_s: 0.0,
            posture_change_s: 0.0,
            equip_load: EquipLoad::Normal,
            no_sprint: false,
            jump_pad: None,
            launch: None,
            pad_fall: false,
            force_walk: false,
            road_haste_s: 0.0,
            road_boost_on: false,
            combat_s: 0.0,
            faces_camera: false,
            blocks_not_aims: false,
            base_idle: false,
            was_blocking: false,
            keys_moved: false,
            turn_keys: (0, 0),
            key_turn_mps2: None,
            just_dodged: false,
            just_dodged_back: false,
            post_dodge_decel: false,
            dodge_braking: false,
            moving_back: false,
            body_yaw: None,
            action_motion: None,
            attack_fragment_us: None,
            attack_fragment_open: false,
            facing_enter: None,
            sprint_180_root: None,
            sprint_180_step: None,
            sprint_180_braking: false,
            sprint_180_exit: 0,
            stop_180_pending: false,
            sprint_180_turns: false,
            sprint_180_starts: false,
            stop_ticks: 0,
            resuming_from_stop: false,
            stopped_from_short: false,
            last_moved_mps: 0.0,
            was_accelerating: false,
            wall_slid: false,
            mount: None,
        }
    }

    /// The slide of the player's `Sprint_*_180` turn clip ([`Sprint180Root`]): a side sprint
    /// turned back the other way slides by it.
    pub const fn set_sprint_180_root(&mut self, root: Option<Sprint180Root>) {
        self.sprint_180_root = root;
    }

    /// Whether the runner plays a side sprint 180 in this record: a side reversal after a brief
    /// stop slides from the record the runner starts it in, as retail's body does (retail run
    /// `rapid-movement-and-weapons`, 2026-12-16: the slide speed, 6.9 to 7.4 m/s, comes in the
    /// 180's first record, after one record of `Strafe` at 2.8 to 3.2 m/s).
    pub const fn set_sprint_180_turns(&mut self, turns: bool) {
        self.sprint_180_starts = turns && !self.sprint_180_turns;
        self.sprint_180_turns = turns;
    }

    /// It gets on a mount with `paces`.
    pub const fn mount(&mut self, paces: MountPaces) {
        self.mount = Some(Mounted {
            paces,
            pace: paces.off_road,
            surface: MountSurface::OffRoad,
            left: MountSurface::OffRoad,
            surface_s: 0.0,
            dashing: false,
            slow_walk: false,
            kept: None,
        });
        self.dodge = None;
        self.step_up = None;
        self.posture = Posture::Stand;
        self.posture_change_s = 0.0;
    }

    /// It gets off its mount.
    pub const fn dismount(&mut self) {
        self.mount = None;
    }

    /// Whether it rides a mount.
    pub const fn is_mounted(&self) -> bool {
        self.mount.is_some()
    }

    /// Its mount dashes, or stops dashing.
    pub const fn set_mount_dash(&mut self, dashing: bool) {
        if let Some(mounted) = self.mount.as_mut() {
            mounted.dashing = dashing;
        }
    }

    /// The walk key gives its mount's slow walk, or its walk.
    pub const fn set_mount_slow_walk(&mut self, slow_walk: bool) {
        if let Some(mounted) = self.mount.as_mut() {
            mounted.slow_walk = slow_walk;
        }
    }

    /// Whether it swims: it ended the last record at the swim depth.
    pub const fn is_swimming(&self) -> bool {
        self.swimming
    }

    /// Where it is.
    pub const fn position(&self) -> Position {
        self.position
    }

    /// The yaw its body faces (radians, the camera yaw convention), as the facing entries of the
    /// player's script runner turned it; `None` before its first record.
    pub const fn body_yaw(&self) -> Option<f32> {
        self.body_yaw
    }

    /// Its velocity in the ground plane, m/s.
    pub fn velocity(&self) -> [f32; 2] {
        [
            self.heading[0] * self.speed_mps,
            self.heading[1] * self.speed_mps,
        ]
    }

    /// Whether it stands still: no speed on the ground plane, not in a jump and not in a dodge
    /// (a fall moves it only up and down).
    pub fn is_resting(&self) -> bool {
        self.speed_mps == 0.0 && !self.is_jumping() && self.dodge.is_none()
    }

    /// The direction of its motion (a unit vector in the ground plane).
    pub const fn heading(&self) -> [f32; 2] {
        self.heading
    }

    /// The way its traversal detection looks ([`TraversalFacts::ahead`]): its last record's
    /// motion before a wall turned it into a slide. Observed: the client's detection reads the
    /// controller's velocity (`FUN_1441651a0`), and live (2026-12-09, records 5419 and 7756) the
    /// client mantled a ledge into the wall it slid along, where the slide's way held no ledge.
    pub const fn traversal_way(&self) -> [f32; 2] {
        self.traversal_way
    }

    /// How it holds itself.
    pub const fn posture(&self) -> Posture {
        self.posture
    }

    /// Whether it is in a jump or the jump's step-up (the client's camera does not follow a
    /// jump up and down).
    pub const fn is_jumping(&self) -> bool {
        self.step_up.is_some()
            || matches!(
                self.vertical,
                Vertical::WindUp { .. } | Vertical::Jumping { .. }
            )
    }

    /// Whether it is in the jump's step-up onto an obstacle.
    pub const fn is_stepping_up(&self) -> bool {
        self.step_up.is_some()
    }

    /// Whether it is in a land dodge.
    pub const fn is_dodging(&self) -> bool {
        self.dodge.is_some()
    }

    /// Whether it stands on a floor: not in a jump and not falling.
    pub const fn is_grounded(&self) -> bool {
        matches!(self.vertical, Vertical::Grounded)
    }

    /// Whether it is off its floor: lifted in a jump (past a standing jump's wind-up) or falling.
    pub const fn is_lifted(&self) -> bool {
        matches!(self.vertical, Vertical::Jumping(_) | Vertical::Falling(_))
    }

    /// It takes the next record with the dodge key as a new press, held or not before (a dodge
    /// pressed in an attack waited for the attack's cancel window: [`crate::TrackedBody`]).
    pub(crate) const fn forget_dodge_key(&mut self) {
        self.dodge_held = false;
    }

    /// Its equip load category changes to `load` (the server weighed its equipped items).
    pub const fn set_equip_load(&mut self, load: EquipLoad) {
        self.equip_load = load;
    }

    /// What the player's script runner gives for the next record: the facing entry and the
    /// clip-driven motion of its running actions ([`ActionMotion`]).
    pub const fn set_action_motion(&mut self, motion: ActionMotion) {
        self.action_motion = Some(motion);
    }

    /// The key motion of the ability step the script runner gave for the next record
    /// ([`ActionMotion::ability_keys`]): the keys move the body at its speed.
    #[must_use]
    pub fn ability_keys(&self) -> Option<AbilityKeys> {
        self.action_motion.and_then(|motion| motion.ability_keys)
    }

    /// The facing entry the script runner gave for the next record ([`ActionMotion::facing`]).
    #[must_use]
    pub fn action_facing(&self) -> Option<BodyFacing> {
        self.action_motion.and_then(|motion| motion.facing)
    }

    /// The body's yaw after `dt_s` with the record's yaw `yaw` and the camera at `camera_yaw`
    /// (they differ when a pad's stick turned the record's yaw, [`Intent::toward_stick`]): the
    /// runner's facing entry turns it ([`facing_step`]: the entries read the camera's yaw, and
    /// the stick in the camera's frame); no facing entry leaves it; a body with no runner faces
    /// the record's yaw. The facing activity's `OnEnter` saves the input way and the camera's
    /// way. A mount's facing entry turns at the mount's rate for its speed now
    /// ([`MountPace::turn_rate`], the walk's while `walking`); with no mount it does not turn
    /// (`FUN_142b27320` gives 0, Observed).
    fn turn_body(&mut self, (yaw, camera_yaw): (f32, f32), walking: bool, dt_s: f32) {
        let Some(motion) = self.action_motion else {
            self.body_yaw = Some(yaw);
            return;
        };
        let yaw = self.body_yaw.unwrap_or(yaw);
        let Some(mut facing) = motion.facing else {
            self.facing_enter = None;
            self.body_yaw = Some(yaw);
            return;
        };
        if let FacingAim::Input {
            mount: Some(mount), ..
        } = facing.aim
        {
            facing.turn_rate = self.mount.map_or(0.0, |mounted| {
                mounted
                    .pace
                    .turn_rate(self.speed_mps, mount.gamepad, walking)
            });
        }
        let enter = match self.facing_enter {
            Some(enter) if enter.activity == facing.activity => enter,
            _ => FacingEnter {
                activity: facing.activity,
                way: match facing.aim {
                    FacingAim::Input { way, .. } => way,
                    FacingAim::Camera { .. } => [0.0; 2],
                },
                camera_forward: yaw_axes(camera_yaw).0,
            },
        };
        self.facing_enter = Some(enter);
        self.body_yaw = Some(facing_step(yaw, &facing, camera_yaw, &enter, dt_s));
    }

    /// The keys move the body along its own facing (`CharacterRelativeMovement`): an
    /// `InputRelativeFacing` turns it. Observed (the retail lists, build 25810808): `Nav`,
    /// `Nav_Start` and `Sprint_Start` out of strafe turn by `InputRelativeFacing` and move by
    /// `CharacterRelativeMovement`, and in strafe turn by `CameraRelativeFacing` and move by
    /// `CameraRelativeMotion`. Inferred: the other key moves with an `InputRelativeFacing`
    /// (`Sprint` out of strafe, the sprint posture changes) move the same way.
    fn moves_along_body(&self) -> bool {
        self.action_motion
            .and_then(|motion| motion.facing)
            .is_some_and(|facing| matches!(facing.aim, FacingAim::Input { .. }))
    }

    /// Whether it faces the camera and strafes, as a body with its weapon drawn does; a body
    /// that does not turns to face where its keys move it ([`Character::walk`]'s step-up).
    pub const fn set_faces_camera(&mut self, faces_camera: bool) {
        self.faces_camera = faces_camera;
    }

    /// Right-click on the current drawn weapon is a block rather than an aim (so pressing block
    /// while sprinting drops speed to zero on the press tick and accelerates at block pace,
    /// `live-20261205i` c=586, c=640, c=696, c=780).
    pub const fn set_blocks_not_aims(&mut self, blocks_not_aims: bool) {
        self.blocks_not_aims = blocks_not_aims;
    }

    /// The player's runner plays `Idle` on its base layer: with no movement key the body stands
    /// from that record on. Observed (client records of two live plays, 2026-12-08
    /// `test-20261208b` and `test-20261208c`): with `Idle` (`30`) on the client's base layer and no
    /// movement key the client's body stood in 7,491 of 7,542 records; each of the other 51 was
    /// one record's jump, a pull-in of the live server. A right-click aim cut a sprint's
    /// `Nav_Stop` to `Idle` (record 4716 of `test-20261208c`) and the client stood at once where
    /// ours slid on 0.16 m. The runner steps before the body in each record, so `Idle` with a
    /// movement key held is a record in which the runner refused every move action: the bag
    /// over its limit (`IfEncumbered` in `Nav`, `Nav_Start`, `Sprint_Start` and `Dodge` of the
    /// retail lists, build 25810808), or a control that stops it (`IfCanNav`). Observed (local
    /// retail-bot run 2026-12-15, a character with 100 bag items): the runner stayed in `Idle`
    /// while ours moved the body at 5.5 m/s on the keys.
    pub const fn set_base_idle(&mut self, base_idle: bool) {
        self.base_idle = base_idle;
    }

    /// The traversal action its runner runs (`Vault`, `Mantle` or `StepUp` of
    /// `playeractions_traversal.actionlist`), with the clip it plays: a new one starts the
    /// body's climb over the obstacle ahead in the next record ([`TraversalFacts::ahead`], the
    /// obstacle the runner's `IfTraversal` read), and a vault ends when its action does. The
    /// runner, not the body, decides the climb: the body and the client's animation then match.
    pub fn set_traversal(&mut self, traversal: Option<Traversal>, clip: TraversalClip) {
        if traversal.is_some() && traversal != self.traversal {
            self.traversal_start = traversal.map(|traversal| (traversal, clip));
        }
        self.traversal = traversal;
    }

    /// Its equip load category.
    pub const fn equip_load(&self) -> EquipLoad {
        self.equip_load
    }

    /// A held status effect keeps it from sprinting (`NoSprint`), or no longer does.
    pub const fn set_no_sprint(&mut self, no_sprint: bool) {
        self.no_sprint = no_sprint;
    }

    /// A held jump pad effect scales its next jump (`GM_JumpPad_*`, `CTF_JumpPad_*`), or no
    /// effect does. Observed: the client's jump transitions `FUN_1423f79d0` and `FUN_1423faab0`
    /// start the pad jump on the jump input while the player holds an effect of the `JumpPads`
    /// category (an automatic jump only with the `javelin.jumppad-auto-enabled` console value).
    pub const fn set_jump_pad(&mut self, jump_pad: Option<JumpScale>) {
        self.jump_pad = jump_pad;
    }

    /// A fragment's `ForceWalk` marker holds the body at `Stand_Walk` (1.65 m/s) or `Crouch_Walk`
    /// (0.825 m/s) speed (`playeractions_nav.actionlist`), or no longer does.
    pub const fn set_force_walk(&mut self, force_walk: bool) {
        self.force_walk = force_walk;
    }

    /// Whether it may sprint: neither overburdened (`SprintDisabled`: `Overburdened`) nor held
    /// by a `NoSprint` effect.
    fn may_sprint(&self) -> bool {
        self.equip_load != EquipLoad::Overburdened && !self.no_sprint
    }

    /// Whether the road boost speeds up its sprint.
    pub fn has_road_boost(&self) -> bool {
        self.road_haste_s > 0.0
    }

    /// Combat (an attack of the player, a block, a dodge, or a hit on it) while the road boost's
    /// action is on ends the boost and keeps it off for [`ROAD_COMBAT_S`]
    /// (`Traversal_Road_Sprint_Speed_Boost_CombatRemoval`: it fires only while
    /// `Traversal_Road_Sprint_Speed_Boost` is installed, on the frame of the hit, `IfDamaged`).
    /// Off the road the boost's last seconds stay.
    pub const fn enter_combat(&mut self) {
        if self.road_boost_on {
            self.road_boost_on = false;
            self.road_haste_s = 0.0;
            self.combat_s = ROAD_COMBAT_S;
        }
    }

    /// Puts it on a floor at `at`, keeping its speed (an attack the server learns late takes
    /// its records again from where they began, [`crate::TrackedBody`]).
    pub const fn land_at(&mut self, at: Position) {
        self.position = at;
        self.vertical = Vertical::Grounded;
    }

    /// Puts it at `at` with all its motion kept: the place a handoff's giver gave for the body
    /// it carried ([`crate::TrackedBody::go_on_as`]).
    pub const fn go_on_at(&mut self, at: Position) {
        self.position = at;
    }

    /// Puts it at `at` standing on its floor (a server move: a spawn, a teleport, a push).
    pub const fn stand_at(&mut self, at: Position) {
        self.position = at;
        self.speed_mps = 0.0;
        self.vertical = Vertical::Grounded;
        self.dodge = None;
        self.step_up = None;
    }

    /// Puts it at `at` in the air: from there it falls to the floor it finds (a server move that
    /// drops the player: retail's move into the tutorial sea placed it 7.6 m above the water, and
    /// it fell).
    pub const fn drop_at(&mut self, at: Position) {
        self.position = at;
        self.speed_mps = 0.0;
        self.vertical = Vertical::Falling(0.0);
        self.dodge = None;
        self.step_up = None;
    }

    /// Moves it by one input record over `ground` with the sea at `sea_level_m` (the water of
    /// `ground` where it knows its water: [`Ground::water_surface`]); gives its motion in the
    /// ground plane.
    pub fn step(
        &mut self,
        input: CharacterInput,
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) -> [f32; 2] {
        self.advance(input, None, ground, sea_level_m)
    }

    /// An attack's, ability's or hit reaction's motion starts: the fragment the body plays in
    /// at its first driven record is the one whose clip root the motion takes
    /// ([`Self::attack_fragment_us`]). A fragment that starts later, while the motion still
    /// runs, is another action's: its clip root moves the body once the motion is over.
    /// Observed (live 2026-12-13 04:18:19.54 to 04:18:20.82 UTC, records 64286 to 64324): the
    /// great sword's `Burst` (root-only entry, its clip has no root) started while the heavy
    /// charged swing's motion ran; the client stood through it with the forward key held, and
    /// ours, which took `Burst` as the swing's fragment, walked the body 3.06 m on the keys
    /// once the swing's motion was over.
    pub fn start_attack_motion(&mut self) {
        self.attack_fragment_us = None;
        self.attack_fragment_open = true;
    }

    /// Moves it by one input record whose motion an action's animation drives (an attack's root
    /// motion: `AnimationDrivenMotion`), `driven` m on the ground plane, over the walls and floors
    /// of `ground` as a key step goes; the keys start no dodge and no jump. Gives its motion.
    pub fn step_driven(
        &mut self,
        input: CharacterInput,
        driven: [f32; 2],
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) -> [f32; 2] {
        self.advance(input, Some(driven), ground, sea_level_m)
    }

    /// One input record: by the keys, or by `driven` when an action's animation drives it. The
    /// body stands where its capsule's round bottom rests on the floors of `ground`
    /// ([`RoundBottom`]): on a rim at most a plain step ([`STEP_UP_M`]) over the floor under its
    /// centre and no higher than its bottom sphere's centre; a higher rim is an obstacle's side.
    fn advance(
        &mut self,
        input: CharacterInput,
        driven: Option<[f32; 2]>,
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) -> [f32; 2] {
        let ground = &RoundBottom::new(ground, PLAYER_RADIUS_M, STEP_UP_M);
        let CharacterInput { intent, yaw, dt_s } = input;
        let intent = if self.mount.is_some() {
            intent.mounted()
        } else {
            intent
        };
        self.turn_body((yaw, yaw + intent.stick_turn_rad), intent.walk, dt_s);
        if let Some((traversal, clip)) = self.traversal_start.take() {
            self.start_traversal(traversal, clip, intent, ground);
        }
        if self.traversal.is_none()
            && self.step_up.is_some_and(|step_up| {
                matches!(step_up.climb, Climb::Vault { .. } | Climb::Mantle { .. })
            })
        {
            self.step_up = None;
            self.settle_after_climb(ground);
        }
        if let Some(step_up) = self.step_up {
            self.jump_held = intent.jump;
            self.keys_moved = false;
            self.just_dodged = false;
            self.dodge_braking = false;
            self.moving_back = false;
            self.sprint_180_step = None;
            self.sprint_180_braking = false;
            self.sprint_180_exit = 0;
            self.stop_ticks = 0;
            self.stopped_from_short = false;
            self.was_accelerating = false;
            return self.step_up_step(step_up, dt_s, ground);
        }
        if intent.walk_toggle {
            self.walking = !self.walking;
        }
        let surface = ground.water_surface(self.position.x, self.position.y, sea_level_m);
        // Where no water is, no floor of water holds the body.
        let swim = surface.map_or(f32::NEG_INFINITY, swim_floor);
        let wading = self.is_wading(surface);
        self.update_mount_pace(ground, surface, dt_s);
        let posture = self.posture;
        self.change_posture(intent, wading);
        if self.posture != posture {
            self.posture_change_s = POSTURE_CHANGE_S
                .iter()
                .find(|(from, to, _)| *from == posture && *to == self.posture)
                .map_or(0.0, |(_, _, seconds)| *seconds);
        }
        let dodge_pressed = intent.dodge && !self.dodge_held;
        self.dodge_held = intent.dodge;
        if self.swimming && dodge_pressed {
            self.dash_s = SWIM_DASH_S;
        }
        if dodge_pressed || intent.block {
            self.enter_combat();
        }
        let can_dodge = self.equip_load != EquipLoad::Overburdened
            && self.is_grounded()
            && !self.swimming
            && !wading;
        if driven.is_none() && dodge_pressed && self.dodge.is_none() && can_dodge {
            self.dodge = Some(Dodge {
                is_back: false,
                moved: false,
            });
        }
        // The runner's dodge action moves the dodge: where it gives no clip motion the dodge is
        // over (its `CanTransition` with a move key, or its fragment's end) or the runner did
        // not start it.
        let dodge_step = self.action_motion.and_then(|motion| motion.driven);
        if let Some(dodge) = self.dodge
            && dodge_step.is_none()
        {
            if dodge.moved {
                self.end_dodge(dodge);
            } else {
                self.dodge = None;
            }
        }
        // A record is in the dash when its middle is.
        let dashing = self.swimming && self.dash_s > dt_s / 2.0;
        self.dash_s = (self.dash_s - dt_s).max(0.0);
        self.jump_delay_s = (self.jump_delay_s - dt_s).max(0.0);
        // One motion source a record: a running action whose clip root alone moves the body
        // ([`DrivenStep::root_only`]) moves it, and the keys do not, only when no source that
        // already holds the body holds it. A holder keeps the body to its own end: the attack's
        // motion ([`crate::tracking::TrackedBody`]) to the end of the fragment it moved the body
        // in, the dodge, and the jump from its key to its landing. Those holders already move
        // the body by the same clip root (the attack's table), or retail shows no root there: VM 2026-12-10, records 5827 to 5841, the client
        // jumped from a sprint at 0.035 to 0.09 m a record, where the `Jump` root is 0.18 m.
        if driven.is_some() && self.attack_fragment_open {
            self.attack_fragment_us = dodge_step.map(|step| step.fragment_start_us);
            self.attack_fragment_open = false;
        }
        let blocked_jump = self.swimming || wading || self.dodge.is_some();
        let root_step = dodge_step.filter(|step| {
            step.root_only
                && self.dodge.is_none()
                && self.attack_fragment_us != Some(step.fragment_start_us)
                && self.vertical == Vertical::Grounded
                && !(driven.is_none() && self.jump_starts(intent.jump, blocked_jump))
        });
        // A running action whose key motion gives no speed holds a grounded body: held move keys
        // do not move it, and it brakes at that entry's rate. With no move key the body stops
        // as any stop does (`Nav_Stop` also has no speed).
        let key_hold = self
            .action_motion
            .and_then(|motion| motion.key_hold_brake_mps2)
            .filter(|_| intent.moves() && self.vertical == Vertical::Grounded && !self.swimming);
        // A clip-driven step that is not root-only moves the body by its clip
        // ([`Character::kept_way`]): on a mount an action that keeps velocity, where no attack,
        // dodge holds the body (live 2026-12-11, client trace
        // `ownaction-body-20261211a`, 12:35:37.5 local: the client's horse went 2.3 m forward
        // through a jump from rest, by `MountJump`'s root), and on foot a clip that turns the
        // body ([`DrivenStep::turn`]: `Sprint_180_Turn`). Observed (VM 2026-12-13, a pad player's
        // records 2447 to 2484): ours steered that turn by the stick and turned the velocity 223
        // degrees in one record at 3.6 m/s. The other on-foot actions that keep velocity stay
        // with the keys until each one is checked against its own guards. On foot a dodge holds
        // the body first, as it does for a root-only action.
        let clip_step = dodge_step.filter(|step| {
            let holds = match self.mount {
                Some(_) => step.kept.is_some(),
                None => step.turn.is_some() && self.dodge.is_none(),
            };
            holds && driven.is_none()
        });
        let by_keys = matches!(
            (driven, self.dodge, root_step, clip_step, key_hold),
            (None, None, None, None, None)
        );
        let distance = match (driven, self.dodge.zip(dodge_step), root_step.or(clip_step)) {
            (Some(motion), _, _) => self.driven_step(motion, dt_s),
            (None, Some((dodge, step)), _) => self.dodge_step(dodge, step, dt_s),
            (None, None, Some(step)) => {
                let motion = self.kept_way(step, dt_s);
                self.driven_step(motion, dt_s)
            }
            (None, None, None) => match key_hold {
                Some(brake_mps2) => self.held_step(brake_mps2, dt_s),
                None => self.key_step(intent, yaw, dt_s, dashing, wading),
            },
        };
        self.keys_moved = by_keys;
        if !by_keys {
            self.key_turn_mps2 = None;
            self.moving_back = false;
            self.sprint_180_step = None;
            self.sprint_180_braking = false;
            self.sprint_180_exit = 0;
            self.stop_ticks = 0;
            self.stopped_from_short = false;
            self.was_accelerating = false;
            if driven.is_some() || root_step.is_some() || clip_step.is_some() {
                self.just_dodged = false;
                self.dodge_braking = false;
            }
        }
        let jumping = matches!(self.vertical, Vertical::Jumping(_));
        self.update_road_boost(ground, dt_s);
        if driven.is_none() {
            // No jump starts in a dodge (`Jump`: `Not IfFragmentPlaying UseHostActionFragment`;
            // Observed, Linux newchar 94.9 s: a jump pressed in a roll on the tutorial ship, and
            // retail's own place stayed at 89.45 to 89.47 m).
            self.start_jump(intent.jump, blocked_jump);
        }
        let start = self.position;
        self.traversal_way = self.heading;
        let free = Position {
            x: start.x + self.heading[0] * distance,
            y: start.y + self.heading[1] * distance,
            z: start.z,
        };
        // The automatic step-up climbs only what the body moves into facing it.
        let climbs = intent.moves() && (intent.forward > 0 || !self.faces_camera);
        let walks = matches!(
            self.vertical,
            Vertical::Grounded
                | Vertical::WindUp {
                    standing: false,
                    ..
                }
        );
        let step_up = (walks && climbs).then_some(self.heading);
        let slide = slide_along_solids(ground, start, free, self.capsule_shape(), step_up);
        let mut next = slide.end;
        let climbs = (climbs, slide.stepped);
        self.wall_slid = false;
        if driven.is_some() && next != free {
            // An attack's motion halts on what it meets (`SetHaltMotionOnCollision`, the attack
            // actions of `playeractions_attack.actionlist`: `MaxAngleToHaltMotion` 170).
            next = Position { z: free.z, ..start };
            self.speed_mps = 0.0;
        } else if next != free {
            // A slide along the level's solids keeps the keys' speed, as a controller that clips
            // each frame's move to its contact planes does: along a solid the body goes at that
            // speed times the share of its way along the solid. A full stop ends the speed.
            // Offline 2026-12-14, a run 30° into a thin rail: with the speed cut to the kept
            // share each record, the keys turned the body back into the rail and it crept along
            // it at 0.33 m/s. A character's body takes the motion into it: the body goes on at
            // the share of its speed it kept, as the client stops at a mob's capsule (the
            // players' report of the warp through a mob's side). Move physics study 2026-11-21:
            // keeping the speed at every stop made the jumps at walls and mobs 0.80 m off retail
            // against 0.68 m.
            self.wall_slid = true;
            let kept = start.horizontal_distance(next);
            if kept > f32::EPSILON {
                self.heading = [(next.x - start.x) / kept, (next.y - start.y) / kept];
            }
            if kept <= f32::EPSILON || slide.met_character {
                self.speed_mps *= kept / start.horizontal_distance(free);
            }
        }
        let distance = start.horizontal_distance(next);
        match self.vertical {
            Vertical::Grounded => self.walk(&mut next, distance, ground, (swim, climbs)),
            Vertical::WindUp { left, standing } => {
                if standing {
                    next = start;
                } else {
                    self.walk(&mut next, distance, ground, (swim, climbs));
                }
                // A floor that falls away under the wind-up does not end the jump: the body
                // holds its height and the jump lifts off at the wind-up's end. Observed (the
                // retail client traces, own jumps): 0 of 39 jumps went from the jump (state 13)
                // to a fall before they landed, 9 of them over drops of 1.2 to 5.4 m; live
                // 2026-12-17 records 6361 to 6371: a jump off a porch edge, ours turned it into
                // a fall and the client was taken over into it. How retail holds the height
                // over the drop is Unknown.
                if matches!(self.vertical, Vertical::Falling(_)) {
                    next.z = start.z;
                }
                self.vertical = match left.saturating_sub(1) {
                    0 => {
                        let scale = self.launch.unwrap_or(PLAIN_JUMP);
                        if !standing && dt_s > 0.0 {
                            // The jump keeps the ground plane's share of the speed it lifts
                            // with: on a slope less than its speed along the floor; a jump
                            // pad scales it.
                            self.speed_mps = start.horizontal_distance(next) / dt_s
                                + JUMP_ROOT_SPEED_MPS * (scale.along - 1.0);
                            self.jump_speed_mps = self.speed_mps;
                            self.jump_liftoff_vel = [
                                self.heading[0] * self.speed_mps,
                                self.heading[1] * self.speed_mps,
                            ];
                        }
                        Vertical::Jumping(JUMP_SPEED_MPS * scale.up)
                    }
                    left => Vertical::WindUp { left, standing },
                };
            }
            Vertical::Jumping(rise) => {
                next = stop_at_side_in_air(ground, start, next, self.capsule_shape());
                let scale = self.launch.unwrap_or(PLAIN_JUMP);
                let pull = if self.moving_jump && self.launch.is_none() {
                    MOVING_JUMP_PULL
                } else {
                    AirPull::even(GRAVITY_MPS2 * scale.up)
                };
                self.vertical = match self.fly(&mut next, rise, pull, dt_s, ground) {
                    None => Vertical::Grounded,
                    // A pad jump's rise ends at its top: from there it falls as from an edge,
                    // at the plain jump's speed down.
                    Some(rise) if self.launch.is_some() && rise <= 0.0 => {
                        self.pad_fall = true;
                        Vertical::Falling(rise / scale.up)
                    }
                    Some(rise) => Vertical::Jumping(rise),
                };
            }
            Vertical::Falling(rise) => {
                next = stop_at_side_in_air(ground, start, next, self.capsule_shape());
                self.vertical = self
                    .fly(
                        &mut next,
                        rise,
                        AirPull::even(FALL_GRAVITY_MPS2),
                        dt_s,
                        ground,
                    )
                    .map_or(Vertical::Grounded, Vertical::Falling);
            }
        }
        if next.z < swim {
            next.z = swim;
            self.vertical = Vertical::Grounded;
        }
        self.swimming = next.z <= swim;
        if !self.swimming {
            self.dash_s = 0.0;
        }
        if self.is_grounded() {
            self.launch = None;
            self.pad_fall = false;
        }
        if jumping && self.is_grounded() {
            self.jump_delay_s = JUMP_DELAY_S;
        }
        self.position = next;
        [next.x - start.x, next.y - start.y]
    }

    /// A record held by a running action's key motion ([`ActionMotion::key_hold_brake_mps2`]):
    /// the body brakes at `brake_mps2` along its heading; gives the distance it goes.
    fn held_step(&mut self, brake_mps2: f32, dt_s: f32) -> f32 {
        let start_mps = self.speed_mps;
        self.speed_mps = (start_mps - brake_mps2 * dt_s).max(0.0);
        (start_mps + self.speed_mps) / 2.0 * dt_s
    }

    /// Whether it wades: on a floor out of the swim, its feet at least [`WADE_DEPTH_M`] under
    /// the water `surface` there.
    fn is_wading(&self, surface: Option<f32>) -> bool {
        !self.swimming
            && self.is_grounded()
            && surface.is_some_and(|surface| surface - self.position.z >= WADE_DEPTH_M)
    }

    /// The posture after the record's toggles (`ToggleCrouch`, `ToggleProne`: no change while
    /// blocking; no prone in wading water) and the water (`ToggleCrouch` fires by itself for a
    /// prone body in water deeper than very shallow and for a crouching one deeper than
    /// shallow: the prone body crouches, the crouching swimmer stands).
    fn change_posture(&mut self, intent: Intent, wading: bool) {
        // No toggle while blocking, nor before the posture change's marker (`ToggleCrouch` and
        // `ToggleProne`: `CanTransition`, or no `Idle_PostureTransition` playing).
        if !intent.block && self.posture_change_s <= 0.0 {
            if intent.crouch_toggle {
                self.posture = self.posture.crouch_toggled();
            }
            if intent.prone_toggle && !wading && !self.swimming {
                self.posture = self.posture.prone_toggled();
            }
        }
        if self.swimming {
            self.posture = Posture::Stand;
        } else if wading && self.posture == Posture::Prone {
            self.posture = Posture::Crouch;
        }
    }

    /// One record of the dodge `dodge` moved by the runner's clip motion `step`: the step in the
    /// body's frame turned to its facing ([`ActionMotion`]); gives the distance. Observed
    /// (`playeractions_dodge.actionlist`, build 25810808): the roll's `AnimationDrivenMotion`
    /// entries have `RotationMultiplier` 0, so the clip's root moves the body along its facing,
    /// which the roll's facing entries turn.
    fn dodge_step(&mut self, dodge: Dodge, step: DrivenStep, dt_s: f32) -> f32 {
        let way = self.body_way(step);
        let distance = way[0].hypot(way[1]);
        if distance > f32::EPSILON {
            self.heading = [way[0] / distance, way[1] / distance];
        }
        self.speed_mps = distance / dt_s;
        // The roll ends the sprint's travel mode (`Sprint_TravelMode`), so the road boost counts
        // its 3 s again from the sprint after it (retail bow window `Playthrough_Part_06`: a roll
        // at d606, the sprint again at d615, the road speed 6.3 m/s from d671).
        self.sprint_s = 0.0;
        self.dodge = Some(Dodge {
            is_back: dodge.is_back || step.back,
            moved: true,
        });
        self.post_dodge_decel = false;
        self.dodge_braking = false;
        distance
    }

    /// The clip motion `step`, given in the body's frame, on the ground plane: along the body's
    /// facing, which the action's facing entries turn. The table keeps the yaw of the clip's
    /// root (`RotationMultiplier` 1 in six player list entries: the sprint 180s, the inventory's
    /// and a social action's), and the body turns by it only in the turning clips
    /// ([`DrivenStep::turn`]).
    fn body_way(&self, step: DrivenStep) -> [f32; 2] {
        // A turning clip's root place is in the body's frame at the fragment's start: the body
        // has turned by the root's yaw since then ([`ClipTurn::from_rad`]).
        let frame_yaw =
            self.body_yaw.unwrap_or_default() - step.turn.map_or(0.0, |turn| turn.from_rad);
        let (forward, right) = yaw_axes(frame_yaw);
        let [side, ahead] = step.local_m;
        [
            right[0] * side + forward[0] * ahead,
            right[1] * side + forward[1] * ahead,
        ]
    }

    /// The record's move of the clip-driven step `step` on the ground plane: its root along the
    /// body's facing ([`Self::body_way`]), plus, on a mount, the velocity its entry keeps
    /// ([`KeptVelocity`]); a turning clip turns the body by its root's yaw in the record
    /// ([`ClipTurn`]). The kept velocity is taken from the body's motion as the step's fragment
    /// starts, less its start reduction and up to its most speed, and falls by its brake along
    /// the body's right and forward. On foot the root alone moves the body: Observed (live
    /// 2026-12-11 sim-3 with the client trace) the side sprint 180s, whose root is the same
    /// clip's, slid 7.16 m/s in their first record, the root's speed with no kept sprint
    /// speed on top. Inferred: `Sprint_180_Turn` adds none either; with its kept 5.5 m/s on top
    /// ours went 12.7 m/s and refused its own move as too fast.
    fn kept_way(&mut self, step: DrivenStep, dt_s: f32) -> [f32; 2] {
        let root = self.body_way(step);
        if let Some(turn) = step.turn {
            self.body_yaw = Some(self.body_yaw.unwrap_or_default() + turn.by_rad);
        }
        let Some(kept) = step.kept else {
            return root;
        };
        let moving = [
            self.heading[0] * self.speed_mps,
            self.heading[1] * self.speed_mps,
        ];
        let (forward, right) = yaw_axes(self.body_yaw.unwrap_or_default());
        let Some(mounted) = self.mount.as_mut() else {
            return root;
        };
        let play = mounted
            .kept
            .filter(|play| play.fragment_start_us == step.fragment_start_us)
            .unwrap_or_else(|| {
                let speed = moving[0].hypot(moving[1]);
                let kept_speed =
                    (speed - kept.reduce_initial_mps).clamp(0.0, kept.max_mps.max(0.0));
                let share = if speed > f32::EPSILON {
                    kept_speed / speed
                } else {
                    0.0
                };
                KeptPlay {
                    fragment_start_us: step.fragment_start_us,
                    velocity_mps: [moving[0] * share, moving[1] * share],
                }
            });
        let along =
            |axis: [f32; 2]| play.velocity_mps[0] * axis[0] + play.velocity_mps[1] * axis[1];
        let braked = |speed: f32, decel_mps2: f32| {
            let fall = decel_mps2 * dt_s;
            if speed > 0.0 {
                (speed - fall).max(0.0)
            } else {
                (speed + fall).min(0.0)
            }
        };
        let side = braked(along(right), kept.decel_mps2[0]);
        let ahead = braked(along(forward), kept.decel_mps2[1]);
        mounted.kept = Some(KeptPlay {
            velocity_mps: [
                right[0] * side + forward[0] * ahead,
                right[1] * side + forward[1] * ahead,
            ],
            ..play
        });
        [
            root[0] + play.velocity_mps[0] * dt_s,
            root[1] + play.velocity_mps[1] * dt_s,
        ]
    }

    /// The dodge `dodge` is over: the keys move the body on from the roll's speed in this
    /// record.
    const fn end_dodge(&mut self, dodge: Dodge) {
        self.dodge = None;
        self.just_dodged = true;
        self.just_dodged_back = dodge.is_back;
        self.post_dodge_decel = false;
        self.dodge_braking = false;
    }

    /// One record of an animation's motion `motion` (m on the ground plane): its heading and
    /// speed; gives the distance.
    fn driven_step(&mut self, motion: [f32; 2], dt_s: f32) -> f32 {
        let distance = motion[0].hypot(motion[1]);
        if distance > f32::EPSILON {
            self.heading = [motion[0] / distance, motion[1] / distance];
        }
        self.speed_mps = distance / dt_s;
        self.sprint_s = 0.0;
        distance
    }

    /// Stops the keys' motion at once: no speed, no sprint, no stop or turn under way. Gives the
    /// distance of the record: none.
    const fn stand_still(&mut self) -> f32 {
        self.speed_mps = 0.0;
        self.sprint_s = 0.0;
        self.moving_back = false;
        self.post_dodge_decel = false;
        self.dodge_braking = false;
        self.sprint_180_step = None;
        self.sprint_180_braking = false;
        self.sprint_180_exit = 0;
        self.stop_ticks = 0;
        self.resuming_from_stop = false;
        self.was_accelerating = false;
        self.last_moved_mps = 0.0;
        0.0
    }

    /// One record of the keys' motion: the new speed and heading; gives the distance, at the
    /// speed the body had before the record's change along the new heading (the speed rises and
    /// falls from the next record on; a swim dash takes its speed at once). Move physics study
    /// 2026-11-21: in 33 clean forward starts of the 12 study ledgers, retail's steps after the
    /// press record were 0.02, 0.05, 0.06, 0.09, 0.11, 0.13, 0.16 and 0.18 m, a speed that rose
    /// by 20 m/s² one record later than the key; in 63 sprint stops it slid a median 0.71 m after
    /// the release's record (0.67 m with the lag, 0.51 m without).
    fn key_step(
        &mut self,
        intent: Intent,
        yaw: f32,
        dt_s: f32,
        dashing: bool,
        wading: bool,
    ) -> f32 {
        const BACK_TURN_ACCEL_MPS2: f32 = 25.0;
        const DODGE_REVERSE_DECEL_MPS2: f32 = 25.0;
        const FULL_STOP_DECEL_MPS2: f32 = 18.5;
        const SHORT_STOP_DECEL_MPS2: f32 = 25.0;
        const SHORT_STOP_S: f32 = 0.27;
        const REVERSE_DOT_MAX: f32 = -0.85;
        /// The longest stop, in records, after which a side reversal still waits for the runner's
        /// side sprint 180 (`live-20261206a` c=7506 and c=7553: the 180 after 4 to 6 records).
        const BRIEF_STOP_MAX_RECORDS: u8 = 6;

        let before_mps = self.speed_mps;
        let keys = (intent.forward, intent.right);
        let keys_turned = std::mem::replace(&mut self.turn_keys, keys) != keys;
        let key_turn_mps2 = self.key_turn_mps2.take();
        let just_dodged = std::mem::take(&mut self.just_dodged);
        let just_dodged_back = std::mem::take(&mut self.just_dodged_back);
        if self.posture_change_s > 0.0 {
            // The posture change holds the body: it slows in its own direction.
            self.posture_change_s = (self.posture_change_s - dt_s).max(0.0);
            self.speed_mps = (self.speed_mps - POSTURE_CHANGE_DECELERATION_MPS2 * dt_s).max(0.0);
            self.sprint_s = 0.0;
            self.moving_back = false;
            self.post_dodge_decel = false;
            self.dodge_braking = false;
            self.sprint_180_step = None;
            self.sprint_180_braking = false;
            self.sprint_180_exit = 0;
            self.stop_ticks = 0;
            self.was_accelerating = false;
            self.last_moved_mps = before_mps;
            return before_mps * dt_s;
        }
        if self.holds_jump_speed() {
            // While airborne (`Vertical::Jumping`), keyboard jumps blend horizontal velocity
            // from `jump_liftoff_vel` toward the held key control vector in the body's frame
            // (`3.0 m/s` forward, `1.8 m/s` side/back; live 2026-12-05 `live-20261205f` 44
            // turning ticks: `0.098 m/s` mean error); the jump's facing entries turn the body
            // ([`Character::turn_body`]). During `WindUp` (before liftoff) or with a stick,
            // velocity stays locked.
            if matches!(self.vertical, Vertical::Jumping(_))
                && intent.stick.is_none()
                && self.jump_speed_mps > 0.1
            {
                let next_by = self.body_yaw.unwrap_or(yaw);
                let v0 = self.jump_liftoff_vel;
                let (vx, vy) = if intent.forward != 0 || intent.right != 0 {
                    let (fwd_axis, right_axis) = yaw_axes(next_by);
                    let mut cf = match intent.forward.cmp(&0) {
                        std::cmp::Ordering::Greater => self.jump_speed_mps * AIR_CTRL_FWD_SHARE,
                        std::cmp::Ordering::Less => -self.jump_speed_mps * AIR_CTRL_BACK_SHARE,
                        std::cmp::Ordering::Equal => 0.0,
                    };
                    let mut cr =
                        f32::from(intent.right) * self.jump_speed_mps * AIR_CTRL_SIDE_SHARE;
                    if intent.forward != 0 && intent.right != 0 {
                        cf *= std::f32::consts::FRAC_1_SQRT_2;
                        cr *= std::f32::consts::FRAC_1_SQRT_2;
                    }
                    let cx = cf * fwd_axis[0] + cr * right_axis[0];
                    let cy = cf * fwd_axis[1] + cr * right_axis[1];
                    let cmag = cx.hypot(cy);
                    let keep = (1.0 - cmag / self.jump_speed_mps).max(0.0);
                    (v0[0] * keep + cx, v0[1] * keep + cy)
                } else {
                    (v0[0], v0[1])
                };
                let nspd = vx.hypot(vy);
                if nspd > f32::EPSILON {
                    self.heading = [vx / nspd, vy / nspd];
                }
                self.speed_mps = nspd;
                self.moving_back = false;
                self.post_dodge_decel = false;
                self.dodge_braking = false;
                self.sprint_180_step = None;
                self.sprint_180_braking = false;
                self.sprint_180_exit = 0;
                self.stop_ticks = 0;
                self.was_accelerating = false;
                self.last_moved_mps = nspd;
                return nspd * dt_s;
            }
            // A wall or the client's camera ([`Character::slow_to`]) slowed it: it goes back to
            // the jump's speed at the keys' rates, along its way.
            let target = self.jump_speed_mps;
            self.speed_mps = if target >= self.speed_mps {
                (self.speed_mps + ACCELERATION_MPS2 * dt_s).min(target)
            } else {
                (self.speed_mps - DECELERATION_MPS2 * dt_s).max(target)
            };
            self.moving_back = false;
            self.post_dodge_decel = false;
            self.dodge_braking = false;
            self.sprint_180_step = None;
            self.sprint_180_braking = false;
            self.sprint_180_exit = 0;
            self.stop_ticks = 0;
            self.was_accelerating = false;
            self.last_moved_mps = before_mps;
            return before_mps * dt_s;
        }
        if just_dodged
            && !intent.moves()
            && self.equip_load == EquipLoad::Fast
            && self.posture == Posture::Stand
            && !dashing
            && !self.swimming
            && !wading
        {
            // A fast roll (`*_light_to_crch`) released with no movement keys at `0.50 s` enters
            // `Idle_Crouch -> Stand_FromCrouch` at `0 m/s` instead of sliding from `8.7 m/s`
            // (live 2026-12-05 `live-20261205c` c=1099..1116, c=1703..1705; `live-20261205d`
            // c=1313..1328).
            return self.stand_still();
        }
        // The base layer's `Idle` stands the body, keys held or not ([`Character::set_base_idle`]).
        if self.base_idle && !dashing && !self.swimming && self.mount.is_none() {
            return self.stand_still();
        }
        let just_blocked = intent.block && !self.was_blocking;
        self.was_blocking = intent.block;
        let standing_free = self.posture == Posture::Stand
            && !(dashing || self.swimming || wading || intent.block || intent.walk)
            && !self.walking;
        // The keys move the body along its facing where an `InputRelativeFacing` turns it, else
        // along their way as the camera sees it ([`Character::moves_along_body`]).
        let move_yaw = self.body_yaw.unwrap_or(yaw);
        let way = if self.moves_along_body() {
            intent.moves().then(|| yaw_axes(move_yaw).0)
        } else {
            key_direction(intent, yaw)
        };
        let heading = way.map(|way| self.fall_steered(way, dt_s));
        let pace = self.pace(intent, dashing, wading);
        // The brake of a stop: a drawn weapon's stop decelerates at `18.5 m/s²` for a full sprint
        // stop and `25 m/s²` after its first record for a short one (`sprint_s < 0.27 s`); others
        // at the pace's deceleration.
        let drawn_stop = self.faces_camera && standing_free && intent.stick.is_none();
        let stop_decel_mps2 = |stopped_from_short: bool, past_first_record: bool| {
            if !drawn_stop || stopped_from_short && !past_first_record {
                pace.deceleration_mps2
            } else if stopped_from_short {
                SHORT_STOP_DECEL_MPS2
            } else {
                FULL_STOP_DECEL_MPS2
            }
        };
        let target = if heading.is_some() {
            pace.speed_mps
        } else {
            0.0
        };
        let aiming = intent.block && !self.blocks_not_aims;
        let aims_on_foot = aiming
            && self.posture == Posture::Stand
            && self.is_grounded()
            && !dashing
            && !self.swimming
            && !wading
            && self.mount.is_none();
        if just_dodged && aims_on_foot {
            // A roll that hands over to the aim leaves the body still in the aim's first record;
            // the aim walk speeds up from there. Observed (retail client traces 2026-12-16 b and
            // d): 16 of 16 rolls into the aim moved 0.00 m in the first strafe record, then
            // 0.36 to 0.47, 0.8 and 1.2 m/s, from roll speeds of 6.7 to 8.9 m/s. Live
            // 2026-12-17 20:19:26 UTC (records 3505 to 3513): ours slid on from 7.3 m/s, the
            // client was pulled ahead and sprinted out of its aim.
            self.stand_still();
            self.heading = heading.unwrap_or(self.heading);
            self.speed_mps = (pace.acceleration_mps2 * dt_s).min(target);
            return 0.0;
        }
        if self.blocks_not_aims
            && just_blocked
            && self.posture == Posture::Stand
            && self.is_grounded()
            && !dashing
            && !self.swimming
            && !wading
            && self.mount.is_none()
            && self.speed_mps > pace.speed_mps
        {
            // Pressing shield/weapon block while sprinting drops client velocity to `0.00 m/s` on
            // the press tick, then accelerates at `BLOCK_ACCELERATION_MPS2` (`0.00 -> 0.81..0.83 ->
            // 1.63..1.68 -> 2.00 m/s`; live 2026-12-05 `live-20261205i` c=586, c=640, c=696, c=780).
            self.speed_mps = 0.0;
            self.sprint_s = 0.0;
            self.moving_back = false;
            self.post_dodge_decel = false;
            self.dodge_braking = false;
            self.sprint_180_step = None;
            self.sprint_180_braking = false;
            self.sprint_180_exit = 0;
            self.stop_180_pending = false;
            self.stop_ticks = 0;
            self.resuming_from_stop = false;
            self.was_accelerating = false;
            self.last_moved_mps = 0.0;
            return 0.0;
        }
        if let Some((old_heading, new_heading, idx)) = self.sprint_180_step {
            let continues = heading.is_some_and(|way| {
                standing_free
                    && self.may_sprint()
                    && intent.forward == 0
                    && intent.right != 0
                    && way[0] * new_heading[0] + way[1] * new_heading[1] > 0.5
            });
            if continues {
                let speed = self.sprint_180_root.and_then(|root| root.speed_at(idx));
                let out = if let Some(v) = speed {
                    if v < 0.0 {
                        self.heading = old_heading;
                        self.speed_mps = -v;
                        self.sprint_s = 0.0;
                    } else {
                        self.heading = new_heading;
                        self.speed_mps = v.min(target);
                        self.sprint_s += dt_s;
                    }
                    self.sprint_180_step = Some((old_heading, new_heading, idx + 1));
                    self.speed_mps
                } else {
                    self.heading = new_heading;
                    self.speed_mps = target;
                    self.sprint_s += dt_s;
                    self.sprint_180_step = None;
                    target
                };
                self.moving_back = false;
                self.dodge_braking = false;
                self.stop_ticks = 0;
                self.was_accelerating = false;
                self.last_moved_mps = out;
                return out * dt_s;
            }
            self.sprint_180_step = None;
        }
        let travel_sprint =
            heading.is_some() && standing_free && self.may_sprint() && intent.forward >= 0;
        // Back-dodge (`BackNav`) transitioning directly into a forward sprint (`W`) plays one tick
        // of `25 m/s²` deceleration (`Strafe` transition, `-7.57 m/s`) and then enters `Sprint` on
        // the next tick, resetting backward velocity to zero and accelerating forward from rest
        // (live 2026-12-05 `live-20261205d` c=1448..1465: `-8.41 -> -7.57 -> +0.66 -> +1.33`).
        if just_dodged && just_dodged_back && travel_sprint && !dashing {
            self.speed_mps = (self.speed_mps - DODGE_REVERSE_DECEL_MPS2 * dt_s).max(0.0);
            self.sprint_s = 0.0;
            self.moving_back = true;
            self.post_dodge_decel = false;
            self.dodge_braking = false;
            self.stop_ticks = 0;
            self.was_accelerating = false;
            self.last_moved_mps = self.speed_mps;
            return self.speed_mps * dt_s;
        }
        let back_to_sprint = self.moving_back && travel_sprint && !dashing;
        if back_to_sprint && let Some(way) = heading {
            // Leaving a standing back-strafe (`Strafe_*`) or coasting backward out of a back-dodge
            // into a standing sprint (`Sprint_Start`/`Sprint`) resets client velocity to zero and
            // accelerates from rest immediately with no 1-tick lag (live 2026-12-05
            // `live-20261205a` c=4798/6095/9306; `live-20261205d` c=1464, c=1540, c=2236).
            self.heading = way;
            self.speed_mps = (pace.acceleration_mps2 * dt_s).min(target);
            self.sprint_s += dt_s;
            self.moving_back = false;
            self.post_dodge_decel = false;
            self.dodge_braking = false;
            self.sprint_180_braking = false;
            self.sprint_180_exit = 0;
            self.stop_ticks = 0;
            self.resuming_from_stop = false;
            self.stopped_from_short = false;
            self.was_accelerating = false;
            self.last_moved_mps = self.speed_mps;
            return self.speed_mps * dt_s;
        }
        let reverses = heading.is_some_and(|way| {
            !dashing
                && (self.keys_moved || just_dodged || self.dodge_braking || self.sprint_180_starts)
                && self.speed_mps > 0.0
                && way[0] * self.heading[0] + way[1] * self.heading[1] < REVERSE_DOT_MAX
        });
        if !reverses {
            self.stop_180_pending = false;
        }
        if reverses {
            // A direct pure side-sprint 180° reversal plays the `Sprint_180` root-motion curve
            // ([`Sprint180Root`], sliding `0.98 m` over 9 ticks then pushing off
            // `0.07 -> 3.33 -> 5.48 m/s`; live 2026-12-05 `live-20261205d` c=754, 834, 2304).
            // A side reversal across a brief `Nav_Stop` (`stop_ticks` in
            // `1..=BRIEF_STOP_MAX_RECORDS`, `speed_mps >= 1.0`) brakes until the runner starts
            // the side sprint 180, and slides from that record ([`Self::set_sprint_180_turns`]).
            // A pad's stick to the side is the side key: its intent keeps the stick only while
            // the stick strafes, and the runner plays the turn for it as for the keys.
            let pure_side = standing_free
                && self.may_sprint()
                && intent.forward == 0
                && intent.right != 0
                && !just_dodged
                && !self.dodge_braking;
            if pure_side {
                self.stop_180_pending |= (1..=BRIEF_STOP_MAX_RECORDS).contains(&self.stop_ticks)
                    && self.speed_mps >= 1.0;
            } else {
                self.stop_180_pending = false;
            }
            let brief_stop_fire = self.sprint_180_starts;
            let direct_180 =
                !self.stop_180_pending && self.speed_mps > 4.5 && self.sprint_s >= 0.067;
            if pure_side
                && (direct_180 || brief_stop_fire)
                && let Some(way) = heading
                && let Some(first) = self.sprint_180_root.and_then(|root| root.speed_at(0))
            {
                let v0 = -first;
                self.sprint_180_step = Some((self.heading, way, 1));
                self.speed_mps = v0;
                self.sprint_s = 0.0;
                self.moving_back = false;
                self.post_dodge_decel = false;
                self.dodge_braking = false;
                self.sprint_180_braking = false;
                self.sprint_180_exit = 0;
                self.stop_180_pending = false;
                self.stop_ticks = 0;
                self.was_accelerating = false;
                self.last_moved_mps = v0;
                return v0 * dt_s;
            }
            // Keys that turn the way opposite to the motion slow the body along its old way first;
            // it turns to the new way once it stands. Reversing immediately out of a dodge brakes
            // at `25 m/s²` along the dodge heading instead of flipping velocity 180° in one frame
            // (live 2026-12-05 `live-20261205c` c=579..582).
            let from_dodge = just_dodged || self.dodge_braking;
            if from_dodge {
                self.dodge_braking = true;
            } else if standing_free
                && self.may_sprint()
                && intent.forward == 0
                && intent.right != 0
                && self.speed_mps > 1.0
            {
                self.sprint_180_braking = true;
            }
            // A reversal that waits for the runner's 180 keeps the stop's brake, as retail's
            // `Nav_Stop` does to its end (retail run `rapid-movement-and-weapons`, 2026-12-16:
            // 4.86, 4.21, 3.56 m/s in the stop's records after the new side's key).
            let decel = if from_dodge {
                DODGE_REVERSE_DECEL_MPS2
            } else if self.stop_180_pending {
                stop_decel_mps2(self.stopped_from_short, true)
            } else {
                pace.deceleration_mps2
            };
            self.speed_mps = (self.speed_mps - decel * dt_s).max(0.0);
            if self.speed_mps <= 0.0 {
                self.dodge_braking = false;
                if self.sprint_180_braking {
                    self.sprint_180_exit = 2;
                    self.sprint_180_braking = false;
                }
            }
            self.sprint_s = 0.0;
            self.moving_back = false;
            self.post_dodge_decel = false;
            self.stop_ticks = 0;
            self.resuming_from_stop = false;
            self.was_accelerating = false;
            let out = if from_dodge {
                self.speed_mps
            } else {
                before_mps
            };
            self.last_moved_mps = out;
            return out * dt_s;
        }
        self.dodge_braking = false;
        let mut moved_mps: Option<f32> = None;

        if let Some(way) = heading {
            if self.stop_ticks > 0 {
                self.resuming_from_stop = true;
            }
            self.stop_ticks = 0;
            self.stopped_from_short = false;
            self.sprint_180_braking = false;
            // When a sheathed non-back dodge ends into non-back movement, the client carries
            // the dodge speed along its body facing (`move_yaw`), then blends the 2D velocity
            // vector toward `way * target` at `20 m/s²` (`pace.deceleration_mps2`) instead of
            // teleporting `self.heading = way` (live 2026-12-05 `live-20261205e` c=2092..2093, c=2510..2515: `0.01..0.06 m/s` error
            // vs `1.37 m` / `30.5 m/s` snaps).
            let post_dodge_turn = just_dodged
                && !just_dodged_back
                && standing_free
                && travel_sprint
                && !dashing
                && intent.stick.is_none();
            if post_dodge_turn && !self.faces_camera {
                self.heading = [-move_yaw.sin(), move_yaw.cos()];
            }
            if post_dodge_turn {
                self.post_dodge_decel = self.speed_mps > target + SPEED_ROUNDING_MPS;
            }
            let dot = way[0] * self.heading[0] + way[1] * self.heading[1];
            if dashing {
                self.heading = way;
                self.speed_mps = target;
                self.sprint_180_exit = 0;
                self.post_dodge_decel = false;
                self.resuming_from_stop = false;
                moved_mps = Some(target);
            } else if self.sprint_180_exit > 0
                && travel_sprint
                && intent.forward == 0
                && intent.right != 0
            {
                // `Sprint_RightToLeft_180` / `Sprint_LeftToRight_180` root-motion push-off at the
                // end of the turn: client jumps `0.07 -> 3.35 -> 5.48 m/s` in 2 ticks instead of
                // crawling linearly for 8 ticks (live 2026-12-05 `live-20261205b` c=609..611,
                // c=658..660, c=708..710).
                self.heading = way;
                let push = if self.sprint_180_exit == 2 {
                    SPRINT_180_EXIT_FIRST_MPS.min(target)
                } else {
                    target
                };
                self.speed_mps = push;
                self.sprint_180_exit -= 1;
                self.post_dodge_decel = false;
                moved_mps = Some(push);
            } else if standing_free
                && (self.keys_moved || post_dodge_turn || self.post_dodge_decel)
                && !self.wall_slid
                && (intent.stick.is_none() || self.mount.is_none())
                && self.speed_mps > 0.1
                && dot < TURN_DOT_MAX
            {
                // Non-reversal direction turns (both sheathed and drawn, e.g. W+A -> W, W -> W+A,
                // W -> A, D -> S+D) step the 2D velocity vector toward `way * target`: a turn of
                // the move keys in [`KEY_TURN_BLEND_S`], a turn of the camera or the stick at
                // `42 m/s²` (`84 m/s²` for obtuse `> 90°` turns), `25 m/s²` when entering
                // back-strafe, and `20 m/s²` while decelerating out of a non-back dodge, instead of
                // teleporting `self.heading` in one tick (live 2026-12-05 `live-20261205b`
                // c=378..388, c=1082..1102; `live-20261205c` c=356..357, c=930, c=1081..1085;
                // `live-20261205e` c=2092..2093, c=2510..2515). A pad's stick turns at the same
                // rates. Inferred: the client moves the body by the same motion entries for the
                // keys and the stick (the stick's move replaces the keys': `FUN_142565c50`,
                // `AnalogInputOverride="LeftAnalog"`). Observed (VM 2026-12-14, build e6d07e79, a
                // pad player's record 20313): with no rate the stick turned the velocity 136
                // degrees in one record. A horse's stick keeps the horse's own pad turn rates
                // ([`MountPace::turn_gamepad`], the mount table's).
                self.sprint_180_exit = 0;
                let from_post_dodge = post_dodge_turn || self.post_dodge_decel;
                let cur = [
                    self.heading[0] * self.speed_mps,
                    self.heading[1] * self.speed_mps,
                ];
                let tgt = [way[0] * target, way[1] * target];
                let dv = [tgt[0] - cur[0], tgt[1] - cur[1]];
                let dvn = dv[0].hypot(dv[1]);
                let (rate, key_turn) = if intent.forward < 0 {
                    (BACK_TURN_ACCEL_MPS2, false)
                } else if from_post_dodge {
                    (pace.deceleration_mps2, false)
                } else if self.resuming_from_stop {
                    (pace.acceleration_mps2, false)
                } else if intent.stick.is_none() && (keys_turned || key_turn_mps2.is_some()) {
                    let rate = match key_turn_mps2 {
                        Some(rate) if !keys_turned => rate,
                        _ => dvn / KEY_TURN_BLEND_S,
                    };
                    (rate, true)
                } else if dot < 0.0 {
                    (SHARP_TURN_ACCEL_MPS2, false)
                } else {
                    (SPRINT_TURN_ACCEL_MPS2, false)
                };
                let step = rate * dt_s;
                if key_turn {
                    self.key_turn_mps2 = (dvn > step).then_some(rate);
                }
                let next = if dvn <= step {
                    tgt
                } else {
                    [cur[0] + dv[0] * (step / dvn), cur[1] + dv[1] * (step / dvn)]
                };
                let nspd = next[0].hypot(next[1]);
                if nspd > f32::EPSILON {
                    self.heading = [next[0] / nspd, next[1] / nspd];
                } else {
                    self.heading = way;
                }
                self.speed_mps = nspd;
                self.post_dodge_decel =
                    from_post_dodge && dvn > step && nspd > target + SPEED_ROUNDING_MPS;
                self.resuming_from_stop = self.resuming_from_stop && dvn > step;
                moved_mps = Some(nspd);
            } else {
                self.resuming_from_stop = false;
                self.sprint_180_exit = 0;
                self.heading = way;
                if target >= self.speed_mps {
                    self.post_dodge_decel = false;
                    self.speed_mps = (self.speed_mps + pace.acceleration_mps2 * dt_s).min(target);
                    if self.blocks_not_aims && intent.block {
                        moved_mps = Some(self.speed_mps);
                    }
                } else if (just_dodged || self.post_dodge_decel) && standing_free {
                    // Decelerating out of a dodge down to target speed has no 1-tick lag, and
                    // back-strafe slows at `25 m/s²` (`live-20261205d` c=1282, 1521, 1735, 1782,
                    // 2219, 6011).
                    let decel = if intent.forward < 0 {
                        DODGE_REVERSE_DECEL_MPS2
                    } else {
                        pace.deceleration_mps2
                    };
                    self.speed_mps = (self.speed_mps - decel * dt_s).max(target);
                    self.post_dodge_decel = self.speed_mps > target + SPEED_ROUNDING_MPS;
                    moved_mps = Some(self.speed_mps);
                } else {
                    self.post_dodge_decel = false;
                    self.speed_mps = (self.speed_mps - pace.deceleration_mps2 * dt_s).max(target);
                }
            }
        } else {
            self.sprint_180_braking = false;
            self.sprint_180_exit = 0;
            self.post_dodge_decel = false;
            self.resuming_from_stop = false;
            if drawn_stop {
                // Drawn-weapon stops decelerate immediately on the key-release tick (8 of 8 stops
                // in live 2026-12-05 `live-20261205b`: c=379/396/412/425/437/1345/2231/4023), at
                // `18.5 m/s²` for full sprint stops (`0.725 m` slide, matching retail median
                // `0.71 m`) and `25 m/s²` after tick 0 for short stops (`sprint_s < 0.27 s`).
                if self.stop_ticks == 0 {
                    if self.was_accelerating && self.last_moved_mps < self.speed_mps {
                        self.speed_mps = self.last_moved_mps;
                    }
                    self.stopped_from_short = self.sprint_s < SHORT_STOP_S && self.speed_mps < 4.5;
                }
                let decel = stop_decel_mps2(self.stopped_from_short, self.stop_ticks >= 1);
                self.speed_mps = (self.speed_mps - decel * dt_s).max(0.0);
                self.stop_ticks = self.stop_ticks.saturating_add(1);
                moved_mps = Some(self.speed_mps);
            } else if aims_on_foot {
                // An aim walk stops at once: it moves at its speed in the release's record and
                // not at all after it. Observed (retail client traces 2026-12-16 a, b and d): 39
                // of 41 aimed walk stops went from 1.6 m/s to 0.00 m/s in one record.
                self.speed_mps = 0.0;
                self.stop_ticks = self.stop_ticks.saturating_add(1);
            } else {
                self.speed_mps = (self.speed_mps - pace.deceleration_mps2 * dt_s).max(0.0);
                self.stop_ticks = self.stop_ticks.saturating_add(1);
            }
        }
        // Keep `moving_back` alive while coasting to a stop from backward motion / back-dodge so
        // pressing forward mid-stop still resets velocity via `back_to_sprint` (`live-20261205d`
        // c=1538..1541).
        self.moving_back = if heading.is_some() {
            standing_free && intent.forward < 0
        } else {
            self.moving_back && self.speed_mps > 0.0
        };
        if travel_sprint {
            self.sprint_s += dt_s;
        } else if self.is_grounded() {
            self.sprint_s = 0.0;
        }
        // A blocking body that slows moves at its new speed (move physics study 2026-11-21:
        // retail moved 0.000 m, median of 447 block stops, in the record after the release; the
        // block's move rows are `Forced`, `playeractions_nav.actionlist` `Block_Nav_Speed`).
        // An aim keeps the lag of the keys: retail 7 of 7 aims from a sprint moved at the sprint
        // speed in the aim's first record.
        let blocking_slows = intent.block && self.blocks_not_aims && self.speed_mps < before_mps;
        let out_mps = if let Some(speed) = moved_mps {
            speed
        } else if blocking_slows {
            self.speed_mps
        } else {
            before_mps
        };
        self.was_accelerating =
            heading.is_some() && moved_mps.is_none() && self.speed_mps > out_mps;
        self.last_moved_mps = out_mps;
        out_mps * dt_s
    }

    /// The speed its keys ask for in its mode now, and how fast it gets there; `dashing` in a
    /// swim dash, `wading` in shallow water. The order is the action lists' (`Wade` first, then
    /// `Block_Nav_Speed`, the walk rows, the posture rows).
    fn pace(&self, intent: Intent, dashing: bool, wading: bool) -> Pace {
        if let Some(mounted) = &self.mount {
            return mounted.pace(intent);
        }
        let way = intent
            .stick
            .unwrap_or([f32::from(intent.right), f32::from(intent.forward)]);
        if let Some(keys) = self.ability_keys() {
            return Pace {
                speed_mps: keys.speed_along(way),
                acceleration_mps2: ACCELERATION_MPS2,
                deceleration_mps2: keys.brake_mps2,
            };
        }
        if let Some(keys) = self.action_motion.and_then(|motion| motion.hip_fire_keys) {
            return Pace::even(keys.speed_along(way), keys.brake_mps2);
        }
        let back = intent.forward < 0;
        // A body that may not sprint ([`Self::may_sprint`]) runs.
        let running = self.walking || !self.may_sprint();
        let slow = back || running || intent.walk || intent.block;
        if dashing {
            return Pace::even(SWIM_DASH_SPEED_MPS, SWIM_DECELERATION_MPS2);
        }
        if self.swimming {
            return Pace {
                speed_mps: SWIM_SPEED_MPS,
                acceleration_mps2: SWIM_ACCELERATION_MPS2,
                deceleration_mps2: SWIM_DECELERATION_MPS2,
            };
        }
        if wading {
            return match (slow, self.posture) {
                (true, _) => Pace::even(WADE_SLOW_SPEED_MPS, WADE_SLOW_ACCELERATION_MPS2),
                (false, Posture::Stand) => Pace::even(WADE_SPEED_MPS, ACCELERATION_MPS2),
                (false, Posture::Crouch | Posture::Prone) => {
                    Pace::even(WADE_CROUCH_SPEED_MPS, ACCELERATION_MPS2)
                }
            };
        }
        if intent.block && !self.blocks_not_aims {
            return Pace {
                speed_mps: AIM_SPEED_MPS,
                acceleration_mps2: AIM_ACCELERATION_MPS2,
                deceleration_mps2: AIM_DECELERATION_MPS2,
            };
        }
        if intent.block {
            let speed = if intent.forward > 0 {
                BLOCK_SPEED_MPS
            } else {
                BLOCK_BACK_SPEED_MPS
            };
            return Pace::even(speed, BLOCK_ACCELERATION_MPS2);
        }
        let prone_slow = |speed_mps| Pace {
            speed_mps,
            acceleration_mps2: PRONE_SLOW_ACCELERATION_MPS2,
            deceleration_mps2: PRONE_SLOW_DECELERATION_MPS2,
        };
        match self.posture {
            Posture::Stand if self.force_walk => {
                Pace::even(FORCE_WALK_SPEED_MPS, WALK_ACCELERATION_MPS2)
            }
            Posture::Crouch if self.force_walk => {
                Pace::even(CROUCH_WALK_SPEED_MPS, CROUCH_WALK_ACCELERATION_MPS2)
            }
            Posture::Stand if intent.walk => Pace::even(WALK_SPEED_MPS, WALK_ACCELERATION_MPS2),
            Posture::Crouch if intent.walk => {
                Pace::even(CROUCH_WALK_SPEED_MPS, CROUCH_WALK_ACCELERATION_MPS2)
            }
            Posture::Prone if intent.walk => prone_slow(PRONE_WALK_SPEED_MPS),
            Posture::Stand if running => Pace::even(RUN_SPEED_MPS, ACCELERATION_MPS2),
            Posture::Crouch if running => {
                Pace::even(CROUCH_RUN_SPEED_MPS, CROUCH_RUN_ACCELERATION_MPS2)
            }
            Posture::Prone if running => prone_slow(PRONE_RUN_SPEED_MPS),
            Posture::Stand if back => Pace::even(BACK_SPEED_MPS, ACCELERATION_MPS2),
            Posture::Crouch if back => {
                Pace::even(CROUCH_BACK_SPEED_MPS, CROUCH_BACK_ACCELERATION_MPS2)
            }
            Posture::Prone if back => Pace::even(PRONE_BACK_SPEED_MPS, ACCELERATION_MPS2),
            Posture::Stand => Pace {
                speed_mps: SPRINT_SPEED_MPS * self.sprint_speed_mod(),
                acceleration_mps2: ACCELERATION_MPS2,
                deceleration_mps2: DECELERATION_MPS2,
            },
            Posture::Crouch => Pace::even(CROUCH_SPEED_MPS, ACCELERATION_MPS2),
            Posture::Prone => Pace::even(PRONE_SPEED_MPS, ACCELERATION_MPS2),
        }
        .tilted(intent.stick, self.posture)
    }

    /// The sprint speed's factor: 1 plus the road boost's `SprintSpeedMod` while it lasts.
    fn sprint_speed_mod(&self) -> f32 {
        if self.has_road_boost() {
            1.0 + ROAD_SPRINT_SPEED_MOD
        } else {
            1.0
        }
    }

    /// The road boost after a record of `dt_s` (`Traversal_Road_Sprint_Speed_Boost`): on a road
    /// of `ground` after [`ROAD_SPRINT_DELAY_S`] of standing sprint and out of combat it lasts
    /// [`ROAD_HASTE_S`] from now; else it runs down.
    fn update_road_boost(&mut self, ground: &(impl Ground + ?Sized), dt_s: f32) {
        self.combat_s = (self.combat_s - dt_s).max(0.0);
        let on_road = self.on_road(ground);
        self.road_boost_on =
            on_road && self.sprint_s >= ROAD_SPRINT_DELAY_S && self.combat_s == 0.0;
        if self.road_boost_on {
            self.road_haste_s = ROAD_HASTE_S;
        } else {
            self.road_haste_s = (self.road_haste_s - dt_s).max(0.0);
        }
    }

    /// Whether it is on a road of `ground`: near the terrain where the road share is at least
    /// [`ROAD_SHARE_MIN`].
    fn on_road(&self, ground: &(impl Ground + ?Sized)) -> bool {
        let Position { x, y, z } = self.position;
        let near_terrain = ground
            .height_at(x, y)
            .is_some_and(|terrain| (z - terrain).abs() <= ROAD_HEIGHT_THRESHOLD_M);
        near_terrain && ground.road_share(x, y) >= ROAD_SHARE_MIN
    }

    /// The surface under its mount after `dt_s`, with the water `surface` there: deep water
    /// while it swims, else the depth over its feet ([`WaterDepth`]), else a road
    /// ([`Self::on_road`], Inferred: the client's road surface, as for the sprint's road boost)
    /// or off the roads; and its speeds there ([`MountPaces::after`]).
    fn update_mount_pace(
        &mut self,
        ground: &(impl Ground + ?Sized),
        surface: Option<f32>,
        dt_s: f32,
    ) {
        let Some(mut mounted) = self.mount else {
            return;
        };
        let depth = surface.map_or(WaterDepth::None, |surface| {
            WaterDepth::of(surface - self.position.z)
        });
        let now = match depth {
            _ if self.swimming => MountSurface::InDeepWater,
            WaterDepth::Shallow => MountSurface::InShallowWater,
            WaterDepth::VeryShallow => MountSurface::InVeryShallowWater,
            WaterDepth::None if self.on_road(ground) => MountSurface::OnRoad,
            WaterDepth::None => MountSurface::OffRoad,
        };
        if now == mounted.surface {
            mounted.surface_s += dt_s;
        } else {
            mounted.left = mounted.surface;
            mounted.surface = now;
            mounted.surface_s = 0.0;
        }
        mounted.pace = mounted
            .paces
            .after(mounted.surface, mounted.left, mounted.surface_s);
        self.mount = Some(mounted);
    }

    /// The keys' way `way` as a moving body in a fall off an edge follows it in `dt_s`: turned
    /// from its own way by at most [`FALL_TURN_RATE_RAD_S`]. On a floor, in a jump or at rest it
    /// takes `way`.
    fn fall_steered(&self, way: [f32; 2], dt_s: f32) -> [f32; 2] {
        if !matches!(self.vertical, Vertical::Falling(_)) || self.speed_mps <= 0.0 {
            return way;
        }
        let turned = turn_toward(
            self.heading[1].atan2(self.heading[0]),
            way[1].atan2(way[0]),
            FALL_TURN_RATE_RAD_S * dt_s,
        );
        [turned.cos(), turned.sin()]
    }

    /// Whether a moving jump holds its motion: from its press to its landing the keys neither
    /// turn it nor speed it up or slow it (the `Jump` action's `AnimationDrivenMotion` has no
    /// move of the keys, and its `InputRelativeFacing` repeats the press's input:
    /// `RepeatInitialInput`); a wall it slides along takes what it takes once. Observed, move
    /// physics study 2026-11-29 (1,201 retail forward jumps of 284 ledgers, the key held for
    /// 1 s): pressed at a median 1.1 m/s, retail went 0.98 to 1.16 m/s in every 67 ms from the
    /// press to 1 s after it (the body that ran on from its own 2.5 m/s: 2.0 to 3.1; one that
    /// turned back to its keys at a wall in every record lost its speed to 0.2 m/s); at 5.43
    /// m/s, 5.10 to 5.47 m/s until the landing. The held speed is the ground plane's share of
    /// the wind-up's last step: the 191 jumps pressed at 3.6 to 4.9 m/s (retail 4.5 m/s, the
    /// sampled tutorial ones on steps that rose 2 to 4 m/s) went on at 3.5 to 4.3 m/s in the air,
    /// where a body that kept its 5.5 m/s along the floor went 5.2 to 5.4. A speed that a wall
    /// or the camera lowered goes back to the held one: a body that kept the lowered speed to
    /// the landing raised the replay guard's pulled share of the tutorial sea and beach from 0.469
    /// to 0.475 (`content-tool` `own_replay`, at most 0.47).
    fn holds_jump_speed(&self) -> bool {
        self.moving_jump
            && (self.pad_fall
                || matches!(
                    self.vertical,
                    Vertical::WindUp {
                        standing: false,
                        ..
                    } | Vertical::Jumping(_)
                ))
    }

    /// Starts the climb of the traversal action `traversal` its runner started (with the vault
    /// clip `clip`) over the obstacle of that type ahead ([`TraversalFacts::ahead`] along
    /// [`Character::traversal_way`], the way the climb then moves): the step-up's clip and kept
    /// speed, the mantle's even move onto the top, or the vault's over it. Live 2026-12-09
    /// (records 5424 to 5455): a vault that moved along a wall slide's way went beside the
    /// ledge, stuck and fell; the client climbed straight in. No obstacle of that type ahead: no climb (the runner read the same facts
    /// before the body moved, so this holds only where the two were built apart).
    fn start_traversal(
        &mut self,
        traversal: Traversal,
        clip: TraversalClip,
        intent: Intent,
        ground: &(impl Ground + ?Sized),
    ) {
        let at = self.position;
        let Some(ledge) = TraversalFacts::ahead(ground, at, self.traversal_way).of(traversal)
        else {
            return;
        };
        let onto_top_m = ledge.face_m + PLAYER_RADIUS_M;
        let (climb, kept_mps) = match traversal {
            Traversal::StepUp => (Climb::StepUp, self.speed_mps.min(STEP_UP_KEPT_MAX_MPS)),
            Traversal::Mantle => {
                let (forward, lift) = clip.mantle_roots();
                (
                    Climb::Mantle { forward, lift },
                    self.speed_mps.min(STEP_UP_KEPT_MAX_MPS),
                )
            }
            Traversal::Vault => {
                let (xy_s, z_s) = clip.vault_seconds();
                (
                    Climb::Vault {
                        xy_s,
                        z_s,
                        reach_m: onto_top_m + ledge.length_m.unwrap_or_default(),
                    },
                    0.0,
                )
            }
            Traversal::Invalid => return,
        };
        self.jump_held = intent.jump;
        self.vertical = Vertical::Grounded;
        self.step_up = Some(StepUp {
            climb,
            direction: self.traversal_way,
            from_m: at.z,
            rise_m: ledge.rise_m,
            kept_mps,
            at_s: 0.0,
        });
    }

    /// Puts the body down after a climb: on the floor of `ground` within the plain step
    /// ([`STEP_UP_M`]) below its feet, or into a fall from where it is (a vault's far side).
    fn settle_after_climb(&mut self, ground: &(impl Ground + ?Sized)) {
        let at = self.position;
        match ground.floor_at(at.x, at.y, at.z) {
            Some(floor) if at.z - floor <= STEP_UP_M => {
                self.position.z = floor;
                self.vertical = Vertical::Grounded;
            }
            _ => self.vertical = Vertical::Falling(0.0),
        }
    }

    /// One record of the climb `step_up` (`ClearMotion`, then its clip's root, the speed it
    /// keeps and `TraversalFixUp`; a mantle by [`Climb::Mantle`]): along its way by the root and
    /// the kept speed, up by the lift's share of the obstacle; at the clip's end the body stands
    /// on the floor of `ground` there and the keys move it on. Gives its motion in the ground
    /// plane.
    fn step_up_step(
        &mut self,
        step_up: StepUp,
        dt_s: f32,
        ground: &(impl Ground + ?Sized),
    ) -> [f32; 2] {
        let end_s = step_up.at_s + dt_s;
        let (distance, lift, length_s) = match step_up.climb {
            Climb::StepUp => (
                clip_root(&STEP_UP_FORWARD_ROOT, end_s)
                    - clip_root(&STEP_UP_FORWARD_ROOT, step_up.at_s)
                    + step_up.kept_mps * dt_s,
                clip_root(&STEP_UP_LIFT_ROOT, end_s),
                clip_length_s(&STEP_UP_FORWARD_ROOT),
            ),
            Climb::Mantle { forward, lift } => {
                let kept_mps = if step_up.at_s + dt_s / 2.0 < MANTLE_KEPT_S {
                    step_up.kept_mps
                } else {
                    0.0
                };
                (
                    clip_root(forward, step_up.at_s)
                        - clip_root(forward, (step_up.at_s - dt_s).max(0.0))
                        + kept_mps * dt_s,
                    clip_root(lift, step_up.at_s),
                    clip_length_s(forward),
                )
            }
            Climb::Vault { xy_s, z_s, reach_m } => {
                let along = |at_s: f32| (at_s / xy_s).min(1.0);
                (
                    reach_m * (along(end_s) - along(step_up.at_s)),
                    (end_s / z_s).min(1.0),
                    xy_s.max(z_s),
                )
            }
        };
        let start = self.position;
        let mut next = Position {
            x: start.x + step_up.direction[0] * distance,
            y: start.y + step_up.direction[1] * distance,
            z: step_up.from_m + step_up.rise_m * lift,
        };
        self.heading = step_up.direction;
        self.speed_mps = distance / dt_s;
        let over = end_s + dt_s / 2.0 >= length_s;
        let kept_mps = match step_up.climb {
            Climb::StepUp => (step_up.kept_mps - STEP_UP_KEPT_DECEL_MPS2 * dt_s).max(0.0),
            Climb::Mantle { .. } | Climb::Vault { .. } => step_up.kept_mps,
        };
        self.step_up = (!over).then_some(StepUp {
            kept_mps,
            at_s: end_s,
            ..step_up
        });
        let vaults = matches!(step_up.climb, Climb::Vault { .. });
        if over
            && !vaults
            && let Some(floor) = ground.floor_at(next.x, next.y, next.z)
        {
            next.z = floor;
        }
        self.position = next;
        if over && vaults {
            self.settle_after_climb(ground);
        }
        [next.x - start.x, next.y - start.y]
    }

    /// Starts a jump on a new press of the jump key while it stands on a floor, unless
    /// `blocked` (wading, swimming or in a dodge) or `JumpDelayTimer` is still active after a
    /// landing ([`JUMP_DELAY_S`]).
    fn start_jump(&mut self, held: bool, blocked: bool) {
        let starts = self.jump_starts(held, blocked);
        self.jump_held = held;
        if starts {
            let standing = self.speed_mps == 0.0;
            self.moving_jump = !standing;
            self.jump_speed_mps = self.speed_mps;
            self.launch = self.jump_pad;
            self.vertical = Vertical::WindUp {
                left: if standing {
                    STANDING_JUMP_WIND_UP
                } else {
                    MOVING_JUMP_WIND_UP
                },
                standing,
            };
        }
    }

    /// Whether the jump key held `held` starts a jump now ([`Self::start_jump`]): a new press,
    /// on a floor, not `blocked`, past the landing's [`JUMP_DELAY_S`].
    fn jump_starts(&self, held: bool, blocked: bool) -> bool {
        held && !self.jump_held
            && self.vertical == Vertical::Grounded
            && !blocked
            && self.jump_delay_s <= 0.0
    }

    /// A walk to `next` on the floor (the floor of `ground`, or the water at `swim` where that is
    /// higher): along a floor within a step, the distance is along its slope; a floor further
    /// down starts a fall; with no floor known (no height data) it keeps its height. A floor more
    /// than [`STEP_UP_M`] up at the end of a walkable slope is the slope's
    /// ([`climbs_walkable_slope`]: a fast motion up a ramp or stairs). Any other floor more
    /// than [`STEP_UP_M`] up is the automatic step-up's, up to [`AUTO_STEP_UP_M`], only when the
    /// body `climbs` (a move key or the stick moves it toward where it faces: a forward key with
    /// its weapon drawn, any move without) and the step-up takes it (the capsule's slide passed
    /// the step's face, `stepped`, or [`auto_step_up_holds`]: its high cast is free and the top
    /// holds the body). Any other such floor is an obstacle the body stays out of
    /// ([`stay_out_of_rise`]): a structure's face stopped the capsule at it already
    /// ([`slide_along_solids`]). Observed (live 2026-12-03 17:33:04 UTC, a loot crate, a war hammer
    /// drawn, sim player records 8749 and 8785): sliding to a stop with no key and strafing with a
    /// side key alone, the client stayed on the ground beside the crate, 0.50 m below its top,
    /// where ours stepped onto it; the client then stood 0.5 to 0.7 m below the server body, and
    /// its gather of the crate was cancelled again and again. With the forward key it did not
    /// climb the crate either (client trace `ownaction-body-20261203b`: lines 8743 to 8754 stood
    /// against the face; the rise of lines 8786 to 8791 was the server's pull, its correction
    /// 0.46 to 0.17 m up, not a climb of the client's own).
    ///
    /// On the terrain the slope is the floor's rise in the record (module comment). A structure's
    /// physics mesh is no smooth slope (a rock pile's triangles rise and fall by up to a step from
    /// one record to the next), so its slope is the rise across the body's capsule
    /// ([`PLAYER_RADIUS_M`] ahead and behind), and a climb and a descent both shorten the step.
    /// Own rule, measured with the body led by the server (fresh 1 s windows from retail's own
    /// place, 2026-12-01, `server-led-2026-12-01/walk`): with only the climb shortened the body
    /// went a median 0.55 m farther than retail in the open world walks down a 24° grade and
    /// 0.39 m at 18°; with the descent too 0.08 and 0.01 m, and the tutorial walks past 0.5 m
    /// from retail fell from 29 % to 21 %. The terrain keeps the rise in the record: its square
    /// of the slope's cosine left the uphill walks 0.09 to 0.21 m short (a median), where the
    /// cosine leaves them 0.02 to 0.04 m long. (With the camera leading the body, before
    /// 2026-12-01: the climb across the capsule 0.226 m from retail's own place in the
    /// tutorial, a climb or descent 0.026 m worse; level-collision note 2026-09-20.)
    /// One record on the ground ([`Self::walk_floor`]); a step that ends under a solid lower
    /// than the body stops short of it ([`keep_head_room`]). The capsule slid along the solids
    /// it met before ([`slide_along_solids`]).
    fn walk(
        &mut self,
        next: &mut Position,
        distance: f32,
        ground: &(impl Ground + ?Sized),
        swim_climbs: (f32, (bool, bool)),
    ) {
        let (start, vertical) = (self.position, self.vertical);
        self.walk_floor(next, distance, ground, swim_climbs);
        let kept = keep_head_room(ground, start, *next, self.capsule_shape());
        if kept != *next {
            *next = kept;
            self.vertical = vertical;
        }
    }

    /// The capsule shape of the body now: the mount's, else its posture's.
    pub const fn capsule_shape(&self) -> CapsuleShape {
        match (self.mount, self.posture) {
            (Some(_), _) => CapsuleShape::Mount,
            (None, Posture::Stand) => CapsuleShape::Default,
            (None, Posture::Crouch) => CapsuleShape::Crouch,
            (None, Posture::Prone) => CapsuleShape::Prone,
        }
    }

    fn walk_floor(
        &mut self,
        next: &mut Position,
        distance: f32,
        ground: &(impl Ground + ?Sized),
        (swim, (climbs, stepped)): (f32, (bool, bool)),
    ) {
        let start = self.position;
        let floor_at = |at: &Position| {
            ground
                .floor_at(at.x, at.y, at.z)
                .map(|floor| floor.max(swim))
        };
        let Some(floor) = floor_at(next) else {
            return;
        };
        let rise = floor - next.z;
        let within_plain_step =
            |at: &Position| floor_at(at).is_none_or(|floor| floor - start.z <= STEP_UP_M);
        let steps_up = rise <= STEP_UP_M
            || climbs_walkable_slope(start, *next, floor_at)
            || (climbs
                && rise <= AUTO_STEP_UP_M
                && (stepped || {
                    let edge = edge_between(start, *next, |at| !within_plain_step(at));
                    let top_m = floor_at(&edge).unwrap_or(floor);
                    auto_step_up_holds(ground, start, self.heading, edge, top_m)
                }));
        if !steps_up {
            *next = stay_out_of_rise(ground, start, *next, floor);
            return;
        }
        if -rise > STEP_DOWN_M {
            self.vertical = Vertical::Falling(0.0);
            return;
        }
        let on_terrain = ground
            .height_at(next.x, next.y)
            .is_some_and(|terrain| (terrain - floor).abs() <= f32::EPSILON);
        let floor_along = |offset: f32| {
            ground
                .floor_at(
                    next.x + self.heading[0] * offset,
                    next.y + self.heading[1] * offset,
                    floor,
                )
                .map(|floor| floor.max(swim))
        };
        // An edge ahead (a floor further down than the steepest walkable slope gives across
        // the capsule's radius) is no descent: the body walks to it and falls.
        let edge_drop_m = PLAYER_RADIUS_M * MAX_WALKABLE_SLOPE_DEG.to_radians().tan();
        let across = floor_along(PLAYER_RADIUS_M)
            .filter(|ahead| floor - ahead <= edge_drop_m)
            .zip(floor_along(-PLAYER_RADIUS_M))
            .map(|(ahead, behind)| (ahead - behind) / (2.0 * PLAYER_RADIUS_M) * distance);
        let slope_rise = if on_terrain { Some(rise) } else { across };
        if let Some(rise) = slope_rise.filter(|_| distance > 0.0) {
            let along = distance / distance.hypot(rise);
            next.x = start.x + (next.x - start.x) * along;
            next.y = start.y + (next.y - start.y) * along;
        }
        next.z = floor_at(next).unwrap_or(floor);
    }

    /// One record in the air: up by `rise`, pulled down by `pull` (its rising pull to the top,
    /// when the top comes in the record, and its falling pull after it), and onto the floor of
    /// `ground` when it reaches it. Where no floor is known at all (no height data), it stays at
    /// its height: nothing says it may fall. Gives the rise after the record, or `None` when it
    /// landed. A floor counts only up to [`STEP_UP_M`] over the feet (the higher of the feet
    /// before and after the record): a top higher than that is the side of an obstacle, not a
    /// floor the body reaches. Observed (patched client trace, live 2026-12-09 02:13 UTC, a
    /// ledge jump in a town): the server body rose 1.0 m and 1.2 m onto a stone top in two
    /// records while the client stayed 0.6 m lower, and the corrections put the client's body
    /// into the stone; the structures' floor search looks [`FLOOR_SEARCH_ABOVE_M`] over the
    /// feet it is given.
    fn fly(
        &self,
        next: &mut Position,
        rise: f32,
        pull: AirPull,
        dt_s: f32,
        ground: &(impl Ground + ?Sized),
    ) -> Option<f32> {
        let rising_s = if rise > 0.0 {
            (rise / pull.rising_mps2).min(dt_s)
        } else {
            0.0
        };
        let falling_s = dt_s - rising_s;
        let rise_at_top = rise - pull.rising_mps2 * rising_s;
        next.z += rise * rising_s - pull.rising_mps2 * rising_s * rising_s / 2.0
            + rise_at_top * falling_s
            - pull.falling_mps2 * falling_s * falling_s / 2.0;
        let feet_m = self.position.z.max(next.z);
        match ground.floor_at(next.x, next.y, feet_m + STEP_UP_M - FLOOR_SEARCH_ABOVE_M) {
            Some(floor) if next.z <= floor => {
                next.z = floor;
                None
            }
            Some(_) => Some(rise_at_top - pull.falling_mps2 * falling_s),
            None => {
                next.z = self.position.z;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::BlockAhead;

    /// One input record at 30 Hz.
    const DT: f32 = 1.0 / 30.0;
    const SEA: f32 = -100.0;
    const CLOSE: f32 = 1e-4;
    /// `ConfigMountRiding_0` (`javelindata_mount_movement`), each surface: `TurnRateMinSpeed`,
    /// `TurnRateMidSpeed` and `TurnRateMaxSpeed` (the same with a game pad), and the rates at
    /// them with keys and with a game pad, and `WalkTurnRate`.
    const RIDING_TURN_SPEEDS_MPS: [f32; 3] = [0.0, 5.0, 15.0];
    const RIDING_TURN_RATES: [f32; 3] = [0.11, 0.1, 0.09];
    const RIDING_TURN_RATES_GAMEPAD: [f32; 3] = [0.09, 0.08, 0.065];
    const RIDING_WALK_TURN_RATE: f32 = 0.1;

    /// Flat ground at height 0.
    struct Flat;

    impl Ground for Flat {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(0.0)
        }
    }

    /// Ground that rises 1 m per metre east.
    struct Ramp;

    impl Ground for Ramp {
        fn height_at(&self, x: f32, _: f32) -> Option<f32> {
            Some(x)
        }
    }

    fn origin() -> Position {
        Position {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        }
    }

    fn input(forward: i8, right: i8) -> CharacterInput {
        CharacterInput {
            intent: Intent {
                forward,
                right,
                ..Intent::default()
            },
            yaw: 0.0,
            dt_s: DT,
        }
    }

    /// The root of the `Sprint_LeftToRight_180` clip along its x axis to the record after it
    /// turns the new way, m (the content table's untagged `fragment_roots` row, 1/30 s apart).
    const TURN_CLIP_ROOT_X_M: [f32; 12] = [
        0.0, -0.239, -0.458, -0.639, -0.764, -0.844, -0.905, -0.947, -0.976, -0.993, -0.991, -0.937,
    ];

    /// The slide of the turn clip [`TURN_CLIP_ROOT_X_M`].
    fn turn_clip_root() -> Sprint180Root {
        let motion = nw_content::player_attacks::AttackMotion {
            step_ms: DT * MS_PER_SECOND,
            offsets: TURN_CLIP_ROOT_X_M.iter().map(|&x| [x, 0.0]).collect(),
            inherit_velocity: true,
            inherit_max_mps: None,
            decel_mps2: [0.0; 2],
        };
        Sprint180Root::of(&motion).expect("the clip slides one way, then the other")
    }

    /// A body at [`origin`] with the turn clip [`turn_clip_root`].
    fn side_sprinter() -> Character {
        let mut character = Character::new(origin());
        character.set_sprint_180_root(Some(turn_clip_root()));
        character
    }

    fn run(character: &mut Character, records: usize, forward: i8, right: i8) {
        for _ in 0..records {
            character.step(input(forward, right), &Flat, SEA);
        }
    }

    /// Flat ground at 0 m whose round bottom's rest, for the player's capsule and a plain
    /// step's rise, stands [`RoundRest::LIFT_M`] higher.
    struct RoundRest;

    impl RoundRest {
        const LIFT_M: f32 = 0.05;

        fn rest(radius_m: f32, rise_m: f32) -> f32 {
            if (radius_m - PLAYER_RADIUS_M).abs() <= f32::EPSILON
                && (rise_m - STEP_UP_M).abs() <= f32::EPSILON
            {
                Self::LIFT_M
            } else {
                0.0
            }
        }
    }

    impl Ground for RoundRest {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(0.0)
        }

        fn round_floor_at(
            &self,
            _: f32,
            _: f32,
            _: f32,
            radius_m: f32,
            rise_m: f32,
        ) -> Option<f32> {
            Some(Self::rest(radius_m, rise_m))
        }

        fn round_height_at(&self, _: f32, _: f32, radius_m: f32) -> Option<f32> {
            Some(Self::rest(radius_m, STEP_UP_M))
        }
    }

    /// The body stands where its capsule's round bottom rests, not on the floor under its
    /// centre (recheck 2026-12-11, `crate::round_bottom`).
    #[test]
    fn a_walking_body_stands_where_its_round_bottom_rests() {
        const RECORDS: usize = 10;
        let mut character = Character::new(origin());
        for _ in 0..RECORDS {
            character.step(input(1, 0), &RoundRest, SEA);
        }
        let at = character.position();
        assert!(at.y > 0.0, "it walked: {at:?}");
        assert!((at.z - RoundRest::LIFT_M).abs() < CLOSE, "{at:?}");
    }

    /// Flat ground at 0 m, and north of [`Overhang::EDGE_Y`] a slab of rock whose underside
    /// stands [`Overhang::UNDERSIDE_M`] over the ground: too low for the body, with no face at
    /// the feet that the walls see. Live 2026-12-10 02:52:38 UTC (sim records 5834 to 5852 at
    /// 9585.4 2559.4): a body walked off a low rock into a gap, fell, and went on under the
    /// overhang of a higher rock 0.5 to 0.8 m over its feet; it stood there in the hill.
    struct Overhang;

    impl Overhang {
        const EDGE_Y: f32 = 1.0;
        const UNDERSIDE_M: f32 = 0.8;
        const TOP_M: f32 = 2.0;
    }

    impl Ground for Overhang {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(0.0)
        }

        fn first_solid(&self, from: Position, to: Position) -> Option<(Position, Option<u64>)> {
            let (low, high) = (from.z.min(to.z), from.z.max(to.z));
            (from.y.max(to.y) > Self::EDGE_Y && low < Self::TOP_M && high > Self::UNDERSIDE_M)
                .then_some((
                    Position {
                        z: low.max(Self::UNDERSIDE_M),
                        ..to
                    },
                    None,
                ))
        }
    }

    #[test]
    fn a_body_does_not_walk_or_fall_under_a_rock_too_low_for_it() {
        for start_z in [0.0, Overhang::UNDERSIDE_M / 2.0] {
            // From the ground, and falling from a rock top beside the slab.
            let mut character = Character::new(Position {
                z: start_z,
                ..origin()
            });
            for _ in 0..30 {
                character.step(input(1, 0), &Overhang, SEA);
            }
            let at = character.position();
            assert!(at.y <= Overhang::EDGE_Y, "start {start_z}: {at:?}");
        }
    }

    /// Flat ground at 0 m, and north of [`Boulder::EDGE_Y`] a rock from the ground to
    /// [`Boulder::LOW_TOP_M`], and north of [`Boulder::HIGH_Y`] to [`Boulder::HIGH_TOP_M`]: too
    /// high to step onto, with no face that the walls see (a rounded rock's gentle top).
    struct Boulder;

    impl Boulder {
        const EDGE_Y: f32 = 1.0;
        const HIGH_Y: f32 = 3.0;
        const LOW_TOP_M: f32 = 1.0;
        const HIGH_TOP_M: f32 = 1.2;

        fn top(y: f32) -> Option<f32> {
            if y > Self::HIGH_Y {
                Some(Self::HIGH_TOP_M)
            } else if y > Self::EDGE_Y {
                Some(Self::LOW_TOP_M)
            } else {
                None
            }
        }
    }

    impl Ground for Boulder {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(0.0)
        }

        fn floor_at(&self, _: f32, y: f32, _: f32) -> Option<f32> {
            Some(Self::top(y).unwrap_or(0.0))
        }

        fn first_solid(&self, from: Position, to: Position) -> Option<(Position, Option<u64>)> {
            let low = from.z.min(to.z);
            Self::top(from.y.min(to.y))
                .filter(|top| low < *top)
                .map(|_| (Position { z: low, ..to }, None))
        }
    }

    /// Live 2026-12-11 (an unstuck into rocks): the client's body set down in a rock left it, so
    /// the server's is not held there; live 2026-12-12 (a mountain climb): ours walked from the
    /// edge of a rock 1.3 m deep into it, under its rising top. A body in a rock goes no deeper,
    /// and a body outside does not walk in.
    #[test]
    fn a_body_in_a_rock_walks_out_but_not_deeper_and_one_outside_stays_out() {
        const IN_ROCK_Y: f32 = 2.0;
        let walk = |start_y: f32, forward: i8| {
            let mut character = Character::new(Position {
                y: start_y,
                ..origin()
            });
            for _ in 0..30 {
                character.step(input(forward, 0), &Boulder, SEA);
            }
            character.position()
        };
        let out = walk(IN_ROCK_Y, -1);
        assert!(out.y < Boulder::EDGE_Y && out.z.abs() < CLOSE, "{out:?}");
        let deeper = walk(IN_ROCK_Y, 1);
        assert!(
            deeper.y > IN_ROCK_Y && deeper.y <= Boulder::HIGH_Y,
            "{deeper:?}"
        );
        let outside = walk(0.0, 1);
        assert!(outside.y <= Boulder::EDGE_Y, "{outside:?}");
    }

    /// Flat ground at 0 m, and north of [`Table::EDGE_Y`] a table: a solid from
    /// [`Table::UNDER_M`] to [`Table::TOP_M`] over the ground, open under it and too high to
    /// step onto.
    struct Table;

    impl Table {
        const EDGE_Y: f32 = 1.0;
        const UNDER_M: f32 = 0.67;
        const TOP_M: f32 = 1.14;

        fn ground() -> crate::LevelGround<crate::test_support::FlatGround> {
            blocks(&[Block {
                face: [0.0, Self::EDGE_Y],
                turn: 0.0,
                half_width_m: WALL_HALF_WIDTH_M,
                half_depth_m: WALL_HALF_DEPTH_M,
                bottom_m: Self::UNDER_M,
                top_m: Self::TOP_M,
            }])
        }
    }

    /// Live 2026-12-12 (sim records 21024 to 21035): strafing at a table's edge, the client
    /// stopped short of it and slid along it, while ours walked on under its edge until the
    /// standing shape no longer fitted. A body slides along a solid its capsule meets.
    #[test]
    fn a_body_slides_along_a_table_edge_its_capsule_meets_and_keeps_its_fit() {
        const NORTH_EAST: f32 = -std::f32::consts::FRAC_PI_4;
        let table = Table::ground();
        let mut character = Character::new(origin());
        for _ in 0..30 {
            character.step(
                CharacterInput {
                    yaw: NORTH_EAST,
                    ..input(1, 0)
                },
                &table,
                SEA,
            );
            assert!(
                capsule_fits(&table, character.position(), CapsuleShape::Default),
                "{:?}",
                character.position()
            );
        }
        let at = character.position();
        assert!(at.x > 1.0 && at.y <= Table::EDGE_Y, "slid along: {at:?}");
    }

    #[test]
    fn the_keys_move_it_along_the_camera_yaw_at_the_action_list_speeds() {
        // A second of each key: the speed reaches its top within 0.28 s.
        let cases = [
            (1, 0, [0.0, 1.0], SPRINT_SPEED_MPS),
            (-1, 0, [0.0, -1.0], BACK_SPEED_MPS),
            (0, 1, [1.0, 0.0], SPRINT_SPEED_MPS),
            (0, -1, [-1.0, 0.0], SPRINT_SPEED_MPS),
        ];
        for (forward, right, direction, speed) in cases {
            let mut character = Character::new(origin());
            run(&mut character, 30, forward, right);
            let velocity = character.velocity();
            assert!(
                (velocity[0] - direction[0] * speed).abs() < CLOSE,
                "{velocity:?}"
            );
            assert!(
                (velocity[1] - direction[1] * speed).abs() < CLOSE,
                "{velocity:?}"
            );
        }
        // West of north at yaw 90°: forward is -x.
        let mut west = Character::new(origin());
        for _ in 0..30 {
            west.step(
                CharacterInput {
                    yaw: std::f32::consts::FRAC_PI_2,
                    ..input(1, 0)
                },
                &Flat,
                SEA,
            );
        }
        assert!(west.position().x < -4.0 && west.position().y.abs() < CLOSE);
    }

    /// A second of the left stick at `stick`; gives the velocity.
    fn run_stick(stick: Option<[f32; 2]>) -> [f32; 2] {
        let mut character = Character::new(origin());
        for _ in 0..30 {
            character.step(
                CharacterInput {
                    intent: Intent::default().with_stick(stick),
                    yaw: 0.0,
                    dt_s: DT,
                },
                &Flat,
                SEA,
            );
        }
        character.velocity()
    }

    #[test]
    fn a_full_stick_moves_it_along_the_camera_yaw_as_the_keys_do() {
        let [x, y] = run_stick(Some([0.0, 1.0]));
        assert!(
            x.abs() < CLOSE && (y - SPRINT_SPEED_MPS).abs() < CLOSE,
            "{x} {y}"
        );
        let [x, y] = run_stick(Some([1.0, 0.0]));
        assert!(
            (x - SPRINT_SPEED_MPS).abs() < CLOSE && y.abs() < CLOSE,
            "{x} {y}"
        );
        // Half right, half forward: the stick's own angle, not a key diagonal.
        let [x, y] = run_stick(Some([0.5, 0.866]));
        assert!((y / x - 0.866 / 0.5).abs() < 1e-3, "{x} {y}");
    }

    #[test]
    fn a_small_tilt_goes_slower_and_a_stick_at_rest_stays() {
        let slow = run_stick(Some([0.0, STICK_SLOW_TILT]));
        assert!(
            (slow[1] - STICK_STAND_MIN_SPEED_MPS).abs() < CLOSE,
            "{slow:?}"
        );
        let middle = run_stick(Some([0.0, 0.5]));
        let halfway =
            STICK_STAND_MIN_SPEED_MPS + (SPRINT_SPEED_MPS - STICK_STAND_MIN_SPEED_MPS) * 0.5;
        assert!((middle[1] - halfway).abs() < 1e-3, "{middle:?}");
        assert_eq!(run_stick(None), [0.0, 0.0]);
    }

    #[test]
    fn a_tilted_stick_stands_in_for_the_direction_keys() {
        let back = Intent::default().with_stick(Some([0.1, -0.9]));
        assert_eq!((back.forward, back.right), (-1, 0));
        let diagonal = Intent::default().with_stick(Some([0.7, 0.7]));
        assert_eq!((diagonal.forward, diagonal.right), (1, 1));
        assert!(Intent::default().with_stick(None).stick.is_none());
    }

    #[test]
    fn a_pad_move_runs_where_its_stick_points_and_a_block_strafes() {
        const CAMERA_YAW: f32 = 0.5;
        const CLOSE: f32 = 1e-5;
        let pad = |stick| Intent::default().with_stick(Some(stick));
        let (right, yaw) = pad([1.0, 0.0]).toward_stick(CAMERA_YAW);
        assert_eq!((right.forward, right.right), (1, 0));
        assert!(
            (yaw - (CAMERA_YAW - std::f32::consts::FRAC_PI_2)).abs() < CLOSE,
            "{yaw}"
        );
        let (back, yaw) = pad([0.0, -0.5]).toward_stick(CAMERA_YAW);
        assert_eq!(back.stick, Some([0.0, 0.5]), "the tilt stays");
        assert!(
            (yaw - (CAMERA_YAW - std::f32::consts::PI)).abs() < CLOSE,
            "{yaw}"
        );
        let blocking = Intent {
            block: true,
            ..pad([0.0, -1.0])
        };
        assert_eq!(blocking.toward_stick(CAMERA_YAW), (blocking, CAMERA_YAW));
        let keys = Intent::of_keys(false, true, false, false);
        assert_eq!(keys.toward_stick(CAMERA_YAW), (keys, CAMERA_YAW));
    }

    #[test]
    fn a_diagonal_turns_at_once_and_keeps_the_speed() {
        // Live 2026-12-05 (`live-20261205b` c=378..388, `live-20261205c` c=356..357, c=930,
        // c=1081..1085): non-reversal keyboard direction changes step the 2D velocity vector at
        // 42 m/s² toward the new 45° target, reaching 45° at full sprint speed in 3 ticks.
        let mut character = Character::new(origin());
        run(&mut character, 30, 1, 0);
        character.step(input(1, 1), &Flat, SEA);
        let [x1, y1] = character.velocity();
        assert!(x1 > 1.0 && y1 > 4.5, "2D turn tick 1: {x1} {y1}");
        run(&mut character, 3, 1, 1);
        let [x, y] = character.velocity();
        assert!((x - y).abs() < CLOSE, "45°: {x} {y}");
        assert!((x.hypot(y) - SPRINT_SPEED_MPS).abs() < CLOSE);
    }

    #[test]
    fn the_speed_ramps_up_and_down_at_twenty() {
        let mut character = Character::new(origin());
        character.step(input(1, 0), &Flat, SEA);
        assert!((character.velocity()[1] - ACCELERATION_MPS2 * DT).abs() < CLOSE);
        run(&mut character, 30, 1, 0);
        character.step(input(0, 0), &Flat, SEA);
        assert!(
            (character.velocity()[1] - (SPRINT_SPEED_MPS - DECELERATION_MPS2 * DT)).abs() < CLOSE
        );
        run(&mut character, 30, 0, 0);
        assert!(character.is_resting());
    }

    #[test]
    fn the_walk_toggle_switches_to_the_run_speed_in_every_direction() {
        let mut character = Character::new(origin());
        character.step(
            CharacterInput {
                intent: Intent {
                    forward: 1,
                    walk_toggle: true,
                    ..Intent::default()
                },
                ..input(1, 0)
            },
            &Flat,
            SEA,
        );
        run(&mut character, 30, 1, 0);
        assert!((character.velocity()[1] - RUN_SPEED_MPS).abs() < CLOSE);
        run(&mut character, 30, -1, 0);
        assert!((character.velocity()[1] + RUN_SPEED_MPS).abs() < CLOSE);
    }

    #[test]
    fn on_a_slope_the_speed_is_along_the_ground() {
        let mut character = Character::new(origin());
        // East up a 45° ramp.
        for _ in 0..60 {
            character.step(input(0, 1), &Ramp, SEA);
        }
        let before = character.position();
        character.step(input(0, 1), &Ramp, SEA);
        let after = character.position();
        let along = (after.x - before.x).hypot(after.z - before.z);
        assert!((along - SPRINT_SPEED_MPS * DT).abs() < 1e-3, "{along}");
        assert!((after.z - after.x).abs() < CLOSE, "on the ramp");
    }

    #[test]
    fn on_a_structure_a_climb_and_a_descent_are_along_it() {
        /// A 45° rock ramp up to the east, 50 m over the terrain.
        struct RockRamp;
        impl Ground for RockRamp {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(-50.0)
            }
            fn floor_at(&self, x: f32, _: f32, z: f32) -> Option<f32> {
                Some(if x <= z + 1.0 { x } else { -50.0 })
            }
        }
        let step = |character: &mut Character, right: i8| {
            let before = character.position();
            character.step(input(0, right), &RockRamp, SEA);
            (character.position().x - before.x).abs()
        };
        let mut character = Character::new(origin());
        for _ in 0..60 {
            step(&mut character, 1);
        }
        let climb = step(&mut character, 1);
        assert!(
            (climb - SPRINT_SPEED_MPS * DT / 2.0_f32.sqrt()).abs() < 1e-3,
            "{climb}"
        );
        for _ in 0..60 {
            step(&mut character, -1);
        }
        let descent = step(&mut character, -1);
        assert!(
            (descent - SPRINT_SPEED_MPS * DT / 2.0_f32.sqrt()).abs() < 1e-3,
            "{descent}"
        );
        assert!(
            (character.position().z - character.position().x).abs() < CLOSE,
            "on the ramp"
        );
    }

    /// A fast motion up a walkable ramp of a structure climbs it in one record, and the same
    /// motion at a box as high stays out of it. The stairs at 6835.8 2302.2 rise 0.8 m per metre;
    /// a charged heavy's lunge moved the body 0.55 m in a record (VM sim log 2026-12-10, records
    /// 5651 to 5653): 0.44 m up the ramp, more than a plain step over the feet.
    #[test]
    fn a_lunge_climbs_a_walkable_ramp_and_not_a_box_as_high() {
        /// Rise per metre of the stairs' collision.
        const GRADE: f32 = 0.8;
        /// The lunge's step in one record, m.
        const LUNGE_M: f32 = 0.55;
        /// The ramp and the box start at the body's feet and rise to the east of it.
        const FOOT_X: f32 = 0.0;
        /// A structure's ramp up to the east from [`FOOT_X`], over flat terrain at 0.
        struct StairRamp;
        impl Ground for StairRamp {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(0.0)
            }
            fn floor_at(&self, x: f32, _: f32, z: f32) -> Option<f32> {
                let top = (x - FOOT_X).max(0.0) * GRADE;
                Some(if top <= z + FLOOR_SEARCH_ABOVE_M {
                    top
                } else {
                    0.0
                })
            }
        }
        /// A box east of [`FOOT_X`] whose top is as high as the ramp at the lunge's end.
        struct HighBox;
        impl Ground for HighBox {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(0.0)
            }
            fn floor_at(&self, x: f32, _: f32, z: f32) -> Option<f32> {
                let top = (LUNGE_M - FOOT_X) * GRADE;
                Some(if x > FOOT_X && top <= z + FLOOR_SEARCH_ABOVE_M {
                    top
                } else {
                    0.0
                })
            }
        }
        let lunge = |ground: &dyn Ground| {
            let mut character = Character::new(origin());
            let mut next = Position {
                x: LUNGE_M,
                ..origin()
            };
            character.walk(&mut next, LUNGE_M, ground, (SEA, (false, false)));
            next
        };
        let on_ramp = lunge(&StairRamp);
        assert!(on_ramp.x > FOOT_X, "the body moves up: {on_ramp:?}");
        assert!(
            (on_ramp.z - (on_ramp.x - FOOT_X) * GRADE).abs() < CLOSE,
            "on the ramp: {on_ramp:?}"
        );
        let at_box = lunge(&HighBox);
        assert!(at_box.z.abs() < CLOSE, "not on the box: {at_box:?}");
    }

    /// A body in the air over a stone top lands on it only when its feet come near the top:
    /// a top more than a step over the feet is the stone's side (live 2026-12-09, a ledge jump
    /// put the server body 1.2 m up onto a top in one record, and the client into the stone).
    #[test]
    fn a_body_in_the_air_lands_only_on_a_top_near_its_feet() {
        /// The stone's top, 1.2 m over the ground: within the structures' floor search of a
        /// body on the ground.
        const TOP_M: f32 = 1.2;
        /// The stone stands east of this line.
        const EDGE_X: f32 = 1.0;
        struct Stone;
        impl Ground for Stone {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(0.0)
            }
            fn floor_at(&self, x: f32, _: f32, z: f32) -> Option<f32> {
                Some(if x >= EDGE_X && TOP_M <= z + FLOOR_SEARCH_ABOVE_M {
                    TOP_M
                } else {
                    0.0
                })
            }
        }
        let over_the_stone = |feet_m: f32| {
            let character = Character::new(Position {
                z: feet_m,
                ..origin()
            });
            let mut next = Position {
                x: EDGE_X,
                z: feet_m,
                ..origin()
            };
            let rise = character.fly(
                &mut next,
                JUMP_SPEED_MPS,
                AirPull::even(GRAVITY_MPS2),
                DT,
                &Stone,
            );
            (rise, next.z)
        };
        let (rise, z) = over_the_stone(0.0);
        assert!(rise.is_some(), "a body just off the ground flies on");
        assert!(z < TOP_M - STEP_UP_M, "not on the top: {z}");
        let (rise, z) = over_the_stone(1.0);
        assert_eq!((rise, z), (None, TOP_M), "feet near the top land on it");
    }

    /// A body in the air that meets the side of a box lower than the wall test's height
    /// ([`WALL_HEIGHT_M`]) stays out of it under its top: it stops when it jumps straight at it,
    /// and slides along it when it jumps at it at a slant ([`stop_at_side_in_air`]). Live
    /// 2026-12-09 (records 6937 to 6949): ours flew 1.1 m into a box 1.05 m high where the
    /// client slid along its side.
    #[test]
    fn a_body_in_the_air_stays_out_of_a_box_lower_than_a_wall() {
        const TOP_M: f32 = 1.05;
        const FACE_X: f32 = 1.0;
        /// A run start far enough back to reach full speed.
        const START_X: f32 = -8.0;
        /// The jump key goes down this far before the face.
        const JUMP_LEAD_M: f32 = 1.2;
        const RECORDS: usize = 90;
        /// Half the box's width and depth: it runs on past the run's reach.
        const BOX_HALF_M: f32 = 20.0;
        let low_box = blocks(&[Block {
            face: [FACE_X, 0.0],
            turn: -std::f32::consts::FRAC_PI_2,
            half_width_m: BOX_HALF_M,
            half_depth_m: BOX_HALF_M,
            bottom_m: 0.0,
            top_m: TOP_M,
        }]);
        for (forward, slides) in [(0, false), (1, true)] {
            let mut character = Character::new(Position {
                x: START_X,
                ..origin()
            });
            let mut met_in_air = false;
            let mut jumped = false;
            for _ in 0..RECORDS {
                let mut jump = input(forward, 1);
                let before = character.position();
                jump.intent.jump = !jumped && before.x >= FACE_X - JUMP_LEAD_M;
                jumped |= jump.intent.jump;
                character.step(jump, &low_box, SEA);
                let at = character.position();
                if at.z < TOP_M - STEP_UP_M {
                    assert!(at.x < FACE_X, "forward {forward}: in the box at {at:?}");
                }
                if character.is_lifted() && at.x > FACE_X - PLAYER_RADIUS_M {
                    met_in_air = true;
                    if slides {
                        assert!(at.y > before.y, "slides along the side: {at:?}");
                    }
                }
            }
            assert!(met_in_air, "forward {forward}: the jump met the box");
        }
    }

    #[test]
    fn a_standing_jump_waits_three_records_then_rises_and_lands() {
        let mut character = Character::new(origin());
        let jump = CharacterInput {
            intent: Intent {
                jump: true,
                ..Intent::default()
            },
            ..input(0, 0)
        };
        for _ in 0..STANDING_JUMP_WIND_UP {
            assert!(!character.is_lifted(), "the wind-up is on the floor");
            character.step(jump, &Flat, SEA);
            assert!(character.position().z.abs() < CLOSE, "wind-up");
        }
        let mut peak: f32 = 0.0;
        let mut lifted = 0;
        for _ in 0..40 {
            character.step(jump, &Flat, SEA);
            peak = peak.max(character.position().z);
            lifted += usize::from(character.is_lifted());
        }
        assert!(lifted > 0, "lifted after the wind-up");
        assert!(!character.is_lifted(), "on the floor again");
        // The retail standing jump peaked at 1.01 m.
        assert!((peak - 1.0).abs() < 0.05, "{peak}");
        assert!(
            character.is_resting(),
            "landed, and holding the key does not jump again"
        );
    }

    #[test]
    fn a_floor_far_below_is_a_fall_and_one_far_above_is_not_climbed() {
        struct Cliff;
        impl Ground for Cliff {
            fn height_at(&self, x: f32, _: f32) -> Option<f32> {
                Some(if x < 0.1 { 0.0 } else { -10.0 })
            }
        }
        let mut character = Character::new(origin());
        run(&mut character, 1, 0, 1);
        for _ in 0..30 {
            character.step(input(0, 1), &Cliff, SEA);
        }
        assert!(
            character.position().z < 0.0 && character.position().z > -10.0,
            "falling"
        );
        for _ in 0..60 {
            character.step(input(0, 0), &Cliff, SEA);
        }
        assert!((character.position().z + 10.0).abs() < CLOSE, "landed");
        struct Wall;
        impl Ground for Wall {
            fn height_at(&self, x: f32, _: f32) -> Option<f32> {
                Some(if x < 0.1 { 0.0 } else { 3.0 })
            }
        }
        let mut walker = Character::new(origin());
        for _ in 0..30 {
            walker.step(input(0, 1), &Wall, SEA);
        }
        assert!(walker.position().z.abs() < CLOSE, "keeps its height");
        assert!(
            walker.position().x < 0.1,
            "stops at the wall, not inside it: {:?}",
            walker.position()
        );
    }

    #[test]
    fn in_deep_water_it_swims_below_the_sea() {
        const TUTORIAL_SEA: f32 = 20.0;
        struct SeaBed;
        impl Ground for SeaBed {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(5.0)
            }
        }
        let mut character = Character::new(Position {
            x: 0.0,
            y: 0.0,
            z: TUTORIAL_SEA - SWIM_DEPTH_M,
        });
        run(&mut character, 1, 0, 0);
        for _ in 0..30 {
            character.step(input(1, 0), &SeaBed, TUTORIAL_SEA);
        }
        assert!((character.position().z - (TUTORIAL_SEA - SWIM_DEPTH_M)).abs() < CLOSE);
    }

    fn moving(forward: i8, right: i8, block: bool, dodge: bool) -> CharacterInput {
        CharacterInput {
            intent: Intent {
                block,
                dodge,
                ..input(forward, right).intent
            },
            ..input(forward, right)
        }
    }

    #[test]
    fn blocking_moves_at_the_block_speeds() {
        let mut character = Character::new(origin());
        character.set_blocks_not_aims(true);
        character.step(moving(1, 0, true, false), &Flat, SEA);
        assert!(
            (character.velocity()[1] - BLOCK_ACCELERATION_MPS2 * DT).abs() < CLOSE,
            "the block ramp"
        );
        for _ in 0..30 {
            character.step(moving(1, 0, true, false), &Flat, SEA);
        }
        assert!((character.velocity()[1] - BLOCK_SPEED_MPS).abs() < CLOSE);
        for _ in 0..30 {
            character.step(moving(-1, 0, true, false), &Flat, SEA);
        }
        assert!((character.velocity()[1] + BLOCK_BACK_SPEED_MPS).abs() < CLOSE);
        for _ in 0..30 {
            character.step(moving(0, 1, true, false), &Flat, SEA);
        }
        assert!((character.velocity()[0] - BLOCK_BACK_SPEED_MPS).abs() < CLOSE);
    }

    /// Water 5 m deep everywhere, the sea at the tutorial's 20 m.
    const TUTORIAL_SEA: f32 = 20.0;
    struct SeaBed;
    impl Ground for SeaBed {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(5.0)
        }
    }

    fn swimmer() -> Character {
        let mut character = Character::new(Position {
            x: 0.0,
            y: 0.0,
            z: TUTORIAL_SEA - SWIM_DEPTH_M,
        });
        character.step(input(0, 0), &SeaBed, TUTORIAL_SEA);
        character
    }

    #[test]
    fn a_swimmer_ramps_to_the_swim_speed_and_dashes_on_a_dodge_press() {
        let mut character = swimmer();
        character.step(input(1, 0), &SeaBed, TUTORIAL_SEA);
        assert!((character.velocity()[1] - SWIM_ACCELERATION_MPS2 * DT).abs() < CLOSE);
        for _ in 0..60 {
            character.step(input(1, 0), &SeaBed, TUTORIAL_SEA);
        }
        assert!((character.velocity()[1] - SWIM_SPEED_MPS).abs() < CLOSE);
        character.step(moving(1, 0, false, true), &SeaBed, TUTORIAL_SEA);
        assert!(
            (character.velocity()[1] - SWIM_DASH_SPEED_MPS).abs() < CLOSE,
            "the dash at once"
        );
        let mut records = 1;
        loop {
            character.step(moving(1, 0, false, true), &SeaBed, TUTORIAL_SEA);
            if (character.velocity()[1] - SWIM_DASH_SPEED_MPS).abs() >= CLOSE {
                break;
            }
            records += 1;
        }
        // 37 records of 1/30 s, held to the end.
        assert_eq!(records, 37);
        assert!(
            (character.velocity()[1] - SWIM_SPEED_MPS).abs() < CLOSE,
            "back to the swim speed with the key held"
        );
    }

    fn keyed(forward: i8, right: i8, change: impl Fn(&mut Intent)) -> CharacterInput {
        let mut keys = input(forward, right);
        change(&mut keys.intent);
        keys
    }

    /// The speed along the ground plane, m/s.
    fn speed(character: &Character) -> f32 {
        let [x, y] = character.velocity();
        x.hypot(y)
    }

    /// The runner's roll clip step in one record of 1/30 s, m: 9 m/s, a fast roll's speed
    /// (live 2026-12-05 `live-20261205c` c=564..582: 9.1 m/s).
    const ROLL_STEP_M: f32 = 0.3;
    /// The runner's back roll clip step in one record, m (8.4 m/s, live 2026-12-05
    /// `live-20261205d` c=1448..1465: the first record after the roll went -7.57 m/s, one
    /// `25 m/s²` frame under it).
    const BACK_ROLL_STEP_M: f32 = 0.28;
    /// Records of the runner's roll before its `CanTransition` marker (500 ms).
    const ROLL_RECORDS: usize = 15;
    /// Records after the roll's end until the sprint is back at its speed: from 9 m/s down to
    /// 5.5 m/s at the sprint's 20 m/s², 5.25 records with the end's own.
    const RUN_BACK_RECORDS: usize = 5;

    /// What the runner gives while its roll moves the body `step_m` a record along `local`
    /// (right and forward, a unit vector) in the body's frame, with no facing entry.
    fn rolling(local: [f32; 2], step_m: f32) -> ActionMotion {
        ActionMotion {
            facing: None,
            key_hold_brake_mps2: None,
            ability_keys: None,
            hip_fire_keys: None,
            driven: Some(DrivenStep {
                local_m: [local[0] * step_m, local[1] * step_m],
                back: local[1] < 0.0,
                root_only: false,
                fragment_start_us: 0,
                kept: None,
                turn: None,
            }),
        }
    }

    /// The roll's way forward in the body's frame.
    const FORWARD_ROLL: [f32; 2] = [0.0, 1.0];
    /// The roll's way back in the body's frame.
    const BACK_ROLL: [f32; 2] = [0.0, -1.0];

    /// The runner's roll moves the body by its clip step along the body's facing, and when the
    /// runner gives no clip motion the roll is over and the keys move the body on from the
    /// roll's speed. A body whose runner plays no roll does not dodge
    /// ([`Character::set_action_motion`]).
    #[test]
    fn the_runner_s_roll_moves_the_body_along_its_facing_then_the_run_takes_over() {
        let mut character = Character::new(origin());
        character.set_action_motion(ActionMotion::default());
        run(&mut character, 30, 1, 0);
        let pressed_at = character.position();
        character.set_action_motion(rolling(FORWARD_ROLL, ROLL_STEP_M));
        let dodge = keyed(1, 0, |keys| keys.dodge = true);
        for _ in 0..ROLL_RECORDS {
            character.step(dodge, &Flat, SEA);
            assert!(character.is_dodging());
        }
        #[allow(clippy::cast_precision_loss, reason = "fifteen records")]
        let rolled_m = ROLL_STEP_M * ROLL_RECORDS as f32;
        assert!(
            (character.position().y - pressed_at.y - rolled_m).abs() < CLOSE,
            "{:?}",
            character.position()
        );
        character.set_action_motion(ActionMotion::default());
        character.step(dodge, &Flat, SEA);
        assert!(!character.is_dodging(), "no clip motion: the roll is over");
        for _ in 0..RUN_BACK_RECORDS {
            character.step(dodge, &Flat, SEA);
        }
        assert!(
            (speed(&character) - SPRINT_SPEED_MPS).abs() < CLOSE,
            "the run"
        );
        let mut refused = Character::new(origin());
        refused.set_action_motion(ActionMotion::default());
        refused.step(dodge, &Flat, SEA);
        assert!(!refused.is_dodging(), "the runner played no roll");
    }

    /// The roll's clip moves the body in its own frame: a side clip to its right turns no
    /// facing and moves it right of where it faces.
    #[test]
    fn a_side_roll_moves_the_body_to_the_side_of_its_facing() {
        /// The body faces west.
        const FACING_YAW: f32 = std::f32::consts::FRAC_PI_2;
        let mut character = Character::new(origin());
        character.set_action_motion(rolling([1.0, 0.0], ROLL_STEP_M));
        let mut dodge = keyed(0, 1, |keys| keys.dodge = true);
        dodge.yaw = FACING_YAW;
        character.step(dodge, &Flat, SEA);
        let at = character.position();
        assert!(
            (at.y - ROLL_STEP_M).abs() < CLOSE && at.x.abs() < CLOSE,
            "the right of a body facing west is north: {at:?}"
        );
    }

    /// VM 2026-12-10, records 3928 to 3975 (great sword `Burst`): the client stood through the
    /// ability with the back key held, its body drifting by the clip's root only, while ours went
    /// back at the key speed, 1.38 m away. `Greatsword_Burst` has an `AnimationDrivenMotion`
    /// with no kept velocity and no key motion activity: the clip's root alone moves the body
    /// ([`DrivenStep::root_only`]), for the keys and for a pad's stick alike. Out of such an
    /// action the keys move the body again.
    #[test]
    fn a_root_only_action_moves_the_body_by_its_clip_not_by_the_keys_or_the_stick() {
        /// The clip's root step forward in one record, m.
        const ROOT_STEP_M: f32 = 0.01;
        /// Records of the action.
        const ACTION_RECORDS: usize = 30;
        let root_only = ActionMotion {
            facing: None,
            key_hold_brake_mps2: None,
            ability_keys: None,
            hip_fire_keys: None,
            driven: Some(DrivenStep {
                local_m: [0.0, ROOT_STEP_M],
                back: false,
                root_only: true,
                fragment_start_us: 0,
                kept: None,
                turn: None,
            }),
        };
        let back_key = input(-1, 0);
        let (back_stick, stick_yaw) = Intent::default()
            .with_stick(Some([0.0, -1.0]))
            .toward_stick(0.0);
        let back_stick = CharacterInput {
            intent: back_stick,
            yaw: stick_yaw,
            dt_s: DT,
        };
        for (device, held) in [("keyboard", back_key), ("pad", back_stick)] {
            // The body stands facing north first: no facing entry turns it after.
            let mut character = Character::new(origin());
            character.set_action_motion(ActionMotion::default());
            character.step(input(0, 0), &Flat, SEA);
            character.set_action_motion(root_only);
            for _ in 0..ACTION_RECORDS {
                character.step(held, &Flat, SEA);
            }
            #[allow(clippy::cast_precision_loss, reason = "thirty records")]
            let rooted_m = ROOT_STEP_M * ACTION_RECORDS as f32;
            let at = character.position();
            assert!(
                (at.y - origin().y - rooted_m).abs() < CLOSE && (at.x - origin().x).abs() < CLOSE,
                "{device}: the clip's root, not the back move: {at:?}"
            );
            character.set_action_motion(ActionMotion::default());
            character.step(held, &Flat, SEA);
            character.step(held, &Flat, SEA);
            assert!(
                character.position().y < at.y,
                "{device}: out of the action the back move goes on: {:?}",
                character.position()
            );
        }
    }

    /// `Sprint_180_Turn` from a pad's sprint ([`DrivenStep::turn`]): the clip turns the body
    /// round, and its root slides the body on along its old way at the root's speed, with no
    /// kept sprint speed on top; the stick pulled back does not steer it. Observed (VM
    /// 2026-12-13, a pad player's records 2447 to 2484): ours steered that turn by the stick and
    /// turned the velocity 223 degrees in one record. An on-foot step that keeps velocity with
    /// no clip turn stays with the stick.
    #[test]
    fn a_pad_sprint_turn_turns_the_body_by_its_clip_and_slides_on_its_old_way() {
        /// A second of sprint north first.
        const SPRINT_RECORDS: usize = 30;
        /// When the turn's fragment started, runner clock µs.
        const TURN_START_US: u64 = 1_000_000;
        /// The yaw of `Sprint_180_Turn`'s root per step, degrees (the content table's untagged
        /// `fragment_roots` row, 1/30 s apart); its root forward is
        /// [`TURN_CLIP_ROOT_X_M`] turned round (the same clip's).
        const TURN_CLIP_YAW_DEG: [f32; 12] = [
            0.0, 0.0, 0.0, 0.0, 0.0, -45.0, -90.0, -135.0, -180.0, -180.0, -180.0, -180.0,
        ];
        /// `Sprint_180_Turn`'s kept velocity (`player-cage.json`, default case): up to 6 m/s,
        /// braked at 10 m/s² right and forward; on foot it adds nothing.
        const KEPT: KeptVelocity = KeptVelocity {
            max_mps: 6.0,
            reduce_initial_mps: 0.0,
            decel_mps2: [10.0, 10.0],
        };
        /// The root's fastest step in one record, m/s (0.239 m in 1/30 s).
        const ROOT_TOP_MPS: f32 = 7.2;
        let turning = |ahead_m: f32, turn: Option<ClipTurn>| ActionMotion {
            facing: None,
            key_hold_brake_mps2: None,
            ability_keys: None,
            hip_fire_keys: None,
            driven: Some(DrivenStep {
                local_m: [0.0, ahead_m],
                back: false,
                root_only: false,
                fragment_start_us: TURN_START_US,
                kept: Some(KEPT),
                turn,
            }),
        };
        let (back, stick_yaw) = Intent::default()
            .with_stick(Some([0.0, -1.0]))
            .toward_stick(0.0);
        let back = CharacterInput {
            intent: back,
            yaw: stick_yaw,
            dt_s: DT,
        };
        let sprinted = || {
            let mut character = Character::new(origin());
            character.set_action_motion(ActionMotion::default());
            run(&mut character, SPRINT_RECORDS, 1, 0);
            character
        };
        let mut character = sprinted();
        for (roots, yaws) in TURN_CLIP_ROOT_X_M
            .windows(2)
            .zip(TURN_CLIP_YAW_DEG.windows(2))
        {
            let before = character.position();
            character.set_action_motion(turning(
                roots[0] - roots[1],
                Some(ClipTurn {
                    from_rad: yaws[0].to_radians(),
                    by_rad: (yaws[1] - yaws[0]).to_radians(),
                }),
            ));
            character.step(back, &Flat, SEA);
            let step_m = character.position().y - before.y;
            assert!(
                (step_m - (roots[0] - roots[1])).abs() < CLOSE
                    && (character.position().x - before.x).abs() < CLOSE,
                "the root alone moves it along its old way: {step_m} m"
            );
            assert!(speed(&character) <= ROOT_TOP_MPS, "{}", speed(&character));
        }
        let body_yaw = character.body_yaw.expect("a body yaw");
        assert!(
            (body_yaw + std::f32::consts::PI).abs() < CLOSE,
            "the clip turned the body round: {body_yaw}"
        );
        let mut steered = sprinted();
        for roots in TURN_CLIP_ROOT_X_M.windows(2) {
            steered.set_action_motion(turning(roots[0] - roots[1], None));
            steered.step(back, &Flat, SEA);
        }
        assert!(
            steered.velocity()[1] < 0.0,
            "no clip turn: the stick runs it south: {:?}",
            steered.velocity()
        );
    }

    /// A pad's stick that turns the run turns the velocity at the keys' turn rates
    /// ([`SPRINT_TURN_ACCEL_MPS2`], [`SHARP_TURN_ACCEL_MPS2`] past a right angle), not in one
    /// record. Inferred: the client moves the body by the same motion entries for the keys and
    /// for the stick (the stick's move replaces the keys': `FUN_142565c50`,
    /// `AnalogInputOverride="LeftAnalog"`). Observed (VM 2026-12-14, build e6d07e79, a pad
    /// player's record 20313): the stick turned the server's velocity 136 degrees in one record
    /// at 3.6 to 4.3 m/s.
    #[test]
    fn a_pad_stick_turns_the_run_at_the_keys_turn_rates() {
        /// A turn under a right angle and the live record's sharp turn, degrees clockwise of the
        /// run, each with the keys' rate for it, m/s².
        const TURNS: [(f32, f32); 2] = [
            (60.0, SPRINT_TURN_ACCEL_MPS2),
            (136.0, SHARP_TURN_ACCEL_MPS2),
        ];
        let pad = |turn_deg: f32| {
            let turn_rad = turn_deg.to_radians();
            let (intent, yaw) = Intent::default()
                .with_stick(Some([turn_rad.sin(), turn_rad.cos()]))
                .toward_stick(0.0);
            CharacterInput {
                intent,
                yaw,
                dt_s: DT,
            }
        };
        for (turn_deg, rate_mps2) in TURNS {
            let mut character = Character::new(origin());
            settle(&mut character, pad(0.0));
            let before = character.velocity();
            character.step(pad(turn_deg), &Flat, SEA);
            let after = character.velocity();
            let change_mps = (after[0] - before[0]).hypot(after[1] - before[1]);
            assert!(
                change_mps <= rate_mps2 * DT + CLOSE,
                "{turn_deg} deg: {before:?} to {after:?}"
            );
        }
    }

    /// A turn of the move keys brings the run to the new way as on retail, small and past a right
    /// angle ([`KEY_TURN_BLEND_S`]). Observed (retail key ledgers, 2026-12-15 scan of 1,183): key
    /// turns from a run that followed the old keys for 4 records, the view within 25 degrees,
    /// ending within 20 degrees of the new way: the medians of the 30 to 59 degree turns (498,
    /// 8,091 and 259 turns) and the 8 turns of 92 to 99 degrees. The rates before (42 m/s² under a
    /// right angle, 84 past it, chosen again each record) gave 16.6 degrees on these.
    #[test]
    fn a_key_turn_brings_the_run_to_the_new_way_as_on_retail() {
        /// The move keys: forward and right.
        type Keys = (i8, i8);
        /// Retail's turns: the keys before and after, the angle from the run to the new key way,
        /// and the body's way off the new key way after the first and the second record, degrees.
        const RETAIL_TURNS: [(Keys, Keys, f32, [f32; 2]); 11] = [
            ((1, 1), (1, 0), 37.0, [24.0, 11.0]),
            ((1, -1), (1, 0), 45.0, [29.0, 13.0]),
            ((1, 1), (1, 0), 51.0, [29.0, 11.0]),
            ((1, -1), (1, 1), 99.0, [52.0, 6.0]),
            ((1, 0), (0, -1), 92.0, [67.0, 26.0]),
            ((1, 1), (1, -1), 93.0, [52.0, 7.0]),
            ((0, 1), (1, 0), 92.0, [67.0, 31.0]),
            ((0, 1), (1, 0), 93.0, [66.0, 31.0]),
            ((1, 1), (1, -1), 98.0, [82.0, 33.0]),
            ((1, -1), (1, 1), 92.0, [53.0, 12.0]),
            ((1, 0), (0, 1), 97.0, [74.0, 34.0]),
        ];
        /// The most root mean square gap to retail's ways, degrees ([`KEY_TURN_BLEND_S`] 10.3).
        const RETAIL_FIT_DEG: f32 = 12.0;
        let way_angle = |yaw: f32, (forward, right): Keys| {
            let (ahead, side) = yaw_axes(yaw);
            let x = ahead[0] * f32::from(forward) + side[0] * f32::from(right);
            let y = ahead[1] * f32::from(forward) + side[1] * f32::from(right);
            x.atan2(y)
        };
        let keys = |(forward, right): Keys, yaw: f32| CharacterInput {
            yaw,
            ..input(forward, right)
        };
        let mut squares = 0.0;
        for (old, new, turn_deg, retail_off_deg) in RETAIL_TURNS {
            let mut character = Character::new(origin());
            settle(&mut character, keys(old, 0.0));
            let [x, y] = character.velocity();
            let heading = x.atan2(y);
            let key_turn = wrap_angle(way_angle(0.0, new) - way_angle(0.0, old));
            let new_way = heading + key_turn.signum() * turn_deg.to_radians();
            let yaw = way_angle(0.0, new) - new_way;
            for retail_deg in retail_off_deg {
                character.step(keys(new, yaw), &Flat, SEA);
                let [x, y] = character.velocity();
                let off_deg = wrap_angle(x.atan2(y) - new_way).abs().to_degrees();
                squares += (off_deg - retail_deg).powi(2);
            }
        }
        let samples = RETAIL_TURNS.len() * 2;
        let fit_deg = (squares / samples as f32).sqrt();
        assert!(
            fit_deg <= RETAIL_FIT_DEG,
            "root mean square gap to retail's ways {fit_deg:.1} degrees"
        );
    }

    /// A root-only action leaves a motion with its own rule to that rule. Sim test
    /// `the_attack_key_s_swing_moves_the_body_by_its_root_motion`: the sword's `Attack_Primary`
    /// entry is root-only, and its clip's root (2.13 m) moved the body again after the attack's
    /// own motion ([`crate::tracking::TrackedBody`]) had moved it by the same root, 2.97 m in
    /// all. Sim test `another_player_sees_a_jump_leave_the_floor_and_land`: the running `Jump`
    /// entry is root-only, its root (5.4 m/s) moved the body in the jump key's record, the move
    /// was refused as too fast and the server's body never jumped. The keys and the stick alike.
    #[test]
    fn an_attack_and_a_jump_keep_their_own_motion_in_a_root_only_action() {
        /// A root step far over any key step, m a record.
        const ROOT_STEP_M: f32 = 1.0;
        /// The attack's own step, m a record.
        const ATTACK_STEP_M: f32 = 0.1;
        /// Records of the attack's own motion, and of the fragment after it.
        const RECORDS: usize = 10;
        /// The start of the attack's fragment, and of the next one, runner µs.
        const ATTACK_FRAGMENT_US: u64 = 1_000;
        const NEXT_FRAGMENT_US: u64 = 2_000;
        let root_only = |fragment_start_us| ActionMotion {
            facing: None,
            key_hold_brake_mps2: None,
            ability_keys: None,
            hip_fire_keys: None,
            driven: Some(DrivenStep {
                local_m: [0.0, ROOT_STEP_M],
                back: false,
                root_only: true,
                fragment_start_us,
                kept: None,
                turn: None,
            }),
        };
        for (forward, jump) in devices(1, 0, |_| ())
            .into_iter()
            .zip(devices(1, 0, |intent| intent.jump = true))
        {
            let mut character = Character::new(origin());
            character.set_action_motion(ActionMotion::default());
            character.step(input(0, 0), &Flat, SEA);
            character.set_action_motion(root_only(ATTACK_FRAGMENT_US));
            character.start_attack_motion();
            for _ in 0..RECORDS {
                character.step_driven(forward, [0.0, ATTACK_STEP_M], &Flat, SEA);
            }
            for _ in 0..RECORDS {
                let before = character.position();
                character.step(forward, &Flat, SEA);
                let moved = before.horizontal_distance(character.position());
                assert!(
                    moved < ROOT_STEP_M / 2.0,
                    "{forward:?}: the attack took its fragment's root: {moved}"
                );
            }
            character.set_action_motion(root_only(NEXT_FRAGMENT_US));
            let before = character.position();
            character.step(jump, &Flat, SEA);
            let moved = before.horizontal_distance(character.position());
            assert!(
                character.is_jumping() && moved < ROOT_STEP_M / 2.0,
                "{jump:?}: the jump key starts the jump, not the root: {moved}"
            );
            for _ in 0..RECORDS {
                let before = character.position();
                character.step(forward, &Flat, SEA);
                let moved = before.horizontal_distance(character.position());
                assert!(
                    moved < ROOT_STEP_M / 2.0,
                    "{forward:?}: the jump moves the body by its own rule: {moved}"
                );
            }
            let mut walker = Character::new(origin());
            walker.set_action_motion(root_only(NEXT_FRAGMENT_US));
            walker.step(forward, &Flat, SEA);
            let moved = origin().horizontal_distance(walker.position());
            assert!(
                (moved - ROOT_STEP_M).abs() < CLOSE,
                "{forward:?}: a fragment no attack moved in moves the body by its root: {moved}"
            );
        }
    }

    /// A root-only fragment that starts while an attack's motion runs is another action's
    /// ([`Character::start_attack_motion`]): once the attack's motion is over its root, not the
    /// held forward key, moves the body. Live 2026-12-13 04:18:19.54 UTC: the great sword's
    /// `Burst` (no clip root) started in the heavy charged swing's motion, and the client stood
    /// with the forward key held.
    #[test]
    fn a_root_only_fragment_that_starts_in_an_attack_motion_holds_the_body_after_it() {
        /// The start of the swing's fragment, and of the ability's that cut in, runner µs.
        const SWING_FRAGMENT_US: u64 = 1_000;
        const ABILITY_FRAGMENT_US: u64 = 2_000;
        /// Records of the swing's motion before and after the ability's fragment starts.
        const RECORDS: usize = 5;
        let standing = |fragment_start_us| ActionMotion {
            facing: None,
            key_hold_brake_mps2: None,
            ability_keys: None,
            hip_fire_keys: None,
            driven: Some(DrivenStep {
                local_m: [0.0; 2],
                back: false,
                root_only: true,
                fragment_start_us,
                kept: None,
                turn: None,
            }),
        };
        let forward = input(1, 0);
        let mut character = Character::new(origin());
        character.set_action_motion(standing(SWING_FRAGMENT_US));
        character.start_attack_motion();
        for _ in 0..RECORDS {
            character.step_driven(forward, [0.0; 2], &Flat, SEA);
        }
        character.set_action_motion(standing(ABILITY_FRAGMENT_US));
        for _ in 0..RECORDS {
            character.step_driven(forward, [0.0; 2], &Flat, SEA);
        }
        for _ in 0..RECORDS {
            character.step(forward, &Flat, SEA);
        }
        let moved = origin().horizontal_distance(character.position());
        assert!(
            moved < CLOSE,
            "the ability's root holds the body, not the forward key: {moved}"
        );
    }

    /// Armor weight does not change the body's speed: the `EquipLoadMoveSpeedMult` of the
    /// `Player` row of `javelindata_encumbrancelimits` is 1 for `Fast`, `Normal`, `Slow` and
    /// `Overburdened` (build 25810808, Observed). Each load sprints at the sprint's speed and
    /// runs at the run's; the overburdened body only runs (its lists refuse the sprint).
    #[test]
    fn the_body_speed_is_the_same_for_every_equip_load() {
        for load in [EquipLoad::Fast, EquipLoad::Normal, EquipLoad::Slow] {
            let mut sprinter = Character::new(origin());
            sprinter.set_equip_load(load);
            let sprint = settle(&mut sprinter, input(1, 0));
            assert!(
                (sprint - SPRINT_SPEED_MPS).abs() < CLOSE,
                "{load:?}: {sprint}"
            );
        }
        for load in [
            EquipLoad::Fast,
            EquipLoad::Normal,
            EquipLoad::Slow,
            EquipLoad::Overburdened,
        ] {
            let mut runner = Character::new(origin());
            runner.set_equip_load(load);
            runner.set_no_sprint(true);
            let run = settle(&mut runner, input(1, 0));
            assert!((run - RUN_SPEED_MPS).abs() < CLOSE, "{load:?}: {run}");
        }
    }

    #[test]
    fn an_overburdened_body_neither_dodges_nor_sprints() {
        let mut heavy = Character::new(origin());
        heavy.set_equip_load(EquipLoad::Overburdened);
        assert!((settle(&mut heavy, input(1, 0)) - RUN_SPEED_MPS).abs() < CLOSE);
        heavy.set_action_motion(rolling(FORWARD_ROLL, ROLL_STEP_M));
        heavy.step(keyed(1, 0, |keys| keys.dodge = true), &Flat, SEA);
        assert!(!heavy.is_dodging());
        assert!((speed(&heavy) - RUN_SPEED_MPS).abs() < CLOSE, "no dodge");
    }

    /// The keys of a keyboard and of a game pad for the same move: `forward` and `right` as keys,
    /// and as a full stick turned as the sim turns it ([`Intent::toward_stick`]).
    fn devices(forward: i8, right: i8, change: impl Fn(&mut Intent)) -> [CharacterInput; 2] {
        let keys = keyed(forward, right, &change);
        let tilt = f32::from(forward).hypot(f32::from(right));
        let stick = [f32::from(right) / tilt, f32::from(forward) / tilt];
        let mut pad = Intent::default();
        change(&mut pad);
        let (intent, yaw) = pad.with_stick(Some(stick)).toward_stick(0.0);
        [
            keys,
            CharacterInput {
                intent,
                yaw,
                ..input(0, 0)
            },
        ]
    }

    /// A ranged weapon's aim (the block key with no melee block) walks at `Stand_Walk` speed
    /// forward too, with each input device; a melee block goes forward at the block speed (live
    /// 2026-12-07: aims went 1.66 m/s on the client and 2.00 m/s on the server).
    #[test]
    fn an_aim_walks_forward_at_the_walk_speed_with_keyboard_and_controller() {
        for blocks in [false, true] {
            for device in devices(1, 0, |intent| intent.block = true) {
                let mut character = Character::new(origin());
                character.set_faces_camera(true);
                character.set_blocks_not_aims(blocks);
                for _ in 0..SETTLE {
                    character.step(device, &Flat, SEA);
                }
                let want = if blocks {
                    BLOCK_SPEED_MPS
                } else {
                    AIM_SPEED_MPS
                };
                let speed = character.velocity()[1];
                assert!((speed - want).abs() < CLOSE, "blocks {blocks}: {speed}");
            }
        }
    }

    /// A ranged aim walk speeds up at its row's 12 m/s², slows from a sprint at its 35 m/s² and
    /// stops at once, with each input device. Observed (retail client traces 2026-12-16 a, b
    /// and d): aim walk starts 0.39, 0.81, 1.20, 1.59, 1.65 m/s (58 of 58); aims from a sprint
    /// 5.5, 4.35, 3.15, 1.98, 1.65 m/s (7 of 7); aim walk stops from 1.65 m/s to 0.00 m/s in one
    /// record (39 of 41).
    #[test]
    fn an_aim_walk_speeds_up_slows_and_stops_as_retail_with_keyboard_and_controller() {
        const RETAIL_START_MPS: [f32; 6] = [0.0, 0.4, 0.8, 1.2, 1.6, AIM_SPEED_MPS];
        const RETAIL_FROM_SPRINT_MPS: [f32; 5] = [SPRINT_SPEED_MPS, 4.33, 3.17, 2.0, AIM_SPEED_MPS];
        const RETAIL_STOP_MPS: [f32; 2] = [AIM_SPEED_MPS, 0.0];
        const CLOSE_MPS: f32 = 0.02;
        let speeds = |character: &mut Character, keys: CharacterInput, records: usize| {
            (0..records)
                .map(|_| {
                    let before = character.position();
                    character.step(keys, &Flat, SEA);
                    let after = character.position();
                    (after.x - before.x).hypot(after.y - before.y) / DT
                })
                .collect::<Vec<f32>>()
        };
        let near = |got: &[f32], want: &[f32]| {
            got.iter()
                .zip(want)
                .all(|(got, want)| (got - want).abs() < CLOSE_MPS)
        };
        let [aim_keys, aim_pad] = devices(1, 0, |intent| intent.block = true);
        let [sprint_keys, sprint_pad] = devices(1, 0, |_| ());
        for (aim, sprint) in [(aim_keys, sprint_keys), (aim_pad, sprint_pad)] {
            let still_aim = CharacterInput {
                intent: Intent {
                    block: true,
                    ..Intent::default()
                },
                ..aim
            };
            let mut character = Character::new(origin());
            character.set_faces_camera(true);
            character.step(still_aim, &Flat, SEA);
            let start = speeds(&mut character, aim, RETAIL_START_MPS.len());
            assert!(near(&start, &RETAIL_START_MPS), "aim start: {start:?}");
            let stop = speeds(&mut character, still_aim, RETAIL_STOP_MPS.len());
            assert!(near(&stop, &RETAIL_STOP_MPS), "aim stop: {stop:?}");
            let mut character = Character::new(origin());
            character.set_faces_camera(true);
            settle(&mut character, sprint);
            let slow = speeds(&mut character, aim, RETAIL_FROM_SPRINT_MPS.len());
            assert!(
                near(&slow, &RETAIL_FROM_SPRINT_MPS),
                "aim from a sprint: {slow:?}"
            );
        }
    }

    #[test]
    fn a_record_moves_at_the_speed_of_the_record_before_with_keyboard_and_controller() {
        // Move physics study 2026-11-21: retail's steps from rest were 0.02, 0.05, 0.06, 0.09 m
        // after the press record, and a sprint slid a median 0.71 m after the release record.
        const RETAIL_SLIDE_M: [f32; 2] = [0.6, 0.75];
        for device in devices(1, 0, |_| ()) {
            let mut character = Character::new(origin());
            character.step(device, &Flat, SEA);
            assert!(character.position().y.abs() < CLOSE, "the press record");
            character.step(device, &Flat, SEA);
            let first = ACCELERATION_MPS2 * DT * DT;
            assert!(
                (character.position().y - first).abs() < CLOSE,
                "the record after"
            );
            for _ in 0..SETTLE {
                character.step(device, &Flat, SEA);
            }
            let released = character.position().y;
            character.step(input(0, 0), &Flat, SEA);
            let runs_on = character.position().y - released;
            assert!((runs_on - SPRINT_SPEED_MPS * DT).abs() < CLOSE, "{runs_on}");
            let stopping = character.position().y;
            run(&mut character, SETTLE, 0, 0);
            let slide = character.position().y - stopping;
            assert!(
                (RETAIL_SLIDE_M[0]..=RETAIL_SLIDE_M[1]).contains(&slide),
                "{slide}"
            );
            assert!(character.is_resting());
        }
        // A blocking body stops in the release record (retail: 0.000 m after it, 447 stops).
        for device in devices(-1, 0, |keys| keys.block = true) {
            let mut character = Character::new(origin());
            for _ in 0..SETTLE {
                character.step(device, &Flat, SEA);
            }
            let held = keyed(0, 0, |keys| keys.block = true);
            character.step(held, &Flat, SEA);
            let released = character.position().y;
            run_held(&mut character, held);
            assert!(
                (character.position().y - released).abs() < CLOSE,
                "{}",
                character.position().y - released
            );
        }
    }

    /// [`SETTLE`] records of `keys`.
    fn run_held(character: &mut Character, keys: CharacterInput) {
        for _ in 0..SETTLE {
            character.step(keys, &Flat, SEA);
        }
    }

    #[test]
    fn a_moving_jump_runs_on_the_floor_through_its_wind_up_with_keyboard_and_controller() {
        // Move physics study 2026-11-21: retail's moving jumps first stood 0.1 m up in the 4th
        // record after the press, at the run's speed until then, and peaked at 1.00 m.
        const RETAIL_PEAK_M: f32 = 1.0;
        const PEAK_TOLERANCE_M: f32 = 0.05;
        for device in devices(1, 0, |keys| keys.jump = true) {
            let mut character = Character::new(origin());
            let [run_keys, run_pad] = devices(1, 0, |_| ());
            let running = if device.intent.stick.is_some() {
                run_pad
            } else {
                run_keys
            };
            for _ in 0..SETTLE {
                character.step(running, &Flat, SEA);
            }
            for record in 0..MOVING_JUMP_WIND_UP {
                let before = character.position();
                character.step(device, &Flat, SEA);
                let after = character.position();
                assert!(after.z.abs() < CLOSE, "wind-up record {record}");
                assert!(
                    (after.y - before.y - SPRINT_SPEED_MPS * DT).abs() < CLOSE,
                    "it runs on in record {record}"
                );
            }
            let mut peak: f32 = 0.0;
            character.step(device, &Flat, SEA);
            assert!(character.position().z > 0.1, "it lifts");
            for _ in 0..SETTLE {
                character.step(device, &Flat, SEA);
                peak = peak.max(character.position().z);
            }
            assert!((peak - RETAIL_PEAK_M).abs() < PEAK_TOLERANCE_M, "{peak}");
            assert!(character.is_grounded());
        }
    }

    /// Steps `character` with `keys` until its jump lands; gives the speeds of the records in
    /// the air.
    fn jump_to_landing(character: &mut Character, keys: CharacterInput) -> Vec<f32> {
        let mut speeds = Vec::new();
        for _ in 0..SETTLE {
            character.step(keys, &Flat, SEA);
            if !character.is_jumping() {
                return speeds;
            }
            speeds.push(speed(character));
        }
        panic!("the jump lands");
    }

    #[test]
    fn a_moving_jump_holds_its_speed_until_it_lands_with_keyboard_and_controller() {
        // Move physics study 2026-11-29: pressed at 1.1 m/s, retail went 0.98 to 1.16 m/s from
        // the press to 1 s after it; the body that ran on from its own speed went 2.0 to 3.1.
        const START_RECORDS: usize = 3;
        for (run_keys, jump_keys) in devices(1, 0, |_| ())
            .into_iter()
            .zip(devices(1, 0, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            for _ in 0..START_RECORDS {
                character.step(run_keys, &Flat, SEA);
            }
            character.step(jump_keys, &Flat, SEA);
            let pressed_at = speed(&character);
            assert!(
                pressed_at > 0.0 && pressed_at < RUN_SPEED_MPS,
                "{pressed_at}"
            );
            for (record, in_air) in jump_to_landing(&mut character, jump_keys)
                .into_iter()
                .enumerate()
            {
                assert!(
                    (in_air - pressed_at).abs() < CLOSE,
                    "record {record}: {in_air} against {pressed_at}"
                );
            }
            character.step(run_keys, &Flat, SEA);
            assert!(
                (speed(&character) - pressed_at - ACCELERATION_MPS2 * DT).abs() < CLOSE,
                "on the floor the keys speed it up again, no sprint landing"
            );
        }
    }

    /// The heights of a body from its jump press `jump` to its landing, one a record.
    fn jump_heights(character: &mut Character, jump: CharacterInput) -> Vec<f32> {
        let mut heights = vec![character.position().z];
        for _ in 0..SETTLE {
            character.step(jump, &Flat, SEA);
            heights.push(character.position().z);
            if character.is_grounded() && heights.len() > 2 {
                return heights;
            }
        }
        panic!("the jump lands");
    }

    /// The pulls down on a body in the air from its top to the record before its landing, m/s²:
    /// one for each three heights in a row.
    fn pulls_after_top(heights: &[f32]) -> Vec<f32> {
        let top = heights
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(at, _)| at)
            .expect("heights");
        heights[top + 1..heights.len() - 1]
            .windows(3)
            .map(|three| (2.0 * three[1] - three[0] - three[2]) / (DT * DT))
            .collect()
    }

    /// A moving jump rises with the jump's pull and falls from its top as from an edge
    /// ([`FALL_GRAVITY_MPS2`]); a standing jump keeps the jump's pull ([`GRAVITY_MPS2`]) to its
    /// landing. Observed: the retail moving jumps of the own ledgers fell from their top at a
    /// median 9.71 m/s²; live 2026-12-18 02:30 UTC (records 3853 and 4076), the server kept the
    /// rise's pull, landed a record early and took the client over into its landing roll in the
    /// air.
    #[test]
    fn a_moving_jump_falls_from_its_top_as_from_an_edge_with_keyboard_and_controller() {
        const RUN_RECORDS: usize = 30;
        /// The pull's room for the float steps of the heights, m/s².
        const PULL_ROOM_MPS2: f32 = 0.05;
        for (run_keys, jump_keys) in devices(1, 0, |_| ())
            .into_iter()
            .zip(devices(1, 0, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            for _ in 0..RUN_RECORDS {
                character.step(run_keys, &Flat, SEA);
            }
            let pulls = pulls_after_top(&jump_heights(&mut character, jump_keys));
            assert!(!pulls.is_empty());
            for pull in pulls {
                assert!(
                    (pull - FALL_GRAVITY_MPS2).abs() < PULL_ROOM_MPS2,
                    "moving: {pull}"
                );
            }
        }
        // A game pad at rest sends no stick ([`Intent::with_stick`]): its standing jump is the
        // keyboard's record.
        let standing_jump = keyed(0, 0, |intent| intent.jump = true);
        let mut character = Character::new(origin());
        let pulls = pulls_after_top(&jump_heights(&mut character, standing_jump));
        assert!(!pulls.is_empty());
        for pull in pulls {
            assert!(
                (pull - GRAVITY_MPS2).abs() < PULL_ROOM_MPS2,
                "standing: {pull}"
            );
        }
    }

    /// The peak height, the speed on the ground plane in the air and the height of a second
    /// plain jump of a body that ran `run` and pressed `jump` holding the jump pad scale `pad`;
    /// the pad's effect goes at once after the press (the body left the pad's area).
    fn pad_jump(run: CharacterInput, jump: CharacterInput, pad: Option<JumpScale>) -> [f32; 3] {
        const RUN_RECORDS: usize = 30;
        let mut character = Character::new(origin());
        for _ in 0..RUN_RECORDS {
            character.step(run, &Flat, SEA);
        }
        let flight = |character: &mut Character| {
            let mut peak: f32 = 0.0;
            let mut air_mps: f32 = 0.0;
            character.step(jump, &Flat, SEA);
            character.set_jump_pad(None);
            for _ in 0..SETTLE {
                character.step(jump, &Flat, SEA);
                if character.is_grounded() {
                    return (peak, air_mps);
                }
                peak = peak.max(character.position().z);
                if character.is_lifted() {
                    air_mps = speed(character);
                }
            }
            panic!("the jump lands");
        };
        character.set_jump_pad(pad);
        let (peak, air_mps) = flight(&mut character);
        for _ in 0..RUN_RECORDS {
            character.step(run, &Flat, SEA);
        }
        let (again, _) = flight(&mut character);
        [peak, air_mps, again]
    }

    /// A jump pressed while the body holds a jump pad effect (retail `GM_JumpPad_Long` and
    /// `GM_JumpPad_High`, `JumpModScalar` 0.85) goes as the pad's scale makes it: the client's
    /// jump table times the scalar, along the ground plane and up. A body that holds none jumps
    /// as before, and the pad's scale ends at the landing.
    #[test]
    fn a_jump_on_a_jump_pad_launches_the_body_and_one_off_the_pad_does_not_with_keyboard_and_controller()
     {
        const PAD_SCALAR: f64 = 0.85;
        /// The share a launch may be off its scale: the records cut the flight.
        const SCALE_TOLERANCE: f32 = 0.05;
        /// The retail standing jump's peak, m ([`JUMP_SPEED_MPS`]).
        const PLAIN_PEAK_M: f32 = 1.0;
        let scale = |kind| {
            JumpScale::of(JumpModifier {
                kind,
                scalar: PAD_SCALAR,
            })
        };
        let near = |got: f32, want: f32| (got / want - 1.0).abs() < SCALE_TOLERANCE;
        for (run, jump) in devices(1, 0, |_| ())
            .into_iter()
            .zip(devices(1, 0, |keys| keys.jump = true))
        {
            let [plain_peak, plain_mps, plain_again] = pad_jump(run, jump, None);
            assert!(near(plain_peak, PLAIN_PEAK_M), "{plain_peak}");
            assert!(near(plain_again, plain_peak), "{plain_again}");
            for kind in [JumpKind::Long, JumpKind::High, JumpKind::Super] {
                let pad = scale(kind);
                let [peak, air_mps, again] = pad_jump(run, jump, Some(pad));
                assert!(
                    near(peak, plain_peak * pad.up),
                    "{kind:?}: peak {peak} against {plain_peak} times {}",
                    pad.up
                );
                let pad_mps = plain_mps + JUMP_ROOT_SPEED_MPS * (pad.along - 1.0);
                assert!(
                    near(air_mps, pad_mps),
                    "{kind:?}: {air_mps} m/s against {pad_mps}"
                );
                assert!(
                    near(again, plain_peak),
                    "{kind:?}: the next jump off the pad is plain: {again}"
                );
            }
        }
        let high = scale(JumpKind::High);
        assert!(near(high.along, 1.7) && near(high.up, 12.75), "{high:?}");
    }

    /// Ground at 0 m up to `edge_m` from the origin, far lower past it.
    struct Ledge {
        edge_m: f32,
    }

    /// The floor past a [`Ledge`]'s edge, m.
    const LEDGE_FOOT_M: f32 = -20.0;

    impl Ground for Ledge {
        fn height_at(&self, x: f32, y: f32) -> Option<f32> {
            Some(if x.hypot(y) < self.edge_m {
                0.0
            } else {
                LEDGE_FOOT_M
            })
        }
    }

    /// A moving jump whose wind-up runs over an edge stays the jump to its landing: it lifts off
    /// at the wind-up's end from the height it started at. Observed (the retail client traces,
    /// own jumps): 0 of 39 jumps went to a fall before they landed, 9 of them over drops of 1.2
    /// to 5.4 m; live 2026-12-17 records 6361 to 6371: ours turned a jump off a porch edge into
    /// a fall.
    #[test]
    fn a_jump_whose_wind_up_runs_over_an_edge_stays_the_jump_with_keyboard_and_controller() {
        const RUN_RECORDS: usize = 30;
        /// The edge is less than one wind-up record ahead of the body at the press.
        const EDGE_AHEAD_M: f32 = 0.05;
        for (run, jump) in devices(1, 0, |_| ())
            .into_iter()
            .zip(devices(1, 0, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            for _ in 0..RUN_RECORDS {
                character.step(run, &Flat, SEA);
            }
            let at = character.position();
            let ledge = Ledge {
                edge_m: at.x.hypot(at.y) + EDGE_AHEAD_M,
            };
            for record in 0..MOVING_JUMP_WIND_UP {
                character.step(jump, &ledge, SEA);
                assert!(character.is_jumping(), "wind-up record {record}");
                assert!(
                    character.position().z.abs() < CLOSE,
                    "wind-up record {record}"
                );
            }
            character.step(jump, &ledge, SEA);
            assert!(character.position().z > 0.0, "it lifts off");
            for _ in 0..SETTLE {
                if character.position().z <= LEDGE_FOOT_M + CLOSE {
                    break;
                }
                assert!(character.is_jumping(), "it stays the jump");
                character.step(jump, &ledge, SEA);
            }
        }
    }

    /// A pad jump off a ledge (retail `GM_JumpPad_High`, `JumpModScalar` 0.85) falls from its
    /// top as from an edge: the plain fall's pull, its speed along the ground plane kept (the
    /// retail pad launches of [`JumpScale`]). A plain jump off the same ledge stays in its jump
    /// to the floor.
    #[test]
    fn a_pad_jump_off_a_ledge_falls_from_its_top_as_from_an_edge_with_keyboard_and_controller() {
        const PAD_SCALAR: f64 = 0.85;
        const RUN_RECORDS: usize = 30;
        /// How far past the body's place at the press the ledge ends, m.
        const EDGE_AHEAD_M: f32 = 2.0;
        /// The share a speed or a pull may be off its scale.
        const SCALE_TOLERANCE: f32 = 0.02;
        let pad = JumpScale::of(JumpModifier {
            kind: JumpKind::High,
            scalar: PAD_SCALAR,
        });
        let near = |got: f32, want: f32| (got / want - 1.0).abs() < SCALE_TOLERANCE;
        for (run, jump) in devices(1, 0, |_| ())
            .into_iter()
            .zip(devices(1, 0, |keys| keys.jump = true))
        {
            // The heights of the fall records and the speed along the ground plane in the jump
            // and in the fall.
            let off_ledge = |launch: Option<JumpScale>| {
                let mut character = Character::new(origin());
                for _ in 0..RUN_RECORDS {
                    character.step(run, &Flat, SEA);
                }
                let at = character.position();
                let ledge = Ledge {
                    edge_m: at.x.hypot(at.y) + EDGE_AHEAD_M,
                };
                character.set_jump_pad(launch);
                character.step(jump, &ledge, SEA);
                character.set_jump_pad(None);
                let (mut jump_mps, mut fall_mps) = (0.0, 0.0);
                let mut fall = Vec::new();
                for _ in 0..SETTLE {
                    character.step(jump, &ledge, SEA);
                    if character.is_grounded() {
                        return (fall, jump_mps, fall_mps);
                    }
                    if character.is_jumping() {
                        jump_mps = speed(&character);
                    } else if character.is_lifted() {
                        fall_mps = speed(&character);
                        fall.push(character.position().z);
                    }
                }
                panic!("the fall lands");
            };
            let (plain_fall, _, _) = off_ledge(None);
            assert!(plain_fall.is_empty(), "a plain jump stays in its jump");
            let (fall, jump_mps, fall_mps) = off_ledge(Some(pad));
            assert!(
                near(fall_mps, jump_mps),
                "{fall_mps} m/s in the fall against {jump_mps} in the jump"
            );
            let [first, second, third, ..] = fall[..] else {
                panic!("three fall records: {fall:?}");
            };
            let pull = -(third - 2.0 * second + first) / (DT * DT);
            assert!(
                near(pull, FALL_GRAVITY_MPS2),
                "pull {pull} against {FALL_GRAVITY_MPS2}"
            );
        }
    }

    /// A sprint jump runs on at the sprint's speed from its landing: the keys move the body, no
    /// landing clip. Observed (game data, `playeractions_fall.actionlist`): `Land_Sprint` moves
    /// the body by its clip only on the `Land_Sprint_AnimMotion` marker, which the jump's landing
    /// row `Land_SprintV2` sets at 433 ms; the landing hands over to `Sprint` at 133 ms. Observed
    /// (retail own key ledgers, 776 `Land_SprintV2` starts after `JumpV2` at 5.3 to 5.8 m/s): the
    /// lowest median speed of a record after the start was 4.34 m/s (8 records in), back to
    /// 5.36 m/s from 10 records in. Live 2026-12-14 (PC, build `35cbdf32`): ours ran the old
    /// `Land_Sprint` clip at 0.8 for 23 records after the landing, 5.5 to 2.9 m/s in one record
    /// (6.3 to 2.9 on a road), and the client was corrected after each running jump.
    #[test]
    fn a_sprint_jump_runs_on_at_the_sprint_speed_after_it_lands_with_keyboard_and_controller() {
        /// The records after the landing that retail's median speed took to come back.
        const AFTER_LANDING_RECORDS: usize = 25;
        for (run_keys, jump_keys) in devices(1, 0, |_| ())
            .into_iter()
            .zip(devices(1, 0, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            assert!((settle(&mut character, run_keys) - SPRINT_SPEED_MPS).abs() < CLOSE);
            character.step(jump_keys, &Flat, SEA);
            for in_air in jump_to_landing(&mut character, jump_keys) {
                assert!((in_air - SPRINT_SPEED_MPS).abs() < CLOSE, "{in_air}");
            }
            for record in 0..AFTER_LANDING_RECORDS {
                character.step(run_keys, &Flat, SEA);
                let after = speed(&character);
                assert!(
                    (after - SPRINT_SPEED_MPS).abs() < CLOSE,
                    "record {record} after the landing: {after}"
                );
            }
        }
    }

    #[test]
    fn a_moving_jump_keeps_its_way_when_the_keys_turn_or_let_go_in_the_air() {
        for (run_keys, jump_keys) in devices(1, 0, |_| ())
            .into_iter()
            .zip(devices(1, 0, |keys| keys.jump = true))
        {
            let [side_keys, _] = devices(0, 1, |_| ());
            let mut character = Character::new(origin());
            settle(&mut character, run_keys);
            character.step(jump_keys, &Flat, SEA);
            let way = character.velocity();
            for keys in [side_keys, input(0, 0), side_keys] {
                character.step(keys, &Flat, SEA);
                assert!(character.is_jumping());
                let now = character.velocity();
                assert!(
                    (now[0] - way[0]).abs() < CLOSE && (now[1] - way[1]).abs() < CLOSE,
                    "{now:?} against {way:?}"
                );
            }
        }
    }

    #[test]
    fn a_walk_steps_onto_a_step_up_to_the_automatic_step_up_with_keyboard_and_controller() {
        /// A step whose top stands this high from 1 m east on.
        struct Step(f32);
        impl Ground for Step {
            fn height_at(&self, x: f32, _: f32) -> Option<f32> {
                Some(if x < 1.0 { 0.0 } else { self.0 })
            }
        }
        const LOW_STEP_M: f32 = 0.5;
        const HIGH_STEP_M: f32 = 0.7;
        for keys in devices(0, 1, |_| ()) {
            for (step, onto) in [(LOW_STEP_M, true), (HIGH_STEP_M, false)] {
                let mut character = Character::new(origin());
                for _ in 0..SETTLE {
                    character.step(keys, &Step(step), SEA);
                }
                let z = character.position().z;
                if onto {
                    assert!((z - step).abs() < CLOSE, "on the {step} m step: {z}");
                } else {
                    assert!(z.abs() < CLOSE, "the {step} m step is an obstacle: {z}");
                }
            }
        }
    }

    /// Retail, 131 reversals of 5 own ledgers: the body slows along its old way at the keys'
    /// deceleration and turns to the new way once it stands.
    #[test]
    fn a_reversed_key_slows_the_body_on_its_old_way_before_it_turns_with_keyboard_and_controller() {
        for (left, right) in devices(0, -1, |_| ())
            .into_iter()
            .zip(devices(0, 1, |_| ()))
        {
            let mut character = Character::new(origin());
            settle(&mut character, left);
            let way = character.velocity();
            let speed = way[0].hypot(way[1]);
            assert!(speed > 1.0, "it runs: {speed}");
            let start = character.position();
            let mut old_way_m = Vec::new();
            for _ in 0..SETTLE {
                character.step(right, &Flat, SEA);
                let at = character.position();
                old_way_m.push(((at.x - start.x) * way[0] + (at.y - start.y) * way[1]) / speed);
            }
            let stop_m = speed * speed / (2.0 * DECELERATION_MPS2);
            let furthest = old_way_m.iter().copied().fold(f32::MIN, f32::max);
            assert!(
                (furthest - stop_m).abs() < 2.0 * speed * DT,
                "slid {furthest} m on the old way, a stop at the deceleration is {stop_m} m"
            );
            assert!(
                old_way_m.last().is_some_and(|last| *last < furthest),
                "then it goes the new way: {old_way_m:?}"
            );
        }
    }

    /// Live 2026-12-03 17:33:04 UTC, a loot crate with a war hammer drawn: strafing with a side
    /// key alone, the client stayed beside the crate.
    #[test]
    fn a_body_facing_the_camera_climbs_a_step_only_moving_toward_it_with_keyboard_and_controller() {
        /// A step whose top stands [`STEP_M`] high from 1 m along the unit vector `0` on: its
        /// edge runs across the way of a body that moves along it.
        struct Step([f32; 2]);
        impl Ground for Step {
            fn height_at(&self, x: f32, y: f32) -> Option<f32> {
                Some(if x * self.0[0] + y * self.0[1] < 1.0 {
                    0.0
                } else {
                    STEP_M
                })
            }
        }
        const STEP_M: f32 = 0.5;
        const EAST: [f32; 2] = [1.0, 0.0];
        const NORTH_EAST: [f32; 2] = [
            std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
        ];
        let [strafe_keys, strafe_pad] = devices(0, 1, |_| ());
        let [diagonal_keys, _] = devices(1, 1, |_| ());
        // The keyboard's side key strafes; the pad's stick runs where it points.
        for (keys, faces_camera, across, onto) in [
            (strafe_keys, true, EAST, false),
            (diagonal_keys, true, NORTH_EAST, true),
            (strafe_pad, true, EAST, true),
            (strafe_keys, false, EAST, true),
        ] {
            let mut character = Character::new(origin());
            character.set_faces_camera(faces_camera);
            for _ in 0..SETTLE {
                character.step(keys, &Step(across), SEA);
            }
            let z = character.position().z;
            if onto {
                assert!(
                    (z - STEP_M).abs() < CLOSE,
                    "{keys:?} {faces_camera}: on it, {z}"
                );
            } else {
                assert!(z.abs() < CLOSE, "{keys:?} {faces_camera}: beside it, {z}");
            }
        }
    }

    #[test]
    fn a_jump_up_a_slope_keeps_the_ground_plane_s_share_of_its_speed_with_keyboard_and_controller()
    {
        // The ramp rises 1 m per metre east: the run's 5.5 m/s along it is 3.89 m/s east.
        let along_ramp = SPRINT_SPEED_MPS / std::f32::consts::SQRT_2;
        const SHARE_TOLERANCE_MPS: f32 = 0.05;
        for (run_keys, jump_keys) in devices(0, 1, |_| ())
            .into_iter()
            .zip(devices(0, 1, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            for _ in 0..SETTLE {
                character.step(run_keys, &Ramp, SEA);
            }
            character.step(jump_keys, &Ramp, SEA);
            let mut lifted = false;
            for _ in 0..SETTLE {
                character.step(jump_keys, &Ramp, SEA);
                if character.is_lifted() {
                    lifted = true;
                    let [x, y] = character.velocity();
                    assert!(
                        (x.hypot(y) - along_ramp).abs() < SHARE_TOLERANCE_MPS,
                        "{} against {along_ramp}",
                        x.hypot(y)
                    );
                }
                if lifted && !character.is_jumping() {
                    break;
                }
            }
            assert!(lifted, "it jumped");
        }
    }

    /// The distance from the box's face at which the tests' climbs start, m: within the
    /// step-up's detection range (the sphere's travel, [`crate::traversal::Ledge::reach_m`]).
    const CLIMB_FROM_M: f32 = 0.7;

    /// Runs `character` with `keys` up to [`CLIMB_FROM_M`] from the box's face.
    fn run_to_box(character: &mut Character, keys: CharacterInput, ground: &BlockAhead) {
        while character.position().x < BlockAhead::FACE_X - CLIMB_FROM_M {
            character.step(keys, ground, SEA);
        }
    }

    /// Steps `character` through its traversal with `keys`; gives the seconds it took, the
    /// record that started it included (the climb moves in its start record).
    fn traverse(
        character: &mut Character,
        keys: CharacterInput,
        ground: &(impl Ground + ?Sized),
    ) -> f32 {
        let mut seconds = DT;
        while character.is_stepping_up() {
            character.step(keys, ground, SEA);
            seconds += DT;
        }
        seconds
    }

    /// Live 2026-12-11 (client trace records 59115 to 59124): in `StepUp_Automatic`, the step-up
    /// of a walk with no jump key, the client climbed along its way onto the top while a side key
    /// was held; ours walked by the keys and did not rise. The sim gives that action the body's
    /// step-up climb (`world::TRAVERSAL_ACTIONS`): onto the top along its way, and the side key
    /// does not steer it off that way.
    #[test]
    fn the_walk_s_automatic_step_up_climbs_along_its_way_with_keyboard_and_controller() {
        /// A top inside `StepUp_Automatic`'s `MaxHeight` 0.65 m.
        const STEP_M: f32 = 0.4;
        /// Side drift a climb may show, m.
        const SIDE_DRIFT_M: f32 = 0.05;
        let ground = BlockAhead::endless(STEP_M);
        for (run_keys, side_keys) in devices(0, 1, |_| ()).into_iter().zip(devices(1, 0, |_| ())) {
            let mut character = Character::new(origin());
            run_to_box(&mut character, run_keys, &ground);
            let start = character.position();
            character.set_traversal(Some(Traversal::StepUp), TraversalClip::default());
            character.step(side_keys, &ground, SEA);
            assert!(character.is_stepping_up(), "the step-up starts");
            while character.is_stepping_up() {
                assert!(
                    (character.position().y - start.y).abs() < SIDE_DRIFT_M,
                    "the side key does not steer the climb: {:?}",
                    character.position()
                );
                character.step(side_keys, &ground, SEA);
            }
            assert!(
                character.position().x > BlockAhead::FACE_X,
                "over the face: {:?}",
                character.position()
            );
            assert!(
                (character.position().z - STEP_M).abs() < CLOSE,
                "on the top: {:?}",
                character.position()
            );
        }
    }

    #[test]
    fn the_runner_s_step_up_climbs_a_high_obstacle_with_keyboard_and_controller() {
        // Retail `12a_msq_15_defeatnavigator` 164.93 s: a jump at a 1.14 m box stood on its top
        // 0.4 s after the press.
        const BOX_M: f32 = 1.14;
        const ON_TOP_S: f32 = 0.4;
        const CLOSE_M: f32 = 0.05;
        let ground = BlockAhead::endless(BOX_M);
        for (run_keys, jump_keys) in devices(0, 1, |_| ())
            .into_iter()
            .zip(devices(0, 1, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            run_to_box(&mut character, run_keys, &ground);
            character.set_traversal(Some(Traversal::StepUp), TraversalClip::VaultLow);
            character.step(jump_keys, &ground, SEA);
            assert!(character.is_stepping_up(), "the step-up starts");
            let mut seconds = 0.0;
            while character.is_stepping_up() {
                character.step(jump_keys, &ground, SEA);
                seconds += DT;
                if (ON_TOP_S - DT / 2.0..ON_TOP_S + DT / 2.0).contains(&seconds) {
                    assert!(
                        (character.position().z - BOX_M).abs() < CLOSE_M,
                        "on the top at 0.4 s: {:?}",
                        character.position()
                    );
                }
            }
            assert!(
                character.position().x > BlockAhead::FACE_X,
                "{:?}",
                character.position()
            );
            assert!((character.position().z - BOX_M).abs() < CLOSE, "on the box");
            assert!(character.is_grounded());
        }
    }

    #[test]
    fn with_no_obstacle_of_its_type_ahead_the_body_does_not_climb_and_jumps() {
        // A box too high for any climb: the runner's mantle finds nothing, the jump is plain.
        const TOO_HIGH_M: f32 = 3.5;
        let tall = BlockAhead::endless(TOO_HIGH_M);
        let mut character = Character::new(origin());
        run_to_box(&mut character, input(0, 1), &tall);
        character.set_traversal(Some(Traversal::Mantle), TraversalClip::VaultLow);
        character.step(keyed(0, 1, |keys| keys.jump = true), &tall, SEA);
        assert!(!character.is_stepping_up() && character.is_jumping());
    }

    #[test]
    fn the_runner_s_mantle_climbs_a_wall_up_to_three_metres_with_keyboard_and_controller() {
        const WALL_M: f32 = 2.5;
        let ground = BlockAhead::endless(WALL_M);
        for (run_keys, jump_keys) in devices(0, 1, |_| ())
            .into_iter()
            .zip(devices(0, 1, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            run_to_box(&mut character, run_keys, &ground);
            character.set_traversal(Some(Traversal::Mantle), TraversalClip::MantleHigh);
            character.step(jump_keys, &ground, SEA);
            assert!(character.is_stepping_up(), "the mantle starts at the press");
            let seconds = traverse(&mut character, jump_keys, &ground);
            assert!(
                (seconds - clip_length_s(&MANTLE_HIGH_FORWARD_ROOT)).abs() <= DT,
                "{seconds}"
            );
            assert!(
                character.position().x > BlockAhead::FACE_X,
                "{:?}",
                character.position()
            );
            assert!(
                (character.position().z - WALL_M).abs() < CLOSE,
                "on the top"
            );
            assert!(character.is_grounded());
        }
    }

    #[test]
    fn a_climb_the_runner_starts_in_the_air_lands_on_the_top_with_keyboard_and_controller() {
        // A 1.1 m box out of reach at the press: the jump lifts until a climb's obstacle is in
        // reach, as the runner's `IsJumping` climbs read it.
        const BOX_M: f32 = 1.1;
        const FROM_BOX_M: f32 = 1.3;
        let ground = BlockAhead::endless(BOX_M);
        for (run_keys, jump_keys) in devices(0, 1, |_| ())
            .into_iter()
            .zip(devices(0, 1, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            while character.position().x < BlockAhead::FACE_X - FROM_BOX_M {
                character.step(run_keys, &ground, SEA);
            }
            character.step(jump_keys, &ground, SEA);
            assert!(!character.is_stepping_up(), "no climb at the press");
            while !character.is_stepping_up() {
                assert!(character.is_jumping(), "it jumps until the climb");
                let facts =
                    TraversalFacts::ahead(&ground, character.position(), character.heading());
                let climb = [Traversal::Mantle, Traversal::StepUp]
                    .into_iter()
                    .find(|traversal| facts.of(*traversal).is_some());
                character.set_traversal(climb, TraversalClip::VaultLow);
                character.step(run_keys, &ground, SEA);
            }
            traverse(&mut character, run_keys, &ground);
            assert!(
                character.position().x > BlockAhead::FACE_X,
                "{:?}",
                character.position()
            );
            assert!((character.position().z - BOX_M).abs() < CLOSE, "on the box");
        }
    }

    #[test]
    fn the_runner_s_vault_carries_the_body_over_a_fence_with_keyboard_and_controller() {
        const FENCE_M: f32 = 0.9;
        const FENCE_LENGTH_M: f32 = 0.3;
        let ground = BlockAhead {
            height: FENCE_M,
            length: Some(FENCE_LENGTH_M),
        };
        for (run_keys, jump_keys) in devices(0, 1, |_| ())
            .into_iter()
            .zip(devices(0, 1, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            run_to_box(&mut character, run_keys, &ground);
            let from = character.position();
            character.set_traversal(Some(Traversal::Vault), TraversalClip::VaultLow);
            character.step(jump_keys, &ground, SEA);
            assert!(character.is_stepping_up(), "the vault starts");
            let mut highest = from.z;
            while character.is_stepping_up() {
                character.step(run_keys, &ground, SEA);
                highest = highest.max(character.position().z);
            }
            assert!((highest - FENCE_M).abs() < CLOSE, "over the top: {highest}");
            assert!(
                character.position().x > BlockAhead::FACE_X + FENCE_LENGTH_M,
                "past the fence: {:?}",
                character.position()
            );
            for _ in 0..SETTLE {
                character.step(run_keys, &ground, SEA);
            }
            assert!(
                character.position().z.abs() < CLOSE,
                "down on the far floor"
            );
        }
    }

    #[test]
    fn a_vault_ends_when_its_action_does() {
        let ground = BlockAhead {
            height: 0.9,
            length: Some(0.3),
        };
        let mut character = Character::new(origin());
        run_to_box(&mut character, input(0, 1), &ground);
        character.set_traversal(Some(Traversal::Vault), TraversalClip::VaultLow);
        character.step(keyed(0, 1, |keys| keys.jump = true), &ground, SEA);
        character.step(input(0, 1), &ground, SEA);
        assert!(character.is_stepping_up());
        character.set_traversal(None, TraversalClip::VaultLow);
        character.step(input(0, 1), &ground, SEA);
        assert!(
            !character.is_stepping_up(),
            "the body leaves the vault with its action"
        );
    }

    #[test]
    fn the_climb_clip_comes_from_the_runner_s_fragment() {
        assert_eq!(
            TraversalClip::of("Vault_Low"),
            Some(TraversalClip::VaultLow)
        );
        assert_eq!(TraversalClip::of("Vault"), Some(TraversalClip::Vault));
        assert_eq!(
            TraversalClip::of("Vault_Low_Thin"),
            Some(TraversalClip::VaultLowThin)
        );
        assert_eq!(
            TraversalClip::of("Mantle_Low"),
            Some(TraversalClip::MantleLow)
        );
        assert_eq!(
            TraversalClip::of("Mantle_High"),
            Some(TraversalClip::MantleHigh)
        );
        assert_eq!(TraversalClip::of("StepUp"), None);
    }

    #[test]
    fn a_mantle_climbs_in_the_time_of_the_runner_s_clip_not_the_wall_s_height() {
        // A wall the body would call high (over 2.2 m) that the runner climbs with its low clip,
        // as the runner and the client did live (2026-12-08, a 2.37 m town wall).
        const WALL_M: f32 = 2.37;
        let ground = BlockAhead::endless(WALL_M);
        for (run_keys, jump_keys) in devices(0, 1, |_| ())
            .into_iter()
            .zip(devices(0, 1, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            run_to_box(&mut character, run_keys, &ground);
            character.set_traversal(Some(Traversal::Mantle), TraversalClip::MantleLow);
            character.step(jump_keys, &ground, SEA);
            let seconds = traverse(&mut character, jump_keys, &ground);
            assert!(
                (seconds - clip_length_s(&MANTLE_LOW_FORWARD_ROOT)).abs() <= DT,
                "{seconds}"
            );
        }
    }

    #[test]
    fn a_low_mantle_rises_and_goes_on_as_retail_climbs_did() {
        // The 60 retail own `Mantle_Low` climbs of `MANTLE_LOW_LIFT`: 14% of the height in the
        // first record, 45% in the fourth, on the top in the nineteenth; the speed of the press
        // only in the first three records, then the clip's root alone.
        const WALL_M: f32 = 1.6;
        const CLOSE_M: f32 = 0.01;
        const KEPT_RECORDS: usize = 3;
        let ground = BlockAhead::endless(WALL_M);
        for (run_keys, jump_keys) in devices(0, 1, |_| ())
            .into_iter()
            .zip(devices(0, 1, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            run_to_box(&mut character, run_keys, &ground);
            let press_mps = character.speed_mps;
            character.set_traversal(Some(Traversal::Mantle), TraversalClip::MantleLow);
            let mut places = vec![character.position()];
            character.step(jump_keys, &ground, SEA);
            places.push(character.position());
            while character.is_stepping_up() {
                character.step(jump_keys, &ground, SEA);
                places.push(character.position());
            }
            let share = |record: usize| places[record + 1].z / WALL_M;
            for (record, expected) in [(0, 0.14), (3, 0.45), (18, 1.0)] {
                assert!(
                    (share(record) - expected).abs() < CLOSE_M,
                    "{record}: {places:?}"
                );
            }
            let forward = |record: usize| places[record + 1].x - places[record].x;
            let root = |record: usize| {
                let at_s = record as f32 * DT;
                clip_root(&MANTLE_LOW_FORWARD_ROOT, at_s)
                    - clip_root(&MANTLE_LOW_FORWARD_ROOT, (at_s - DT).max(0.0))
            };
            for record in 0..KEPT_RECORDS {
                assert!(
                    (forward(record) - root(record) - press_mps * DT).abs() < CLOSE_M,
                    "{record}: {places:?}"
                );
            }
            for record in KEPT_RECORDS..places.len() - 2 {
                assert!(
                    (forward(record) - root(record)).abs() < CLOSE_M,
                    "{record}: {places:?}"
                );
            }
        }
    }

    #[test]
    fn a_mantle_ends_where_the_runner_ends_its_action_on_the_top() {
        // Live 2026-12-09: the client left `Mantle_Low` for `Sprint` 30 records after the press;
        // the body stands on the top there and the keys move it on.
        const WALL_M: f32 = 1.6;
        const ACTION_RECORDS: usize = 30;
        let ground = BlockAhead::endless(WALL_M);
        let mut character = Character::new(origin());
        run_to_box(&mut character, input(0, 1), &ground);
        character.set_traversal(Some(Traversal::Mantle), TraversalClip::MantleLow);
        let jump = keyed(0, 1, |keys| keys.jump = true);
        for _ in 0..ACTION_RECORDS {
            character.step(jump, &ground, SEA);
        }
        assert!(character.is_stepping_up());
        character.set_traversal(None, TraversalClip::MantleLow);
        character.step(input(0, 1), &ground, SEA);
        assert!(!character.is_stepping_up());
        assert!(character.is_grounded(), "{:?}", character.position());
        assert!((character.position().z - WALL_M).abs() < CLOSE);
    }

    #[test]
    fn a_jump_pressed_in_a_dodge_does_not_start_with_keyboard_and_controller() {
        for (dodge_keys, jump_keys) in devices(1, 0, |keys| keys.dodge = true)
            .into_iter()
            .zip(devices(1, 0, |keys| keys.jump = true))
        {
            let mut character = Character::new(origin());
            character.set_action_motion(rolling(FORWARD_ROLL, ROLL_STEP_M));
            character.step(dodge_keys, &Flat, SEA);
            assert!(character.is_dodging());
            character.step(jump_keys, &Flat, SEA);
            assert!(!character.is_jumping(), "no jump in the roll");
            for _ in 0..SETTLE {
                character.step(jump_keys, &Flat, SEA);
            }
            assert!(
                character.position().z.abs() < CLOSE && !character.is_jumping(),
                "the key held from the roll is no new press"
            );
        }
    }

    #[test]
    fn a_sprint_jump_stops_when_the_keys_let_go_after_its_landing() {
        let mut character = Character::new(origin());
        settle(&mut character, input(1, 0));
        let jump = keyed(1, 0, |keys| keys.jump = true);
        character.step(jump, &Flat, SEA);
        jump_to_landing(&mut character, jump);
        character.step(input(1, 0), &Flat, SEA);
        let landing_mps = speed(&character);
        character.step(input(0, 0), &Flat, SEA);
        assert!(
            (speed(&character) - (landing_mps - DECELERATION_MPS2 * DT)).abs() < CLOSE,
            "the keys' stop takes over: {}",
            speed(&character)
        );
        for _ in 0..SETTLE {
            character.step(input(0, 0), &Flat, SEA);
        }
        assert!(character.is_resting());
    }

    /// Live 2026-12-11 (client trace, records 59164 to 59168): through `Land_Normal` the client
    /// body stood with forward and left held; the land actions' `CharacterRelativeMovement` has
    /// `Speed` 0 and `Decel` 100 (`playeractions_fall.actionlist`). While such an action runs the
    /// body brakes at its decel and the keys, or a pad's stick, move it no more; after it the keys
    /// move it again.
    #[test]
    fn a_key_hold_action_brakes_the_body_to_a_stand_with_keyboard_and_controller() {
        /// The land actions' `Decel`, m/s².
        const LAND_BRAKE_MPS2: f32 = 100.0;
        /// Records of the hold.
        const HOLD_RECORDS: usize = 5;
        let hold = ActionMotion {
            key_hold_brake_mps2: Some(LAND_BRAKE_MPS2),
            ..ActionMotion::default()
        };
        let (stick, stick_yaw) = Intent::default()
            .with_stick(Some([-1.0, 1.0]))
            .toward_stick(0.0);
        let stick = CharacterInput {
            intent: stick,
            yaw: stick_yaw,
            dt_s: DT,
        };
        let flat = |from: Position, to: Position| (to.x - from.x).hypot(to.y - from.y);
        for (device, held) in [("keyboard", input(1, -1)), ("pad", stick)] {
            let mut character = Character::new(origin());
            let running_mps = settle(&mut character, held);
            assert!(running_mps > 0.0, "{device}: it runs first");
            character.set_action_motion(hold);
            let before = character.position();
            character.step(held, &Flat, SEA);
            let braked_mps = speed(&character);
            assert!(
                (braked_mps - (running_mps - LAND_BRAKE_MPS2 * DT).max(0.0)).abs() < CLOSE,
                "{device}: the hold brakes at its decel: {braked_mps}"
            );
            for _ in 1..HOLD_RECORDS {
                character.step(held, &Flat, SEA);
            }
            let stood = character.position();
            assert!(speed(&character) < CLOSE, "{device}: it stands");
            character.step(held, &Flat, SEA);
            assert!(
                flat(stood, character.position()) < CLOSE,
                "{device}: the held keys move it no more"
            );
            assert!(
                flat(before, stood) < running_mps * DT,
                "{device}: it stopped within a record's run"
            );
            character.set_action_motion(ActionMotion::default());
            character.step(held, &Flat, SEA);
            assert!(
                speed(&character) > 0.0,
                "{device}: after the hold the keys move it"
            );
        }
    }

    #[test]
    fn a_no_sprint_effect_makes_the_sprint_a_run_until_it_ends() {
        let mut slowed = Character::new(origin());
        slowed.set_no_sprint(true);
        assert!((settle(&mut slowed, input(1, 0)) - RUN_SPEED_MPS).abs() < CLOSE);
        slowed.set_no_sprint(false);
        assert!((settle(&mut slowed, input(1, 0)) - SPRINT_SPEED_MPS).abs() < CLOSE);
    }

    #[test]
    fn a_force_walk_marker_walks_at_stand_walk_speed_until_it_ends() {
        let mut casting = Character::new(origin());
        casting.set_no_sprint(true);
        casting.set_force_walk(true);
        assert!((settle(&mut casting, input(1, 0)) - FORCE_WALK_SPEED_MPS).abs() < CLOSE);
        assert!((settle(&mut casting, input(-1, 0)) - FORCE_WALK_SPEED_MPS).abs() < CLOSE);
        casting.set_force_walk(false);
        assert!((settle(&mut casting, input(1, 0)) - RUN_SPEED_MPS).abs() < CLOSE);
    }

    #[test]
    fn a_dodge_in_wading_water_or_in_the_air_moves_nothing() {
        let mut wader = Character::new(Position {
            z: SHALLOW_FLOOR_M,
            ..origin()
        });
        wader.set_action_motion(rolling(BACK_ROLL, ROLL_STEP_M));
        wader.step(
            keyed(0, 0, |keys| keys.dodge = true),
            &Shallows,
            TUTORIAL_SEA,
        );
        assert!(wader.is_resting());
        let mut jumper = Character::new(origin());
        run(&mut jumper, 30, 1, 0);
        jumper.step(keyed(1, 0, |keys| keys.jump = true), &Flat, SEA);
        jumper.set_action_motion(rolling(FORWARD_ROLL, ROLL_STEP_M));
        jumper.step(keyed(1, 0, |keys| keys.dodge = true), &Flat, SEA);
        assert!(
            (speed(&jumper) - SPRINT_SPEED_MPS).abs() < CLOSE,
            "no dodge"
        );
    }

    /// Records of 1/30 s to reach any speed from any other.
    const SETTLE: usize = 120;

    fn settle(character: &mut Character, keys: CharacterInput) -> f32 {
        for _ in 0..SETTLE {
            character.step(keys, &Flat, SEA);
        }
        speed(character)
    }

    /// Each pair of postures takes the one toggle that changes the first to the second.
    #[test]
    fn the_toggles_toward_a_posture_take_the_body_there() {
        const ALL: [Posture; 3] = [Posture::Stand, Posture::Crouch, Posture::Prone];
        for body in ALL {
            for desired in ALL {
                let intent = Intent::default().toward_posture(body, desired);
                let after = match (intent.crouch_toggle, intent.prone_toggle) {
                    (false, false) => body,
                    (true, false) => body.crouch_toggled(),
                    (false, true) => body.prone_toggled(),
                    (true, true) => panic!("two toggles from {body:?} to {desired:?}"),
                };
                assert_eq!(after, desired, "from {body:?}");
            }
        }
    }

    #[test]
    fn the_crouch_and_prone_toggles_pick_the_posture_speeds() {
        let mut character = Character::new(origin());
        character.step(keyed(0, 0, |keys| keys.crouch_toggle = true), &Flat, SEA);
        assert_eq!(character.posture(), Posture::Crouch);
        assert!((settle(&mut character, input(1, 0)) - CROUCH_SPEED_MPS).abs() < CLOSE);
        assert!((settle(&mut character, input(0, 1)) - CROUCH_SPEED_MPS).abs() < CLOSE);
        assert!((settle(&mut character, input(-1, 0)) - CROUCH_BACK_SPEED_MPS).abs() < CLOSE);
        let walk = keyed(1, 0, |keys| keys.walk = true);
        assert!((settle(&mut character, walk) - CROUCH_WALK_SPEED_MPS).abs() < CLOSE);
        character.step(keyed(1, 0, |keys| keys.prone_toggle = true), &Flat, SEA);
        assert_eq!(character.posture(), Posture::Prone);
        assert!((settle(&mut character, input(1, 0)) - PRONE_SPEED_MPS).abs() < CLOSE);
        assert!((settle(&mut character, input(-1, 0)) - PRONE_BACK_SPEED_MPS).abs() < CLOSE);
        assert!((settle(&mut character, walk) - PRONE_WALK_SPEED_MPS).abs() < CLOSE);
        character.step(keyed(1, 0, |keys| keys.crouch_toggle = true), &Flat, SEA);
        assert_eq!(character.posture(), Posture::Crouch, "prone to crouch");
        settle(&mut character, input(1, 0));
        character.step(keyed(1, 0, |keys| keys.prone_toggle = true), &Flat, SEA);
        assert_eq!(character.posture(), Posture::Prone);
        character.step(keyed(1, 0, |keys| keys.crouch_toggle = true), &Flat, SEA);
        assert_eq!(
            character.posture(),
            Posture::Prone,
            "no toggle in the change"
        );
        settle(&mut character, input(1, 0));
        character.step(keyed(1, 0, |keys| keys.prone_toggle = true), &Flat, SEA);
        assert_eq!(character.posture(), Posture::Stand, "prone to standing");
        assert!((settle(&mut character, walk) - WALK_SPEED_MPS).abs() < CLOSE);
        assert!((settle(&mut character, input(1, 0)) - SPRINT_SPEED_MPS).abs() < CLOSE);
    }

    #[test]
    fn going_prone_from_a_sprint_slows_the_body_to_rest_then_it_crawls() {
        // Retail `walk_running_crouch_prone` record 1855: 1.96 m from the press to rest at 0.63 s.
        const RETAIL_DIVE_M: f32 = 1.96;
        const DIVE_TOLERANCE_M: f32 = 0.25;
        /// Retail's speed at the marker, record 1875: 0.6 m/s.
        const RETAIL_RESUME_MPS: f32 = 0.6;
        /// Records of 1/30 s to the `ResumeSprint` marker of `Prone+FromStand` (0.667 s).
        const PRONE_CHANGE_RECORDS: usize = 20;
        let mut character = Character::new(origin());
        run(&mut character, 30, 1, 0);
        let pressed_at = character.position().y;
        character.step(keyed(1, 0, |keys| keys.prone_toggle = true), &Flat, SEA);
        for _ in 1..PRONE_CHANGE_RECORDS {
            character.step(input(1, 0), &Flat, SEA);
        }
        let dive = character.position().y - pressed_at;
        assert!((dive - RETAIL_DIVE_M).abs() < DIVE_TOLERANCE_M, "{dive}");
        assert!(speed(&character) < RETAIL_RESUME_MPS, "near rest");
        assert!((settle(&mut character, input(1, 0)) - PRONE_SPEED_MPS).abs() < CLOSE);
        // From rest with the key held, the body waits for the marker.
        let mut lying = Character::new(origin());
        lying.step(keyed(1, 0, |keys| keys.prone_toggle = true), &Flat, SEA);
        for _ in 1..PRONE_CHANGE_RECORDS - 1 {
            lying.step(input(1, 0), &Flat, SEA);
        }
        assert!(lying.position().y.abs() < CLOSE, "still in the change");
        for _ in 0..3 {
            lying.step(input(1, 0), &Flat, SEA);
        }
        assert!(lying.position().y > 0.0, "it crawls");
    }

    #[test]
    fn standing_up_from_a_crouch_has_no_hold() {
        let mut character = Character::new(origin());
        character.step(keyed(0, 0, |keys| keys.crouch_toggle = true), &Flat, SEA);
        assert!((settle(&mut character, input(1, 0)) - CROUCH_SPEED_MPS).abs() < CLOSE);
        character.step(keyed(1, 0, |keys| keys.crouch_toggle = true), &Flat, SEA);
        assert!(speed(&character) > CROUCH_SPEED_MPS, "it speeds up at once");
    }

    #[test]
    fn the_walk_toggle_in_a_posture_picks_its_run_row_and_block_keeps_the_posture() {
        let mut character = Character::new(origin());
        character.step(keyed(0, 0, |keys| keys.walk_toggle = true), &Flat, SEA);
        character.step(keyed(0, 0, |keys| keys.crouch_toggle = true), &Flat, SEA);
        assert!((settle(&mut character, input(1, 0)) - CROUCH_RUN_SPEED_MPS).abs() < CLOSE);
        assert!((settle(&mut character, input(-1, 0)) - CROUCH_RUN_SPEED_MPS).abs() < CLOSE);
        character.step(keyed(0, 0, |keys| keys.prone_toggle = true), &Flat, SEA);
        assert!((settle(&mut character, input(1, 0)) - PRONE_RUN_SPEED_MPS).abs() < CLOSE);
        let blocked = keyed(0, 0, |keys| {
            keys.block = true;
            keys.crouch_toggle = true;
        });
        character.step(blocked, &Flat, SEA);
        assert_eq!(
            character.posture(),
            Posture::Prone,
            "no toggle while blocking"
        );
    }

    /// The tutorial sea's floor 1 m under the sea east of x 0 and 0.5 m under it west of it.
    struct Shallows;

    /// The feet's depth of [`Shallows`] east and west, m.
    const SHALLOW_FLOOR_M: f32 = TUTORIAL_SEA - 1.0;
    const BEACH_FLOOR_M: f32 = TUTORIAL_SEA - 0.5;

    impl Ground for Shallows {
        fn height_at(&self, x: f32, _: f32) -> Option<f32> {
            Some(if x >= 0.0 {
                SHALLOW_FLOOR_M
            } else {
                BEACH_FLOOR_M
            })
        }
    }

    fn settle_in(character: &mut Character, keys: CharacterInput) -> f32 {
        for _ in 0..SETTLE {
            character.step(keys, &Shallows, TUTORIAL_SEA);
        }
        speed(character)
    }

    #[test]
    fn a_body_in_wading_water_moves_at_the_wade_speeds_and_rises_from_prone() {
        // North along x 10: 1 m deep the whole way.
        let mut character = Character::new(Position {
            x: 10.0,
            y: 0.0,
            z: SHALLOW_FLOOR_M,
        });
        assert!((settle_in(&mut character, input(1, 0)) - WADE_SPEED_MPS).abs() < CLOSE);
        assert!((settle_in(&mut character, input(-1, 0)) - WADE_SLOW_SPEED_MPS).abs() < CLOSE);
        character.step(
            keyed(0, 0, |keys| keys.prone_toggle = true),
            &Shallows,
            TUTORIAL_SEA,
        );
        assert_eq!(
            character.posture(),
            Posture::Stand,
            "no prone in wading water"
        );
        character.step(
            keyed(0, 0, |keys| keys.crouch_toggle = true),
            &Shallows,
            TUTORIAL_SEA,
        );
        assert!((settle_in(&mut character, input(1, 0)) - WADE_CROUCH_SPEED_MPS).abs() < CLOSE);
        // West of x 0 the feet are 0.5 m deep: no wading, and a prone body walks into the deeper
        // water and crouches.
        let mut beach = Character::new(Position {
            x: -10.0,
            y: 0.0,
            z: BEACH_FLOOR_M,
        });
        assert!((settle_in(&mut beach, input(1, 0)) - SPRINT_SPEED_MPS).abs() < CLOSE);
        beach.step(
            keyed(0, 0, |keys| keys.prone_toggle = true),
            &Shallows,
            TUTORIAL_SEA,
        );
        assert_eq!(beach.posture(), Posture::Prone);
        for _ in 0..SETTLE * 4 {
            beach.step(input(0, 1), &Shallows, TUTORIAL_SEA);
        }
        assert!(beach.position().x > 0.0);
        assert_eq!(beach.posture(), Posture::Crouch);
    }

    /// A lake 1 m deep over flat ground at 99 m, its surface at 100 m, far above the sea.
    struct Lake;
    const LAKE_BED_M: f32 = 99.0;
    const LAKE_SURFACE_M: f32 = 100.0;

    impl Ground for Lake {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(LAKE_BED_M)
        }

        fn water_surface(&self, _: f32, _: f32, _: f32) -> Option<f32> {
            Some(LAKE_SURFACE_M)
        }
    }

    #[test]
    fn a_lake_s_surface_makes_the_body_wade_and_a_dry_map_place_does_not() {
        let mut wader = Character::new(Position {
            z: LAKE_BED_M,
            ..origin()
        });
        for _ in 0..SETTLE {
            wader.step(input(1, 0), &Lake, SEA);
        }
        assert!((speed(&wader) - WADE_SPEED_MPS).abs() < CLOSE);
        /// A water map that knows no water here, over ground under the sea's level.
        struct Dry;
        impl Ground for Dry {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(0.0)
            }

            fn water_surface(&self, _: f32, _: f32, _: f32) -> Option<f32> {
                None
            }
        }
        const HIGH_SEA_M: f32 = 10.0;
        let mut walker = Character::new(origin());
        for _ in 0..SETTLE {
            walker.step(input(1, 0), &Dry, HIGH_SEA_M);
        }
        assert!((speed(&walker) - SPRINT_SPEED_MPS).abs() < CLOSE);
        assert!(
            walker.position().z.abs() < CLOSE,
            "on the ground, not swimming"
        );
    }

    /// Flat ground that is road east of x 0.
    struct Road;

    impl Ground for Road {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(0.0)
        }

        fn road_share(&self, x: f32, _: f32) -> f32 {
            if x >= 0.0 { 1.0 } else { 0.0 }
        }
    }

    /// Records of 1/30 s in [`ROAD_SPRINT_DELAY_S`] and [`ROAD_HASTE_S`].
    const ROAD_DELAY_RECORDS: usize = 90;
    /// Records of 1/30 s in [`ROAD_COMBAT_S`].
    const COMBAT_RECORDS: usize = 150;
    /// Records west at the boosted sprint from x 1 to off the road (0.21 m a record).
    const OFF_ROAD_RECORDS: usize = 10;

    #[test]
    fn a_sprint_on_a_road_speeds_up_after_the_delay_and_the_boost_outlasts_the_road() {
        let boosted = SPRINT_SPEED_MPS * (1.0 + ROAD_SPRINT_SPEED_MOD);
        let mut character = Character::new(Position { x: 1.0, ..origin() });
        let north = input(1, 0);
        for _ in 0..ROAD_DELAY_RECORDS - 1 {
            character.step(north, &Road, SEA);
        }
        assert!(!character.has_road_boost(), "not before the delay");
        assert!((speed(&character) - SPRINT_SPEED_MPS).abs() < CLOSE);
        for _ in 0..4 {
            character.step(north, &Road, SEA);
        }
        assert!(character.has_road_boost());
        for _ in 0..3 {
            character.step(north, &Road, SEA);
        }
        assert!(
            (speed(&character) - boosted).abs() < CLOSE,
            "{}",
            speed(&character)
        );
        // West off the road: the boost lasts its 3 s.
        let west = input(0, -1);
        for _ in 0..ROAD_DELAY_RECORDS - 2 {
            character.step(west, &Road, SEA);
        }
        assert!(character.position().x < 0.0);
        assert!((speed(&character) - boosted).abs() < CLOSE);
        for _ in 0..ROAD_DELAY_RECORDS {
            character.step(west, &Road, SEA);
        }
        assert!((speed(&character) - SPRINT_SPEED_MPS).abs() < CLOSE);
    }

    #[test]
    fn combat_ends_the_road_boost_and_keeps_it_off() {
        let mut character = Character::new(Position { x: 1.0, ..origin() });
        let north = input(1, 0);
        for _ in 0..ROAD_DELAY_RECORDS + 1 {
            character.step(north, &Road, SEA);
        }
        assert!(character.has_road_boost());
        character.enter_combat();
        assert!(!character.has_road_boost());
        for _ in 0..COMBAT_RECORDS - 1 {
            character.step(north, &Road, SEA);
        }
        assert!(!character.has_road_boost(), "the combat timer");
        for _ in 0..4 {
            character.step(north, &Road, SEA);
        }
        assert!(
            character.has_road_boost(),
            "it sprinted on the road all along"
        );
        character.step(keyed(1, 0, |keys| keys.block = true), &Road, SEA);
        assert!(!character.has_road_boost(), "a block");
    }

    #[test]
    fn combat_off_the_road_or_before_the_boost_leaves_it_alone() {
        // Off the road the boost's action is off: a hit keeps the boost's last seconds.
        let mut character = Character::new(Position { x: 1.0, ..origin() });
        for _ in 0..ROAD_DELAY_RECORDS + 1 {
            character.step(input(1, 0), &Road, SEA);
        }
        for _ in 0..OFF_ROAD_RECORDS {
            character.step(input(0, -1), &Road, SEA);
        }
        assert!(character.position().x < 0.0);
        character.enter_combat();
        assert!(character.has_road_boost(), "the tail stays");
        // On the road before the delay: no combat timer, the boost comes on time.
        let mut early = Character::new(Position { x: 1.0, ..origin() });
        early.step(input(1, 0), &Road, SEA);
        early.enter_combat();
        for _ in 0..ROAD_DELAY_RECORDS {
            early.step(input(1, 0), &Road, SEA);
        }
        assert!(early.has_road_boost());
    }

    #[test]
    fn a_road_far_under_the_body_gives_no_boost() {
        /// Road under a bridge 5 m over the terrain.
        struct Bridge;
        const BRIDGE_M: f32 = 5.0;
        impl Ground for Bridge {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(0.0)
            }
            fn floor_at(&self, _: f32, _: f32, _: f32) -> Option<f32> {
                Some(BRIDGE_M)
            }
            fn road_share(&self, _: f32, _: f32) -> f32 {
                1.0
            }
        }
        let mut character = Character::new(Position {
            z: BRIDGE_M,
            ..origin()
        });
        for _ in 0..ROAD_DELAY_RECORDS * 2 {
            character.step(input(1, 0), &Bridge, SEA);
        }
        assert!(!character.has_road_boost());
    }

    #[test]
    fn a_crouched_sprint_on_a_road_gets_no_boost() {
        let mut character = Character::new(Position { x: 1.0, ..origin() });
        character.step(keyed(0, 0, |keys| keys.crouch_toggle = true), &Road, SEA);
        for _ in 0..ROAD_DELAY_RECORDS * 2 {
            character.step(input(1, 0), &Road, SEA);
        }
        assert!(!character.has_road_boost());
        assert!((speed(&character) - CROUCH_SPEED_MPS).abs() < CLOSE);
    }

    /// The `ftue_v2` terrain under the tutorial's move into the water, m.
    const TUTORIAL_SEABED_M: f32 = 10.82;

    /// The tutorial sea where the server moved the player into it.
    struct TutorialSea;

    impl Ground for TutorialSea {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(TUTORIAL_SEABED_M)
        }
    }

    /// Retail's place before its drop into the tutorial sea, held to newchar record 3072, m.
    const RETAIL_DROP_FROM_M: f32 = 26.155;
    /// Retail's own places in that drop: records after 3072 and the place's height (newchar
    /// records 3073 to 3108; 3079 carried no place).
    const RETAIL_DROP: [(u32, f32); 35] = [
        (1, 26.140),
        (2, 26.124),
        (3, 26.093),
        (4, 26.046),
        (5, 25.999),
        (6, 25.920),
        (8, 25.763),
        (9, 25.669),
        (10, 25.559),
        (11, 25.434),
        (12, 25.308),
        (13, 25.167),
        (14, 25.010),
        (15, 24.854),
        (16, 24.681),
        (17, 24.493),
        (18, 24.289),
        (19, 24.074),
        (20, 23.855),
        (21, 23.635),
        (22, 23.384),
        (23, 23.133),
        (24, 22.882),
        (25, 22.600),
        (26, 22.317),
        (27, 22.026),
        (28, 21.728),
        (29, 21.399),
        (30, 21.085),
        (31, 20.740),
        (32, 20.395),
        (33, 20.034),
        (34, 19.677),
        (35, 19.300),
        (36, 18.908),
    ];
    /// The record after 3072 in which retail's place was in the water (3109: 18.50 m).
    const RETAIL_DROP_IN_WATER_RECORD: u32 = 37;
    /// How far the server's drop may be from retail's place, m: retail's fall was 0.5 m/s fast
    /// at its first record (the fit), the server's starts from rest.
    const RETAIL_DROP_TOLERANCE_M: f32 = 0.25;

    #[test]
    fn a_dropped_body_falls_into_the_sea_as_retail_s_did() {
        let mut character = Character::new(origin());
        character.drop_at(Position {
            z: RETAIL_DROP_FROM_M,
            ..origin()
        });
        let mut in_water = None;
        for record in 1..=RETAIL_DROP_IN_WATER_RECORD + 2 {
            character.step(input(0, 0), &TutorialSea, TUTORIAL_SEA);
            let z = character.position().z;
            if let Some((_, retail)) = RETAIL_DROP.iter().find(|(at, _)| *at == record) {
                assert!(
                    (z - retail).abs() < RETAIL_DROP_TOLERANCE_M,
                    "record {record}: {z} against retail {retail}"
                );
            }
            if in_water.is_none() && z <= swim_floor(TUTORIAL_SEA) {
                in_water = Some(record);
            }
        }
        assert!(
            in_water.is_some_and(|record| record.abs_diff(RETAIL_DROP_IN_WATER_RECORD) <= 1),
            "{in_water:?}"
        );
        assert!(character.is_grounded(), "it swims");
        assert!((character.position().z - swim_floor(TUTORIAL_SEA)).abs() < CLOSE);
    }

    #[test]
    fn a_drop_where_no_floor_is_known_stays_where_it_was_put() {
        struct NoHeights;
        impl Ground for NoHeights {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                None
            }
        }
        let mut character = Character::new(origin());
        character.drop_at(origin());
        character.step(input(0, 0), &NoHeights, SEA);
        assert!(character.is_grounded());
        assert!(character.position().z.abs() < CLOSE);
    }

    /// The `ftue_v2` terrain under the tutorial ship, m.
    const SHIP_TERRAIN_M: f32 = 50.0;
    /// The ship's deck (the galleon's physics asset at the tutorial start; retail own place
    /// 89.38 m), m.
    const DECK_M: f32 = 89.38;
    /// The deck spans y from -10 to 10 m.
    const DECK_HALF_M: f32 = 10.0;

    /// The tutorial ship as the level's ground knows it: its deck over the terrain.
    struct Ship;

    impl Ground for Ship {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(SHIP_TERRAIN_M)
        }

        fn floor_at(&self, _: f32, y: f32, z: f32) -> Option<f32> {
            let on_deck = y.abs() <= DECK_HALF_M && z + 1.3 >= DECK_M;
            Some(if on_deck { DECK_M } else { SHIP_TERRAIN_M })
        }
    }

    fn on_deck() -> Position {
        Position {
            z: DECK_M,
            ..origin()
        }
    }

    #[test]
    fn a_body_on_a_known_deck_walks_on_it_and_jumps_back_onto_it() {
        let mut character = Character::new(on_deck());
        for _ in 0..30 {
            character.step(input(0, 1), &Ship, TUTORIAL_SEA);
            assert!(character.is_grounded());
            assert!((character.position().z - DECK_M).abs() < CLOSE);
        }
        assert!(character.position().x > 1.0, "it walked");
        let jump = CharacterInput {
            intent: Intent {
                jump: true,
                ..Intent::default()
            },
            ..input(0, 1)
        };
        character.step(jump, &Ship, TUTORIAL_SEA);
        assert!(character.is_jumping());
        let mut peak = DECK_M;
        for _ in 0..60 {
            character.step(input(0, 1), &Ship, TUTORIAL_SEA);
            peak = peak.max(character.position().z);
        }
        assert!(peak > DECK_M + 0.5, "it jumped: {peak}");
        assert!(character.is_grounded());
        assert!((character.position().z - DECK_M).abs() < CLOSE);
    }

    #[test]
    fn it_walks_off_the_deck_s_edge_and_falls_to_the_floor_below() {
        let mut character = Character::new(on_deck());
        for _ in 0..150 {
            character.step(input(1, 0), &Ship, TUTORIAL_SEA);
        }
        assert!(character.position().y > DECK_HALF_M);
        assert!(character.is_grounded());
        assert!((character.position().z - SHIP_TERRAIN_M).abs() < CLOSE);
    }

    #[test]
    fn a_body_falling_off_an_edge_turns_to_the_keys_at_the_fall_rate_with_keyboard_and_controller()
    {
        // Live 2026-12-09: in a fall off a town ledge the server took the keys' new way at once
        // and the client turned 1.66 degrees a record, so the server landed 0.7 m away.
        const TURN_CLOSE_RAD: f32 = 1e-3;
        let way_of = |heading: [f32; 2]| heading[1].atan2(heading[0]);
        for (off_keys, turn_keys) in devices(1, 0, |_| ()).into_iter().zip(devices(0, 1, |_| ())) {
            let mut character = Character::new(on_deck());
            while character.position().z > DECK_M - 1.0 {
                character.step(off_keys, &Ship, TUTORIAL_SEA);
            }
            assert!(
                !character.is_grounded() && !character.is_jumping(),
                "it falls"
            );
            let mut way = way_of(character.heading());
            for _ in 0..10 {
                character.step(turn_keys, &Ship, TUTORIAL_SEA);
                let next = way_of(character.heading());
                assert!(
                    (way - next - FALL_TURN_RATE_RAD_S * DT).abs() < TURN_CLOSE_RAD,
                    "{way} to {next}"
                );
                way = next;
            }
        }
    }

    /// The jump key held for one record.
    fn jump() -> CharacterInput {
        CharacterInput {
            intent: Intent {
                jump: true,
                ..Intent::default()
            },
            ..input(0, 0)
        }
    }

    #[test]
    fn no_jump_starts_while_swimming_or_wading() {
        // Run 15: a jump key in the tutorial sea threw the swimming body 0.9 m out of the water.
        let mut swimming = swimmer();
        let swim = swimming.position().z;
        swimming.step(jump(), &SeaBed, TUTORIAL_SEA);
        for _ in 0..30 {
            swimming.step(input(0, 0), &SeaBed, TUTORIAL_SEA);
            assert!(
                (swimming.position().z - swim).abs() < CLOSE,
                "it stays in the water"
            );
        }
        let floor = SHALLOW_FLOOR_M;
        let mut wading = Character::new(Position {
            z: floor,
            ..origin()
        });
        wading.step(input(0, 0), &Shallows, TUTORIAL_SEA);
        wading.step(jump(), &Shallows, TUTORIAL_SEA);
        for _ in 0..30 {
            wading.step(input(0, 0), &Shallows, TUTORIAL_SEA);
            assert!(
                (wading.position().z - floor).abs() < CLOSE,
                "it stays on the bottom"
            );
        }
        let mut dry = Character::new(origin());
        dry.step(jump(), &Flat, SEA);
        let mut peak: f32 = 0.0;
        for _ in 0..30 {
            dry.step(input(0, 0), &Flat, SEA);
            peak = peak.max(dry.position().z);
        }
        assert!(peak > 0.5, "on land it jumps: {peak}");
    }

    /// The half width of a [`walled`] box along its face.
    const WALL_HALF_WIDTH_M: f32 = 5.0;

    /// Half the depth of a [`walled`] box.
    const WALL_HALF_DEPTH_M: f32 = 1.0;

    /// A box of a test level: the middle of its south face, its turn about the up axis there
    /// (radians), half its width along the face, half its depth, and its bottom and top heights.
    struct Block {
        face: [f32; 2],
        turn: f32,
        half_width_m: f32,
        half_depth_m: f32,
        bottom_m: f32,
        top_m: f32,
    }

    /// Flat ground at 0 with the boxes `boxes`.
    fn blocks(boxes: &[Block]) -> crate::LevelGround<crate::test_support::FlatGround> {
        use nw_world::collision::{Body, Geometry, LevelCollision};
        use nw_world::collision_index::CollisionIndex;
        let geometries = boxes
            .iter()
            .map(|block| Geometry::Box {
                half_extents: [
                    block.half_width_m,
                    block.half_depth_m,
                    (block.top_m - block.bottom_m) / 2.0,
                ],
            })
            .collect();
        let bodies = boxes
            .iter()
            .zip(0..)
            .map(|(block, geometry)| {
                let (sin, cos) = block.turn.sin_cos();
                // The box's centre is half its depth north of the face's middle, turned with it.
                let centre = [
                    block.face[0] - sin * block.half_depth_m,
                    block.face[1] + cos * block.half_depth_m,
                ];
                let place = [
                    [cos, -sin, 0.0, centre[0]],
                    [sin, cos, 0.0, centre[1]],
                    [0.0, 0.0, 1.0, f32::midpoint(block.bottom_m, block.top_m)],
                ];
                Body { geometry, place }
            })
            .collect();
        let collision = CollisionIndex::new(LevelCollision {
            level: "ftue_v2".to_owned(),
            geometries,
            bodies,
            ..LevelCollision::default()
        });
        crate::LevelGround::new(
            crate::test_support::FlatGround(0.0),
            std::sync::Arc::new(collision),
        )
    }

    /// Flat ground at 0 with a box `height` m high whose south face runs along y = `face_y`
    /// over x from -5 to 5, turned by `turn` radians about the up axis at (0, `face_y`).
    fn walled(
        height: f32,
        face_y: f32,
        turn: f32,
    ) -> crate::LevelGround<crate::test_support::FlatGround> {
        blocks(&[Block {
            face: [0.0, face_y],
            turn,
            half_width_m: WALL_HALF_WIDTH_M,
            half_depth_m: WALL_HALF_DEPTH_M,
            bottom_m: 0.0,
            top_m: height,
        }])
    }

    #[test]
    fn a_solid_taller_than_a_step_up_stops_the_body_a_capsule_short_of_it() {
        // The block under the tutorial beach's stair landing stands 4 m over the sand (run 15).
        const BLOCK_M: f32 = 4.0;
        const FACE_Y: f32 = 3.0;
        let ground = walled(BLOCK_M, FACE_Y, 0.0);
        let mut character = Character::new(origin());
        for _ in 0..90 {
            character.step(input(1, 0), &ground, SEA);
            assert!(
                character.position().y <= FACE_Y - PLAYER_RADIUS_M + CLOSE,
                "{:?}",
                character.position()
            );
        }
        /// One record of sprint, m.
        const RECORD_M: f32 = SPRINT_SPEED_MPS * DT;
        assert!(
            character.position().y > FACE_Y - PLAYER_RADIUS_M - RECORD_M,
            "it got to the wall"
        );
        assert!(
            character.velocity()[1].abs() < CLOSE,
            "no speed into the wall"
        );
    }

    #[test]
    fn a_body_slides_along_a_slanted_wall() {
        const BLOCK_M: f32 = 4.0;
        const FACE_Y: f32 = 3.0;
        /// The face turned 30 degrees.
        const TURN: f32 = std::f32::consts::FRAC_PI_6;
        /// 1.5 s: the slide keeps the keys' speed, and the body stays on the face's length.
        const RECORDS: usize = 45;
        let ground = blocks(&[Block {
            face: [0.0, FACE_Y],
            turn: TURN,
            half_width_m: WALL_HALF_WIDTH_M * 2.0,
            half_depth_m: WALL_HALF_DEPTH_M,
            bottom_m: 0.0,
            top_m: BLOCK_M,
        }]);
        let mut character = Character::new(origin());
        for _ in 0..RECORDS {
            character.step(input(1, 0), &ground, SEA);
        }
        let at = character.position();
        // The face's outward normal is (sin, -cos) of the turn. The probe reaches a capsule
        // ahead along the motion, so the body stops a capsule short of the face along the
        // keys' north: radius × cos(turn) off it.
        let (sin, cos) = TURN.sin_cos();
        let off_face = at.x * sin - (at.y - FACE_Y) * cos;
        assert!(off_face >= PLAYER_RADIUS_M * cos - CLOSE, "{at:?}");
        // A record moves at the speed of the record before, so the slide builds one record
        // later than the push into the face.
        assert!(at.x > 0.5, "it slid east along the face: {at:?}");
    }

    #[test]
    fn a_body_sliding_along_a_ledge_looks_for_its_climb_along_its_keys() {
        // Live 2026-12-09 20:38 and 20:40 UTC (records 5419 and 7756): the server's body met a ledge about
        // 1.6 m high first and slid along it. Its detection looked along the slide and found no
        // mantle; the client mantled into the face along its keys.
        const LEDGE_M: f32 = 1.6;
        const FACE_Y: f32 = 3.0;
        /// The face turned 30 degrees.
        const TURN: f32 = std::f32::consts::FRAC_PI_6;
        const KEYS_WAY: [f32; 2] = [0.0, 1.0];
        const RECORDS: usize = 90;
        const SLID_RECORDS: usize = 2;
        let ground = walled(LEDGE_M, FACE_Y, TURN);
        let along = |way: [f32; 2], other: [f32; 2]| way[0] * other[0] + way[1] * other[1];
        for forward in devices(1, 0, |_| ()) {
            let mut character = Character::new(origin());
            // The first record of the slide still holds the way to the face; the second goes
            // along it.
            let mut slid_records = 0;
            for _ in 0..RECORDS {
                character.step(forward, &ground, SEA);
                slid_records = if character.wall_slid {
                    slid_records + 1
                } else {
                    0
                };
                if slid_records == SLID_RECORDS {
                    break;
                }
            }
            assert!(character.wall_slid, "{forward:?} slid along the face");
            assert!(
                along(character.heading(), KEYS_WAY) < 1.0 - CLOSE,
                "{forward:?} moves along the face: {:?}",
                character.heading()
            );
            assert!(
                (along(character.traversal_way(), KEYS_WAY) - 1.0).abs() < CLOSE,
                "{forward:?} looks along its keys: {:?}",
                character.traversal_way()
            );
            let at = character.position();
            assert!(
                TraversalFacts::ahead(&ground, at, character.traversal_way())
                    .mantle
                    .is_some(),
                "{forward:?} finds the ledge along its keys"
            );
            assert!(
                TraversalFacts::ahead(&ground, at, character.heading())
                    .mantle
                    .is_none(),
                "{forward:?} finds none along the slide"
            );
            character.set_traversal(Some(Traversal::Mantle), TraversalClip::MantleLow);
            character.step(forward, &ground, SEA);
            traverse(&mut character, forward, &ground);
            let on_top = character.position();
            assert!(
                (on_top.z - LEDGE_M).abs() < CLOSE,
                "{forward:?} on the top: {on_top:?}"
            );
            assert!(
                (on_top.x - at.x).abs() < CLOSE && on_top.y > at.y,
                "{forward:?} climbed along its keys: {at:?} to {on_top:?}"
            );
        }
    }

    #[test]
    fn a_slide_into_a_corner_goes_as_far_as_is_free() {
        // Move physics study 2026-11-21, `mb-pirateplan` 164.9 s: a body that met two faces at
        // once walked on along them as far as it was free. A face north at y 1 and one east at
        // x 1: the capsule's radius keeps its middle 0.41 m off each.
        const FACE_M: f32 = 1.0;
        const TALL_M: f32 = 3.0;
        let ground = blocks(&[
            Block {
                face: [0.0, FACE_M],
                turn: 0.0,
                half_width_m: WALL_HALF_WIDTH_M,
                half_depth_m: WALL_HALF_DEPTH_M,
                bottom_m: 0.0,
                top_m: TALL_M,
            },
            Block {
                face: [FACE_M, 0.0],
                turn: -std::f32::consts::FRAC_PI_2,
                half_width_m: WALL_HALF_WIDTH_M,
                half_depth_m: WALL_HALF_DEPTH_M,
                bottom_m: 0.0,
                top_m: TALL_M,
            },
        ]);
        let from = Position {
            x: 0.3,
            y: 0.3,
            z: 0.0,
        };
        let to = Position {
            x: 0.9,
            y: 0.7,
            z: 0.0,
        };
        let at = slide_along_solids(&ground, from, to, CapsuleShape::Default, None).end;
        let corner = FACE_M - PLAYER_RADIUS_M;
        assert!(
            (at.x - corner).abs() < CLOSE && (at.y - corner).abs() < CLOSE,
            "{at:?}"
        );
    }

    /// The records of 1.5 s, the time the glide tests walk.
    const GLIDE_RECORDS: u32 = 45;

    /// Walks a body from `start` on the forward key with camera yaw `yaw` for
    /// [`GLIDE_RECORDS`], checking that its capsule fits after each record, and gives its
    /// place.
    fn glide(ground: &impl Ground, start: Position, yaw: f32) -> Position {
        let mut character = Character::new(start);
        for _ in 0..GLIDE_RECORDS {
            character.step(CharacterInput { yaw, ..input(1, 0) }, ground, SEA);
            assert!(
                capsule_fits(ground, character.position(), CapsuleShape::Default),
                "in the solid at {:?}",
                character.position()
            );
        }
        character.position()
    }

    /// The owner's report 2026-12-14: our bodies stood at railings, fences, crates and posts
    /// that the client glides along. A post 0.2 m wide, met 0.15 m off its middle, turns the
    /// body round its side and lets it run on.
    #[test]
    fn a_body_walking_into_a_post_off_its_middle_glides_round_it() {
        const POST_HALF_M: f32 = 0.1;
        const POST_Y: f32 = 2.0;
        const TALL_M: f32 = 2.0;
        const OFF_MIDDLE_M: f32 = 0.15;
        /// Past the post by more than a body.
        const PAST_Y: f32 = 4.0;
        let post = blocks(&[Block {
            face: [0.0, POST_Y],
            turn: 0.0,
            half_width_m: POST_HALF_M,
            half_depth_m: POST_HALF_M,
            bottom_m: 0.0,
            top_m: TALL_M,
        }]);
        let start = Position {
            x: OFF_MIDDLE_M,
            ..origin()
        };
        let at = glide(&post, start, 0.0);
        assert!(at.y > PAST_Y && at.x > OFF_MIDDLE_M, "{at:?}");
    }

    /// Live 2026-12-13 and 2026-12-14, the Prydwen stair railing and a town railing: ours stood
    /// for up to 26 records with the keys held at a slant into a railing. A body run 30° into a
    /// rail 0.06 m thick slides along it at the share of its speed along the rail.
    #[test]
    fn a_body_running_at_a_slant_into_a_thin_rail_glides_along_it() {
        const RAIL_Y: f32 = 1.0;
        const RAIL_HALF_DEPTH_M: f32 = 0.03;
        const RAIL_TOP_M: f32 = 1.1;
        /// 30° east of north.
        const SLANT_YAW: f32 = -std::f32::consts::FRAC_PI_6;
        /// Along the rail: half of a free 1.5 s run's 8.25 m, less the speed-up.
        const ALONG_M: f32 = 3.5;
        let rail = blocks(&[Block {
            face: [0.0, RAIL_Y],
            turn: 0.0,
            half_width_m: WALL_HALF_WIDTH_M * 2.0,
            half_depth_m: RAIL_HALF_DEPTH_M,
            bottom_m: 0.0,
            top_m: RAIL_TOP_M,
        }]);
        let at = glide(&rail, origin(), SLANT_YAW);
        assert!(
            at.x > ALONG_M && at.y <= RAIL_Y - PLAYER_RADIUS_M + CLOSE,
            "{at:?}"
        );
    }

    #[test]
    fn a_strafe_slides_along_a_crate_it_does_not_climb_with_keyboard_and_controller() {
        // Live 2026-12-03 17:33:04 UTC, a loot crate 0.50 m high (sim player record 8785):
        // strafing into it with a side key and the weapon drawn, the client stayed on the ground
        // and moved along the crate. A pad's stick runs where it points: its way meets the turned
        // face at a slant, where a side sample of the step-up's standing space lies off the crate,
        // so it slides along the face too.
        const CRATE_M: f32 = 0.5;
        const FACE_Y: f32 = 1.0;
        /// The face turned 30 degrees clockwise: it comes south as it goes east.
        const TURN: f32 = -std::f32::consts::FRAC_PI_6;
        // The east end of the face, turned.
        let face_end_x = WALL_HALF_WIDTH_M * TURN.cos();
        let ground = walled(CRATE_M, FACE_Y, TURN);
        for strafe in devices(0, 1, |_| ()) {
            let mut character = Character::new(origin());
            character.set_faces_camera(true);
            for _ in 0..SETTLE {
                character.step(strafe, &ground, SEA);
                let at = character.position();
                assert!(at.z.abs() < CLOSE, "{strafe:?} stays on the ground: {at:?}");
            }
            let at = character.position();
            assert!(
                at.x > face_end_x,
                "{strafe:?} went on past the crate: {at:?}"
            );
            // Along the face from where it met it, 1/tan(30°) m east, to its end.
            let along_face_m = face_end_x - FACE_Y / TURN.tan().abs();
            assert!(
                at.y < -along_face_m * TURN.tan().abs() + CLOSE.sqrt(),
                "{strafe:?} slid south along the face, not through the crate: {at:?}"
            );
        }
    }

    #[test]
    fn a_box_too_high_to_step_up_stops_the_body_short_of_it_with_keyboard_and_controller() {
        // Rubber1 log 2026-12-03 18:56:17 (sim record 2038): a box 1.06 m high that a body
        // walked into facing it held the body's feet 1.04 m under its top, where the client
        // stood beside it.
        const BOX_M: f32 = 1.06;
        const FACE_Y: f32 = 3.0;
        let ground = walled(BOX_M, FACE_Y, 0.0);
        for forward in devices(1, 0, |_| ()) {
            let mut character = Character::new(origin());
            for _ in 0..SETTLE {
                character.step(forward, &ground, SEA);
                let at = character.position();
                assert!(
                    at.z.abs() < CLOSE,
                    "{forward:?} stays on the ground: {at:?}"
                );
                assert!(at.y < FACE_Y, "{forward:?} stays out of the box: {at:?}");
            }
        }
    }

    #[test]
    fn a_table_top_too_high_to_step_up_stops_the_body_with_keyboard_and_controller() {
        // Live 2026-12-09 17:12 UTC (an iron supply cart): a table top 0.77 m over the feet,
        // with open space under it, stopped the client; ours walked on under it. A top from
        // 0.70 to 0.77 m whose south edge runs along y = 3.
        const UNDERSIDE_M: f32 = 0.70;
        const TOP_M: f32 = 0.77;
        const FACE_Y: f32 = 3.0;
        let ground = blocks(&[Block {
            face: [0.0, FACE_Y],
            turn: 0.0,
            half_width_m: WALL_HALF_WIDTH_M,
            half_depth_m: WALL_HALF_DEPTH_M,
            bottom_m: UNDERSIDE_M,
            top_m: TOP_M,
        }]);
        for forward in devices(1, 0, |_| ()) {
            let mut character = Character::new(origin());
            for _ in 0..SETTLE {
                character.step(forward, &ground, SEA);
                let at = character.position();
                assert!(
                    at.z.abs() < CLOSE,
                    "{forward:?} stays on the ground: {at:?}"
                );
                assert!(
                    at.y < FACE_Y,
                    "{forward:?} stays out from under the table: {at:?}"
                );
            }
        }
    }

    #[test]
    fn a_jump_against_a_rail_over_a_deck_starts_from_the_deck_with_keyboard_and_controller() {
        // Live 2026-12-09 17:12:44 UTC (player record 7312, a deck ramp 1.78 m over the
        // terrain): our level reads a rail top 0.98 m over the feet across 0.17 m of the path,
        // with the ramp under it and the ramp's edge 0.2 m past it. The client stayed on the ramp
        // and its jump rose 0.87 m; ours walked on under the rail (its body held 109.84 m at
        // records 7309 to 7311 over floors of 110.83 and 110.67 m), off the edge, and the jump
        // key of 7312 found it falling. The rail's underside is Unknown: this one stands over the
        // face probe, so the body meets no face, as ours met none.
        const DECK_M: f32 = 1.78;
        const RAIL_FACE_Y: f32 = 3.0;
        const RAIL_DEPTH_M: f32 = 0.17;
        const RAIL_UNDERSIDE_M: f32 = 0.70;
        const RAIL_TOP_M: f32 = 0.98;
        const DECK_PAST_RAIL_M: f32 = 0.2;
        let deck_north_y = RAIL_FACE_Y + RAIL_DEPTH_M + DECK_PAST_RAIL_M;
        let deck_south_y = -WALL_HALF_WIDTH_M;
        let ground = blocks(&[
            Block {
                face: [0.0, deck_south_y],
                turn: 0.0,
                half_width_m: WALL_HALF_WIDTH_M,
                half_depth_m: (deck_north_y - deck_south_y) / 2.0,
                bottom_m: 0.0,
                top_m: DECK_M,
            },
            Block {
                face: [0.0, RAIL_FACE_Y],
                turn: 0.0,
                half_width_m: WALL_HALF_WIDTH_M,
                half_depth_m: RAIL_DEPTH_M / 2.0,
                bottom_m: DECK_M + RAIL_UNDERSIDE_M,
                top_m: DECK_M + RAIL_TOP_M,
            },
        ]);
        let on_the_deck = Position {
            z: DECK_M,
            ..origin()
        };
        for (forward, jump_press) in
            devices(1, 0, |_| ())
                .into_iter()
                .zip(devices(1, 0, |intent| intent.jump = true))
        {
            let mut character = Character::new(on_the_deck);
            for _ in 0..SETTLE {
                character.step(forward, &ground, SEA);
                let at = character.position();
                assert!(
                    character.is_grounded() && (at.z - DECK_M).abs() < CLOSE,
                    "{forward:?} stays on the deck: {at:?}"
                );
                assert!(
                    at.y < RAIL_FACE_Y,
                    "{forward:?} stays out from under the rail: {at:?}"
                );
            }
            character.step(jump_press, &ground, SEA);
            assert!(
                character.is_jumping(),
                "{jump_press:?} starts a jump from the deck: {:?}",
                character.position()
            );
        }
    }

    #[test]
    fn a_top_beside_the_path_is_no_wall() {
        // The rocks beside the beach path stand 1.1 to 1.2 m over the sand (run 15); the floor
        // search reads a top a crack's width beside the feet. A rock whose side runs 0.05 m east
        // of the path, from 5 m south to 5 m north of the start.
        const ROCK_M: f32 = 1.15;
        const SIDE_X: f32 = 0.05;
        const HALF_LENGTH_M: f32 = 5.0;
        let ground = blocks(&[Block {
            face: [SIDE_X + WALL_HALF_WIDTH_M, -HALF_LENGTH_M],
            turn: 0.0,
            half_width_m: WALL_HALF_WIDTH_M,
            half_depth_m: HALF_LENGTH_M,
            bottom_m: 0.0,
            top_m: ROCK_M,
        }]);
        assert!(
            ground
                .floor_at(0.0, 0.0, 0.0)
                .is_some_and(|floor| (floor - ROCK_M).abs() < CLOSE),
            "the floor search reads the rock's top beside the path"
        );
        let mut character = Character::new(origin());
        for _ in 0..SETTLE {
            character.step(input(1, 0), &ground, SEA);
            let at = character.position();
            assert!(at.z.abs() < CLOSE, "it stays on the sand: {at:?}");
        }
        assert!(
            character.position().y > HALF_LENGTH_M,
            "it passed the rock: {:?}",
            character.position()
        );
    }

    #[test]
    fn the_automatic_step_up_takes_a_crate_only_where_its_top_holds_the_body_with_keyboard_and_controller()
     {
        // Live 2026-12-03 17:33 UTC (client trace `ownaction-body-20261203b` lines 8743 to
        // 8754): facing a loot crate 0.5 m high a capsule off its face, with the crate's end
        // about 0.2 m to its side, the client did not step up. A crate 1.6 m wide and 0.9 m deep
        // whose end lies 0.15 m east of the path (past the floor search's crack reach from the
        // standing space's side sample), and the same crate met at its middle.
        const CRATE_M: f32 = 0.5;
        const FACE_Y: f32 = 1.0;
        const HALF_WIDTH_M: f32 = 0.8;
        const HALF_DEPTH_M: f32 = 0.45;
        const END_X: f32 = 0.15;
        let middle_x = END_X - HALF_WIDTH_M;
        let ground = blocks(&[Block {
            face: [middle_x, FACE_Y],
            turn: 0.0,
            half_width_m: HALF_WIDTH_M,
            half_depth_m: HALF_DEPTH_M,
            bottom_m: 0.0,
            top_m: CRATE_M,
        }]);
        for forward in devices(1, 0, |_| ()) {
            let mut near_end = Character::new(origin());
            let mut at_middle = Character::new(Position {
                x: middle_x,
                ..origin()
            });
            let mut on_it = false;
            for _ in 0..SETTLE {
                near_end.step(forward, &ground, SEA);
                at_middle.step(forward, &ground, SEA);
                let at = near_end.position();
                assert!(
                    at.z.abs() < CLOSE && at.y < FACE_Y,
                    "{forward:?} near the end stays on the ground before it: {at:?}"
                );
                on_it |= (at_middle.position().z - CRATE_M).abs() < CLOSE;
            }
            assert!(on_it, "{forward:?} at the middle steps onto it");
        }
    }

    #[test]
    fn a_capsule_fits_where_no_roof_beam_or_lintel_crosses_it() {
        // The capsules stand 1.62 m (standing), 1.16 m (crouching), 0.84 m (prone) and 2.82 m
        // (mounted) high; their middle lines end 1.21, 0.75, 0.43 and 2.41 m up.
        let feet = origin();
        /// A slab over the feet, from `bottom_m` to `top_m`, from `south_m` to `north_m` of them.
        fn slab(bottom_m: f32, top_m: f32, south_m: f32, north_m: f32) -> Block {
            Block {
                face: [0.0, south_m],
                turn: 0.0,
                half_width_m: WALL_HALF_WIDTH_M,
                half_depth_m: (north_m - south_m) / 2.0,
                bottom_m,
                top_m,
            }
        }
        /// Whether each shape fits at `at` ([`CapsuleShape::ALL`]).
        fn fits(ground: &dyn Ground, at: Position) -> [bool; 4] {
            CapsuleShape::ALL.map(|shape| capsule_fits(ground, at, shape))
        }
        let open = walled(WALL_HEIGHT_M, WALL_HALF_WIDTH_M, 0.0);
        assert_eq!(fits(&open, feet), [true; 4], "in the open");
        let roof = blocks(&[slab(1.2, 1.5, -1.0, 1.0)]);
        assert_eq!(
            fits(&roof, feet),
            [false, true, true, false],
            "a roof 1.2 m up"
        );
        // A beam beside the middle line: it crosses the standing capsule and misses the
        // crouching one's top sphere (0.43 m off its middle at the beam's lower edge).
        let beam = blocks(&[slab(1.1, 1.4, 0.25, 0.5)]);
        assert_eq!(
            fits(&beam, feet),
            [false, true, true, false],
            "a beam 1.1 m up"
        );
        let lintel = blocks(&[slab(2.0, 2.3, -0.5, 0.5)]);
        assert_eq!(
            fits(&lintel, feet),
            [true, true, true, false],
            "a lintel 2.0 m up"
        );
        // Against a wall the slide stopped it at, the wall is not in the capsule. A wall inside
        // the radius crosses its round bottom.
        let wall_against = walled(4.0, PLAYER_RADIUS_M, 0.0);
        assert_eq!(fits(&wall_against, feet), [true; 4], "against a wall");
        let wall_in = walled(4.0, 0.3, 0.0);
        assert_eq!(
            fits(&wall_in, feet),
            [false; 4],
            "a wall in the round bottom"
        );
    }

    #[test]
    fn a_landing_stands_on_the_nearest_dry_floor_with_room_for_the_body() {
        /// A sea far under the ground, and one over it.
        const SEA_UNDER_M: f32 = -100.0;
        const SEA_OVER_M: f32 = 1.0;
        /// A trunk 1 m across and 6 m high round the asked place.
        const TRUNK_HALF_M: f32 = 0.5;
        const TRUNK_TOP_M: f32 = 6.0;
        let asked = origin();
        let open = crate::test_support::FlatGround(0.0);
        assert_eq!(
            landing_place(&open, asked, SEA_UNDER_M),
            Some(asked),
            "open ground"
        );
        assert_eq!(
            landing_place(&open, asked, SEA_OVER_M),
            None,
            "all under the sea"
        );
        let trunk = blocks(&[Block {
            face: [0.0, -TRUNK_HALF_M],
            turn: 0.0,
            half_width_m: TRUNK_HALF_M,
            half_depth_m: TRUNK_HALF_M,
            bottom_m: 0.0,
            top_m: TRUNK_TOP_M,
        }]);
        let landed = landing_place(&trunk, asked, SEA_UNDER_M).expect("a free floor");
        assert!(capsule_fits(&trunk, landed, CapsuleShape::Default));
        assert!(
            landed.x.abs().max(landed.y.abs()) > TRUNK_HALF_M,
            "out of the trunk: {landed:?}"
        );
        assert!(
            landed.horizontal_distance(asked) <= 2.0 * LANDING_STEP_M,
            "the nearest ring: {landed:?}"
        );
    }

    /// `ConfigMountRiding_0` (`javelindata_mount_movement`): the run and walk of each surface,
    /// the slow walk, the rates, the turn rates of the road and the dash scalers.
    fn riding_paces() -> MountPaces {
        let pace = |run_mps, walk_mps| MountPace {
            run_mps,
            walk_mps,
            slow_walk_mps: 2.0,
            acceleration_mps2: 13.5,
            deceleration_mps2: 9.0,
            walk_acceleration_mps2: 13.5,
            walk_deceleration_mps2: 12.0,
            turn: MountTurn {
                speeds_mps: RIDING_TURN_SPEEDS_MPS,
                rates: RIDING_TURN_RATES,
            },
            turn_gamepad: MountTurn {
                speeds_mps: RIDING_TURN_SPEEDS_MPS,
                rates: RIDING_TURN_RATES_GAMEPAD,
            },
            walk_turn_rate: RIDING_WALK_TURN_RATE,
        };
        MountPaces {
            on_road: pace(9.25, 6.3),
            off_road: pace(7.0, 5.5),
            very_shallow_water: pace(6.65, 5.5),
            shallow_water: pace(5.55, 5.0),
            deep_water: pace(4.8, 2.5),
            dash_speed_scale: 1.12,
            dash_acceleration_scale: 1.15,
        }
    }

    /// Flat ground at height 0 that is road everywhere.
    struct WholeRoad;

    impl Ground for WholeRoad {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(0.0)
        }

        fn road_share(&self, _: f32, _: f32) -> f32 {
            1.0
        }
    }

    fn ride(rider: &mut Character, intent: Intent, ground: &impl Ground, sea_level_m: f32) {
        for _ in 0..60 {
            rider.step(
                CharacterInput {
                    intent,
                    yaw: 0.0,
                    dt_s: DT,
                },
                ground,
                sea_level_m,
            );
        }
    }

    /// `MountNav`'s facing entry (`playeractions_mount.actionlist`: `UseMountTurnRate` 2,
    /// exponential, `ForceTurnAwayFromCameraAngleTolerance` 10) toward the input way `way`, read
    /// on a game pad when `gamepad`.
    fn mount_facing(way: [f32; 2], gamepad: bool, reversed: bool) -> BodyFacing {
        BodyFacing {
            turn_rate: 0.0,
            exponential: true,
            aim: FacingAim::Input {
                way,
                repeat_initial_input: false,
                force_left_above_deg: FORCE_LEFT_DEG,
                turn_away_tolerance_deg: MOUNT_NAV_TURN_AWAY_DEG,
                mount: Some(MountFacing { gamepad, reversed }),
            },
            activity: (0, 0, 0),
        }
    }

    /// `MountNav`'s `ForceTurnAwayFromCameraAngleTolerance`, degrees.
    const MOUNT_NAV_TURN_AWAY_DEG: f32 = 10.0;
    /// The share of the angle left that a turn rate turns in one record of [`DT`].
    fn record_share(rate: f32) -> f32 {
        1.0 - (1.0 - rate).powf(DT * EXPONENTIAL_TURN_FRAME_RATE)
    }

    /// The rate of `rates` at `speed_mps` between the mid and max speeds of the riding row.
    fn rate_between_mid_and_max(rates: [f32; 3], speed_mps: f32) -> f32 {
        let [_, mid, max] = RIDING_TURN_SPEEDS_MPS;
        rates[1] + (rates[2] - rates[1]) * (speed_mps - mid) / (max - mid)
    }

    /// A rider at its run turns toward the camera's way at its mount's rate for its speed, the
    /// keys' rates with keys and the game pad's with a pad, and runs where it faces. Live
    /// 2026-12-11 (sim-2, client trace `ownaction-body-20261211a`, record 29380): at 8.8 m/s the
    /// client's horse turned 4.2 degrees of a 44.9 degree gap in one record; the server's body
    /// took the camera's way at once and pulled the client back up to 1.25 m.
    #[test]
    fn a_rider_turns_at_its_mount_s_rate_with_keys_and_with_a_pad() {
        const CAMERA_YAW: f32 = std::f32::consts::FRAC_PI_2;
        const TURN_RECORDS: usize = 150;
        const CLOSE_RAD: f32 = 1e-3;
        for (gamepad, rates) in [
            (false, RIDING_TURN_RATES),
            (true, RIDING_TURN_RATES_GAMEPAD),
        ] {
            let what = if gamepad { "pad" } else { "keys" };
            let forward = Intent {
                forward: 1,
                ..Intent::default()
            };
            let keys = if gamepad {
                forward.with_stick(Some(KEY_FORWARD))
            } else {
                forward
            };
            let mut rider = Character::new(origin());
            rider.mount(riding_paces());
            rider.set_action_motion(facing(mount_facing(KEY_FORWARD, gamepad, false)));
            ride(&mut rider, keys, &WholeRoad, SEA);
            let speed = rider.velocity()[1];
            assert!(
                speed > RIDING_TURN_SPEEDS_MPS[1],
                "{what}: at its run, {speed}"
            );
            let (turned_keys, yaw) = keys.toward_stick(CAMERA_YAW);
            let turned = CharacterInput {
                intent: turned_keys,
                yaw,
                dt_s: DT,
            };
            rider.step(turned, &WholeRoad, SEA);
            let expected = CAMERA_YAW * record_share(rate_between_mid_and_max(rates, speed));
            let first = rider.body_yaw.expect("a yaw");
            assert!(
                (first - expected).abs() < CLOSE_RAD,
                "{what}: one record turns {first}, the mount's rate {expected}"
            );
            for _ in 0..TURN_RECORDS {
                rider.step(turned, &WholeRoad, SEA);
            }
            let settled = rider.body_yaw.expect("a yaw");
            let [x, y] = rider.velocity();
            assert!(
                (settled - CAMERA_YAW).abs() < CLOSE_RAD,
                "{what}: it faces the camera's way, {settled}"
            );
            assert!(
                ((-x).atan2(y) - CAMERA_YAW).abs() < CLOSE_RAD,
                "{what}: it runs where it faces"
            );
        }
    }

    /// A body on foot with a mount's facing entry does not turn (`FUN_142b27320` gives 0 with no
    /// mount), and the walk turns at the walk's rate.
    #[test]
    fn a_mount_facing_turns_nothing_on_foot_and_the_walk_s_rate_on_the_walk() {
        const CAMERA_YAW: f32 = 1.0;
        let forward = CharacterInput {
            yaw: CAMERA_YAW,
            ..input(1, 0)
        };
        let mut walker = Character::new(origin());
        walker.set_action_motion(facing(mount_facing(KEY_FORWARD, false, false)));
        walker.step(input(1, 0), &Flat, SEA);
        walker.step(forward, &Flat, SEA);
        assert!(walker.body_yaw.expect("a yaw").abs() < CLOSE, "on foot");
        let mut rider = Character::new(origin());
        rider.mount(riding_paces());
        rider.set_action_motion(facing(mount_facing(KEY_FORWARD, false, false)));
        let walking = CharacterInput {
            intent: Intent {
                walk: true,
                ..forward.intent
            },
            ..forward
        };
        rider.step(input(1, 0), &WholeRoad, SEA);
        rider.step(walking, &WholeRoad, SEA);
        let yaw = rider.body_yaw.expect("a yaw");
        let expected = CAMERA_YAW * record_share(RIDING_WALK_TURN_RATE);
        assert!((yaw - expected).abs() < CLOSE, "walk: {yaw}, {expected}");
    }

    /// `MountNavBack` (`IsBackwardsMountMovement` with `UseMountTurnRate` 2) turns the body away
    /// from the back key's way: toward the camera's way, not round to face the camera.
    #[test]
    fn a_backwards_mount_faces_away_from_its_back_way() {
        const CAMERA_YAW: f32 = 0.5;
        const BACK: [f32; 2] = [0.0, -1.0];
        let enter = FacingEnter {
            activity: (0, 0, 0),
            way: BACK,
            camera_forward: yaw_axes(CAMERA_YAW).0,
        };
        let mut reversed = mount_facing(BACK, false, true);
        reversed.turn_rate = RIDING_TURN_RATES[0];
        let yaw = facing_step(0.0, &reversed, CAMERA_YAW, &enter, DT);
        let expected = CAMERA_YAW * record_share(RIDING_TURN_RATES[0]);
        assert!(
            (yaw - expected).abs() < CLOSE,
            "reversed: {yaw}, {expected}"
        );
        let mut forward = mount_facing(BACK, false, false);
        forward.turn_rate = RIDING_TURN_RATES[0];
        let toward_back = facing_step(0.0, &forward, CAMERA_YAW, &enter, DT);
        assert!(
            toward_back < 0.0,
            "not reversed: toward the back way, {toward_back}"
        );
    }

    /// `ForceTurnAwayFromCameraAngleTolerance`: a body more than a right angle and at most the
    /// tolerance past it from the camera's way turns toward the camera's side, even where the
    /// target lies the other way round; outside that band the target's side turns it.
    #[test]
    fn a_mount_past_a_right_angle_from_the_camera_turns_toward_its_side() {
        const BACK: [f32; 2] = [0.0, -1.0];
        let in_band = -95_f32.to_radians();
        let past_band = -120_f32.to_radians();
        let enter = FacingEnter {
            activity: (0, 0, 0),
            way: BACK,
            camera_forward: KEY_FORWARD,
        };
        let mut facing = mount_facing(BACK, false, false);
        facing.turn_rate = RIDING_TURN_RATES[0];
        let banded = facing_step(in_band, &facing, 0.0, &enter, DT);
        assert!(
            banded > in_band,
            "in the band: toward the camera's side, {banded}"
        );
        let free = facing_step(past_band, &facing, 0.0, &enter, DT);
        assert!(free < past_band, "past the band: toward the target, {free}");
        if let FacingAim::Input {
            ref mut turn_away_tolerance_deg,
            ..
        } = facing.aim
        {
            *turn_away_tolerance_deg = 0.0;
        }
        let no_band = facing_step(in_band, &facing, 0.0, &enter, DT);
        assert!(
            no_band < in_band,
            "no tolerance: toward the target, {no_band}"
        );
    }

    #[test]
    fn a_rider_moves_at_its_mount_s_speeds() {
        let paces = riding_paces();
        let forward = Intent {
            forward: 1,
            ..Intent::default()
        };
        let walk = Intent {
            walk: true,
            ..forward
        };
        let speed = |rider: &Character| rider.velocity()[1];
        let mut rider = Character::new(origin());
        rider.mount(paces);
        assert!(rider.is_mounted());
        ride(&mut rider, forward, &Flat, SEA);
        assert!((speed(&rider) - paces.off_road.run_mps).abs() < CLOSE);
        ride(&mut rider, forward, &WholeRoad, SEA);
        assert!((speed(&rider) - paces.on_road.run_mps).abs() < CLOSE);
        rider.set_mount_dash(true);
        ride(&mut rider, forward, &WholeRoad, SEA);
        let dash = paces.on_road.run_mps * paces.dash_speed_scale;
        assert!((speed(&rider) - dash).abs() < CLOSE);
        rider.set_mount_dash(false);
        ride(&mut rider, walk, &WholeRoad, SEA);
        assert!((speed(&rider) - paces.on_road.walk_mps).abs() < CLOSE);
        rider.set_mount_slow_walk(true);
        ride(&mut rider, walk, &WholeRoad, SEA);
        assert!((speed(&rider) - paces.on_road.slow_walk_mps).abs() < CLOSE);
        rider.dismount();
        assert!(!rider.is_mounted());
        ride(&mut rider, forward, &Flat, SEA);
        assert!((speed(&rider) - SPRINT_SPEED_MPS).abs() < CLOSE);
    }

    /// Flat ground at height 0 that is road up to `edge_y` and off the roads after it.
    struct RoadEnd {
        edge_y: f32,
    }

    impl Ground for RoadEnd {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(0.0)
        }

        fn road_share(&self, _: f32, y: f32) -> f32 {
            if y < self.edge_y { 1.0 } else { 0.0 }
        }
    }

    /// One input record of a rider on `ground` with the forward key.
    fn ride_forward(rider: &mut Character, ground: &impl Ground) {
        rider.step(
            CharacterInput {
                intent: Intent {
                    forward: 1,
                    ..Intent::default()
                },
                yaw: 0.0,
                dt_s: DT,
            },
            ground,
            SEA,
        );
    }

    /// The run the mount's speeds ask for now.
    fn mount_run(rider: &Character) -> f32 {
        rider.mount.expect("on a mount").pace.run_mps
    }

    #[test]
    fn a_mount_holds_its_road_speed_past_a_road_edge_then_eases_off() {
        const EDGE_Y: f32 = 30.0;
        const HOLD_STEPS: usize = 30;
        const HALF_EASE_STEPS: usize = 45;
        const EASE_END_STEPS: usize = 60;
        const AFTER_STEPS: usize = 90;
        // One record of the eased target falls 0.075 m/s; the body follows within a record.
        const FOLLOW_MPS: f32 = 0.1;
        let paces = riding_paces();
        let on_road = paces.on_road.run_mps;
        let off_road = paces.off_road.run_mps;
        let ground = RoadEnd { edge_y: EDGE_Y };
        let mut rider = Character::new(origin());
        rider.mount(paces);
        while rider.position().y < EDGE_Y {
            ride_forward(&mut rider, &ground);
        }
        assert!((rider.velocity()[1] - on_road).abs() < CLOSE, "on the road");
        // A record reads the surface where it starts: the one after the crossing is 0 s off road.
        let mut curve = Vec::new();
        while curve.len() <= AFTER_STEPS {
            ride_forward(&mut rider, &ground);
            curve.push((mount_run(&rider), rider.velocity()[1]));
        }
        for (step, (run, speed)) in curve.iter().enumerate().take(HOLD_STEPS + 1) {
            assert!((run - on_road).abs() < CLOSE, "held at {step}: {run}");
            assert!((speed - on_road).abs() < CLOSE, "held at {step}: {speed}");
        }
        let half = f32::midpoint(on_road, off_road);
        assert!(
            (curve[HALF_EASE_STEPS].0 - half).abs() < CLOSE,
            "half eased"
        );
        for pair in curve[HOLD_STEPS..=EASE_END_STEPS].windows(2) {
            assert!(pair[1].0 < pair[0].0, "eases down: {pair:?}");
        }
        for (step, (run, speed)) in curve.iter().enumerate().skip(HOLD_STEPS) {
            assert!(
                speed - run < FOLLOW_MPS,
                "follows at {step}: {speed} to {run}"
            );
        }
        for (step, (run, _)) in curve.iter().enumerate().skip(EASE_END_STEPS) {
            assert!((run - off_road).abs() < CLOSE, "off road at {step}: {run}");
        }
        assert!(
            (curve[AFTER_STEPS].1 - off_road).abs() < CLOSE,
            "off road speed"
        );
    }

    #[test]
    fn a_mount_takes_the_road_speed_at_once_and_water_ends_the_hold() {
        // The water 0.5 m over the feet is very shallow.
        const VERY_SHALLOW_SEA_M: f32 = 0.5;
        let paces = riding_paces();
        let mut rider = Character::new(origin());
        rider.mount(paces);
        ride_forward(&mut rider, &Flat);
        assert!((mount_run(&rider) - paces.off_road.run_mps).abs() < CLOSE);
        ride_forward(&mut rider, &WholeRoad);
        assert!(
            (mount_run(&rider) - paces.on_road.run_mps).abs() < CLOSE,
            "road at once"
        );
        ride_forward(&mut rider, &Flat);
        assert!(
            (mount_run(&rider) - paces.on_road.run_mps).abs() < CLOSE,
            "held"
        );
        rider.step(
            CharacterInput {
                intent: Intent::default(),
                yaw: 0.0,
                dt_s: DT,
            },
            &Flat,
            VERY_SHALLOW_SEA_M,
        );
        assert!(
            (mount_run(&rider) - paces.very_shallow_water.run_mps).abs() < CLOSE,
            "water at once"
        );
    }

    #[test]
    fn a_road_hold_goes_on_across_a_sim_handoff() {
        const HELD_STEPS: usize = 15;
        const AFTER_STEPS: usize = 75;
        let paces = riding_paces();
        let mut giver = Character::new(origin());
        giver.mount(paces);
        ride(
            &mut giver,
            Intent {
                forward: 1,
                ..Intent::default()
            },
            &WholeRoad,
            SEA,
        );
        for _ in 0..HELD_STEPS {
            ride_forward(&mut giver, &Flat);
        }
        let bytes = postcard::to_allocvec(&giver).expect("the body encodes");
        let mut taker: Character = postcard::from_bytes(&bytes).expect("the body decodes");
        assert!(
            (mount_run(&taker) - paces.on_road.run_mps).abs() < CLOSE,
            "still held"
        );
        for step in 0..AFTER_STEPS {
            ride_forward(&mut giver, &Flat);
            ride_forward(&mut taker, &Flat);
            assert_eq!(taker.velocity(), giver.velocity(), "record {step}");
            assert_eq!(taker.position(), giver.position(), "record {step}");
        }
        assert!((mount_run(&taker) - paces.off_road.run_mps).abs() < CLOSE);
    }

    #[test]
    fn a_rider_neither_dodges_nor_changes_its_posture() {
        let paces = riding_paces();
        let mut rider = Character::new(origin());
        rider.mount(paces);
        let keys = Intent {
            forward: 1,
            dodge: true,
            crouch_toggle: true,
            prone_toggle: true,
            ..Intent::default()
        };
        rider.step(
            CharacterInput {
                intent: keys,
                yaw: 0.0,
                dt_s: DT,
            },
            &Flat,
            SEA,
        );
        assert_eq!(rider.posture(), Posture::Stand);
        assert!(
            (rider.velocity()[1] - paces.off_road.acceleration_mps2 * DT).abs() < CLOSE,
            "the keys' motion, not a dodge roll"
        );
    }

    #[test]
    fn a_rider_in_water_takes_the_water_s_speeds() {
        let paces = riding_paces();
        let forward = Intent {
            forward: 1,
            ..Intent::default()
        };
        // The water 0.5 m over the feet is very shallow, 1 m shallow (the wade depth 0.895 m).
        const VERY_SHALLOW_SEA_M: f32 = 0.5;
        const SHALLOW_SEA_M: f32 = 1.0;
        let mut rider = Character::new(origin());
        rider.mount(paces);
        ride(&mut rider, forward, &Flat, VERY_SHALLOW_SEA_M);
        assert!((rider.velocity()[1] - paces.very_shallow_water.run_mps).abs() < CLOSE);
        ride(&mut rider, forward, &Flat, SHALLOW_SEA_M);
        assert!((rider.velocity()[1] - paces.shallow_water.run_mps).abs() < CLOSE);
        assert!(!rider.is_swimming());
    }

    #[test]
    fn leaving_back_strafe_for_side_sprint_resets_velocity_and_accelerates_from_rest() {
        // Live 2026-12-05 (`live-20261205a` c=4798 Flail, c=6095 Hatchet, c=9306 Life Staff):
        // releasing S while holding D switches from back-diagonal `Strafe_*` (4.0 m/s) into
        // `Sprint_Start`/`Sprint`, where the client accelerates from rest at 20 m/s²
        // (`0.66 -> 1.33 -> 2.00 m/s`).
        let mut character = Character::new(origin());
        let back_right = CharacterInput {
            intent: Intent {
                forward: -1,
                right: 1,
                ..Intent::default()
            },
            yaw: 0.0,
            dt_s: DT,
        };
        settle(&mut character, back_right);
        let speed_back = character.velocity()[0].hypot(character.velocity()[1]);
        assert!(
            (speed_back - BACK_SPEED_MPS).abs() < CLOSE,
            "settled back-diagonal speed: {speed_back}"
        );
        let pure_right = CharacterInput {
            intent: Intent {
                forward: 0,
                right: 1,
                ..Intent::default()
            },
            yaw: 0.0,
            dt_s: DT,
        };
        character.step(pure_right, &Flat, SEA);
        let after_first = character.velocity()[0].hypot(character.velocity()[1]);
        let expected_first = ACCELERATION_MPS2 * DT;
        assert!(
            (after_first - expected_first).abs() < CLOSE,
            "transition tick resets speed to one accel step ({expected_first}), got {after_first}"
        );
        character.step(pure_right, &Flat, SEA);
        let after_second = character.velocity()[0].hypot(character.velocity()[1]);
        assert!(
            (after_second - 2.0 * expected_first).abs() < CLOSE,
            "second tick accelerates from rest ({}), got {after_second}",
            2.0 * expected_first
        );
    }

    #[test]
    fn drawn_weapon_diagonal_turn_and_immediate_stop_follow_2d_velocity_and_decel() {
        // Live 2026-12-05 (`live-20261205b` c=378..388, c=412, c=4008..4010, c=4023):
        // drawn weapons turn 2D velocity smoothly (`42 m/s²`) and decelerate immediately on key
        // release (`18.5 m/s²` full stop, `25 m/s²` short stop after tick 0) without a 1-tick
        // acceleration overshoot.
        let mut character = Character::new(origin());
        character.set_faces_camera(true);
        let diag = CharacterInput {
            intent: Intent {
                forward: 1,
                right: -1,
                ..Intent::default()
            },
            yaw: 0.0,
            dt_s: DT,
        };
        settle(&mut character, diag);
        let fwd = CharacterInput {
            intent: Intent {
                forward: 1,
                ..Intent::default()
            },
            yaw: 0.0,
            dt_s: DT,
        };
        let before_turn = character.position();
        character.step(fwd, &Flat, SEA);
        let after_turn = character.position();
        let step_v = [
            (after_turn.x - before_turn.x) / DT,
            (after_turn.y - before_turn.y) / DT,
        ];
        // Still retains ~2/3 of leftward velocity (-2.56 m/s) instead of snapping to (0, 5.5).
        assert!(
            step_v[0] < -2.0 && step_v[0] > -3.0 && step_v[1] > 4.2 && step_v[1] < 4.7,
            "2D turn tick 1 expected ~(-2.56, +4.42), got {step_v:?}"
        );
        // Immediate stop on release: speed drops on the very first release tick, not 1 tick late.
        let release = CharacterInput {
            intent: Intent::default(),
            yaw: 0.0,
            dt_s: DT,
        };
        let speed_before = character.velocity()[0].hypot(character.velocity()[1]);
        let before_stop = character.position();
        character.step(release, &Flat, SEA);
        let after_stop = character.position();
        let stop_v = (after_stop.x - before_stop.x).hypot(after_stop.y - before_stop.y) / DT;
        assert!(
            stop_v < speed_before - 0.4,
            "must decelerate immediately on release tick: before={speed_before}, stop_v={stop_v}"
        );
    }

    /// The `TurnRate` of the free sprint (`Sprint_Start` and `Sprint` out of strafe:
    /// `InputRelativeFacing`, exponential; `playeractions_sprint.actionlist`, build 25810808).
    const SPRINT_TURN_RATE: f32 = 0.33;
    /// The constructor's `ForceLeftTurnWhenAngleGreaterThan`, degrees.
    const FORCE_LEFT_DEG: f32 = 162.0;
    /// The input way of a forward key, right and forward.
    const KEY_FORWARD: [f32; 2] = [0.0, 1.0];

    /// An `InputRelativeFacing` entry of `turn_rate` (exponential) toward the input way `way`.
    fn input_facing(turn_rate: f32, way: [f32; 2], repeat_initial_input: bool) -> BodyFacing {
        BodyFacing {
            turn_rate,
            exponential: true,
            aim: FacingAim::Input {
                way,
                repeat_initial_input,
                force_left_above_deg: FORCE_LEFT_DEG,
                turn_away_tolerance_deg: 0.0,
                mount: None,
            },
            activity: (0, 0, 0),
        }
    }

    /// What the runner gives while `facing` turns the body and no clip moves it.
    fn facing(facing: BodyFacing) -> ActionMotion {
        ActionMotion {
            facing: Some(facing),
            ..ActionMotion::default()
        }
    }

    /// The free sprint turns the body a third of the angle to the keys' way (as the camera sees
    /// it) in each 1/30 s and moves it along its facing; `Sprint_Start`'s `180_Input` entry
    /// (`TurnRate` 0, no inputs) does not turn it (`playeractions_sprint.actionlist`, build
    /// 25810808). The former fixed 0.33 a tick for 1.366 s after the start is gone.
    #[test]
    fn a_free_sprint_turns_a_third_a_frame_and_the_180_input_gives_no_turn() {
        const CAMERA_YAW: f32 = 1.0;
        let mut character = side_sprinter();
        character.set_action_motion(facing(input_facing(SPRINT_TURN_RATE, KEY_FORWARD, false)));
        run(&mut character, 10, 1, 0);
        let turned = CharacterInput {
            yaw: CAMERA_YAW,
            ..input(1, 0)
        };
        character.step(turned, &Flat, SEA);
        let yaw = character.body_yaw.expect("a yaw");
        assert!(
            (yaw - CAMERA_YAW * SPRINT_TURN_RATE).abs() < 1e-3,
            "a third of the way: {yaw}"
        );
        for _ in 0..SETTLE {
            character.step(turned, &Flat, SEA);
        }
        let [x, y] = character.velocity();
        assert!(
            ((-x).atan2(y) - CAMERA_YAW).abs() < 1e-3,
            "it runs where it faces"
        );
        character.set_action_motion(facing(input_facing(0.0, [0.0; 2], false)));
        character.step(input(1, 0), &Flat, SEA);
        let held = character.body_yaw.expect("a yaw");
        assert!(
            (held - CAMERA_YAW).abs() < 1e-3,
            "180_Input: no turn, {held}"
        );
    }

    /// One [`facing_step`] of `dt_s` from yaw 0 toward the input way `way` with the camera at
    /// yaw 0.
    fn input_turn(facing: &BodyFacing, way: [f32; 2], dt_s: f32) -> f32 {
        let enter = FacingEnter {
            activity: facing.activity,
            way,
            camera_forward: KEY_FORWARD,
        };
        facing_step(0.0, facing, 0.0, &enter, dt_s)
    }

    /// An exponential rate turns its share of the angle left in each 1/30 s: 0.33 in one frame
    /// of 1/30 s, and the same in two frames of 1/60 s.
    #[test]
    fn facing_step_turns_an_exponential_share_a_thirtieth_of_a_second() {
        const HALF_DT: f32 = DT / 2.0;
        let left = [-1.0, 0.0];
        let facing = input_facing(SPRINT_TURN_RATE, left, false);
        let quarter = std::f32::consts::FRAC_PI_2;
        let one = input_turn(&facing, left, DT);
        assert!((one - quarter * SPRINT_TURN_RATE).abs() < 1e-4, "{one}");
        let enter = FacingEnter {
            activity: facing.activity,
            way: left,
            camera_forward: KEY_FORWARD,
        };
        let half = facing_step(0.0, &facing, 0.0, &enter, HALF_DT);
        let two = facing_step(half, &facing, 0.0, &enter, HALF_DT);
        assert!((two - one).abs() < 1e-4, "{two} {one}");
    }

    /// A linear rate turns its degrees a second and never past the target: the jump's
    /// `ApplyAlignRotation` (10,800 deg/s) turns a quarter turn in one frame and stops there.
    #[test]
    fn facing_step_turns_a_linear_rate_and_never_past_the_target() {
        const ALIGN_DEG_S: f32 = 10_800.0;
        const SLOW_DEG_S: f32 = 90.0;
        let left = [-1.0, 0.0];
        let linear = |turn_rate| BodyFacing {
            exponential: false,
            ..input_facing(turn_rate, left, false)
        };
        let quarter = std::f32::consts::FRAC_PI_2;
        let fast = input_turn(&linear(ALIGN_DEG_S), left, DT);
        assert!(
            (fast - quarter).abs() < 1e-5,
            "clamped to the angle: {fast}"
        );
        let slow = input_turn(&linear(SLOW_DEG_S), left, DT);
        assert!(
            (slow - SLOW_DEG_S * FACING_DEG_TO_RAD * DT).abs() < 1e-5,
            "{slow}"
        );
        let over = input_turn(
            &input_facing(SPRINT_TURN_RATE * 1_000.0, left, false),
            left,
            DT,
        );
        assert!(
            (over - quarter).abs() < 1e-5,
            "an exponential rate over 1 turns the whole angle (Inferred): {over}"
        );
    }

    /// A target on the right turns the body right up to 162 degrees away, and left beyond.
    #[test]
    fn facing_step_turns_left_past_162_degrees() {
        const NEAR_DEG: f32 = 150.0;
        const FAR_DEG: f32 = 170.0;
        let right_back = |deg: f32| {
            let angle = -deg.to_radians();
            [-angle.sin(), angle.cos()]
        };
        for (deg, turns_left) in [(NEAR_DEG, false), (FAR_DEG, true)] {
            let way = right_back(deg);
            let turned = input_turn(&input_facing(SPRINT_TURN_RATE, way, false), way, DT);
            assert_eq!(turned > 0.0, turns_left, "{deg} degrees: {turned}");
        }
    }

    /// No input turns nothing.
    #[test]
    fn facing_step_without_input_does_not_turn() {
        let still = input_turn(
            &input_facing(SPRINT_TURN_RATE, [0.0; 2], false),
            [0.0; 2],
            DT,
        );
        assert!(still.abs() < f32::EPSILON);
    }

    /// `FaceTheCamera` turns the body toward the camera: a full rate faces it at once.
    #[test]
    fn facing_step_with_face_the_camera_turns_toward_the_camera() {
        const CAMERA_YAW: f32 = 0.5;
        let facing = BodyFacing {
            turn_rate: FULL_TURN_SHARE,
            exponential: true,
            aim: FacingAim::Camera {
                face_the_camera: true,
                on_enter: false,
            },
            activity: (0, 0, 0),
        };
        let enter = FacingEnter {
            activity: facing.activity,
            way: [0.0; 2],
            camera_forward: yaw_axes(CAMERA_YAW).0,
        };
        let yaw = facing_step(CAMERA_YAW, &facing, CAMERA_YAW, &enter, DT);
        assert!(
            (wrap_angle(yaw - CAMERA_YAW - std::f32::consts::PI)).abs() < 1e-4,
            "{yaw}"
        );
    }

    /// With `UseCameraDirOnEnterState` the body turns toward the camera's way at the enter, and
    /// a step of 0.01 rad or less is not taken.
    #[test]
    fn facing_step_with_the_camera_way_on_enter_skips_a_step_under_a_hundredth_rad() {
        const ENTER_YAW: f32 = 0.6;
        const NEAR_YAW: f32 = ENTER_YAW - 0.009;
        let facing = BodyFacing {
            turn_rate: FULL_TURN_SHARE,
            exponential: true,
            aim: FacingAim::Camera {
                face_the_camera: false,
                on_enter: true,
            },
            activity: (0, 0, 0),
        };
        let enter = FacingEnter {
            activity: facing.activity,
            way: [0.0; 2],
            camera_forward: yaw_axes(ENTER_YAW).0,
        };
        let far = facing_step(0.0, &facing, 0.0, &enter, DT);
        assert!((far - ENTER_YAW).abs() < 1e-4, "the enter's way: {far}");
        let near = facing_step(NEAR_YAW, &facing, 0.0, &enter, DT);
        assert!(
            (near - NEAR_YAW).abs() < f32::EPSILON,
            "no small step: {near}"
        );
    }

    /// A pad's tilted stick turns the record's yaw toward it ([`Intent::toward_stick`]), but the
    /// facing entries read the stick in the camera's frame and the camera's yaw
    /// (`AnalogInputOverride="LeftAnalog"`, Observed: `FUN_142b29fd0`; the camera yaw of each
    /// frame, `FUN_142b277d0`): the stick pulled back turns a body that faces the camera round
    /// to face back.
    #[test]
    fn a_pad_stick_pulled_back_turns_the_body_round() {
        const STICK_BACK: [f32; 2] = [0.0, -1.0];
        let mut character = Character::new(origin());
        character.set_action_motion(ActionMotion::default());
        character.step(input(0, 0), &Flat, SEA);
        assert!(character.body_yaw.expect("a yaw").abs() < f32::EPSILON);
        character.set_action_motion(facing(input_facing(FULL_TURN_SHARE, STICK_BACK, false)));
        let (intent, yaw) = Intent::default()
            .with_stick(Some(STICK_BACK))
            .toward_stick(0.0);
        character.step(
            CharacterInput {
                intent,
                yaw,
                dt_s: DT,
            },
            &Flat,
            SEA,
        );
        let turned = character.body_yaw.expect("a yaw");
        assert!(
            wrap_angle(turned - std::f32::consts::PI).abs() < 1e-3,
            "it faces back: {turned}"
        );
    }

    /// The roll's `ApplyRotation` (`InputRelativeFacing` 0.80, exponential,
    /// `RepeatInitialInput`; markers 0 to 67 ms) turns the body 96 % of the way to the keys of
    /// the press in 67 ms, at 30 and at 60 frames a second, with the keys let go meanwhile
    /// (`playeractions_dodge.actionlist`, build 25810808).
    #[test]
    fn the_roll_s_apply_rotation_turns_96_percent_in_67_ms_at_30_and_60_fps() {
        const APPLY_ROTATION_RATE: f32 = 0.80;
        const APPLY_ROTATION_S: f32 = 2.0 / 30.0;
        const TURNED_SHARE: f32 = 0.96;
        let left = [-1.0, 0.0];
        let quarter = std::f32::consts::FRAC_PI_2;
        for frames in [2_u8, 4] {
            let dt_s = APPLY_ROTATION_S / f32::from(frames);
            let mut character = Character::new(origin());
            character.set_action_motion(facing(input_facing(APPLY_ROTATION_RATE, left, true)));
            character.step(
                CharacterInput {
                    dt_s,
                    ..input(0, -1)
                },
                &Flat,
                SEA,
            );
            character.set_action_motion(facing(input_facing(APPLY_ROTATION_RATE, [0.0; 2], true)));
            for _ in 1..frames {
                character.step(
                    CharacterInput {
                        dt_s,
                        ..input(0, 0)
                    },
                    &Flat,
                    SEA,
                );
            }
            let yaw = character.body_yaw.expect("a yaw");
            assert!(
                (yaw - quarter * TURNED_SHARE).abs() < 1e-3,
                "{frames} frames: {yaw}"
            );
        }
    }

    /// The record steps of a sprint pressed after standing at `Idle` while the camera turned
    /// `view_yaw` away from the body, with `intent` (the keys' or the pad's).
    fn sprint_steps_from_a_turned_idle(intent: Intent, view_yaw: f32) -> Vec<[f32; 2]> {
        const IDLE_RECORDS: usize = 10;
        const SPRINT_RECORDS: usize = 7;
        let mut character = Character::new(origin());
        let idle = |yaw| CharacterInput {
            intent: Intent::default(),
            yaw,
            dt_s: DT,
        };
        character.step(idle(0.0), &Flat, SEA);
        character.set_base_idle(true);
        for _ in 0..IDLE_RECORDS {
            character.step(idle(view_yaw), &Flat, SEA);
        }
        character.set_base_idle(false);
        (0..SPRINT_RECORDS)
            .map(|_| {
                let before = character.position();
                character.step(
                    CharacterInput {
                        intent,
                        yaw: view_yaw,
                        dt_s: DT,
                    },
                    &Flat,
                    SEA,
                );
                let after = character.position();
                [after.x - before.x, after.y - before.y]
            })
            .collect()
    }

    /// Asserts each step after the first moving one is longer by the pace's rate (20 m/s²).
    fn assert_sprint_start_rises_at_pace_rate(steps: &[[f32; 2]]) {
        const STEP_RISE_TOLERANCE_M: f32 = 0.003;
        let rise_m = ACCELERATION_MPS2 * DT * DT;
        let lengths: Vec<f32> = steps.iter().map(|step| step[0].hypot(step[1])).collect();
        let first = lengths
            .iter()
            .position(|length| *length > f32::EPSILON)
            .expect("the sprint moves");
        for pair in lengths[first..].windows(2) {
            assert!(
                (pair[1] - pair[0] - rise_m).abs() < STEP_RISE_TOLERANCE_M,
                "each step rises by {rise_m} m, got {lengths:?}"
            );
        }
    }

    #[test]
    fn a_sprint_pressed_with_the_body_turned_from_the_view_speeds_up_at_the_pace_rate_with_a_pad() {
        const VIEW_YAW: f32 = 0.35;
        let steps = sprint_steps_from_a_turned_idle(
            Intent::default().with_stick(Some([0.0, 1.0])),
            VIEW_YAW,
        );
        assert_sprint_start_rises_at_pace_rate(&steps);
    }

    #[test]
    fn side_sprint_180_reversal_pushes_off_after_zero_crossing() {
        // Live 2026-12-05 (`live-20261205b` c=609..611, c=658..660, c=708..710):
        // after braking to zero in a drawn side-sprint 180 reversal, the client pushes off to
        // ~3.35 m/s then 5.50 m/s in 2 ticks instead of crawling from 0.67 m/s.
        let mut character = side_sprinter();
        character.set_faces_camera(true);
        let left = CharacterInput {
            intent: Intent {
                right: -1,
                ..Intent::default()
            },
            yaw: 0.0,
            dt_s: DT,
        };
        let right = CharacterInput {
            intent: Intent {
                right: 1,
                ..Intent::default()
            },
            yaw: 0.0,
            dt_s: DT,
        };
        settle(&mut character, left);
        let mut crossed_at = None;
        for step in 0..20 {
            let before = character.position();
            character.step(right, &Flat, SEA);
            let vx = (character.position().x - before.x) / DT;
            if vx > 1.0 {
                crossed_at = Some((step, vx));
                break;
            }
        }
        let (_, push_vx) = crossed_at.expect("reverses to right");
        assert!(
            push_vx > 3.0,
            "first positive tick after Sprint_180 zero crossing must push off (~3.35 m/s), got {push_vx}"
        );
    }

    /// The runner's roll of [`ROLL_RECORDS`] records from the press `press`, the keys `hold`
    /// held while its clip moves the body `step_m` a record along `local`; then the runner
    /// gives no clip motion: the next record ends the roll.
    fn roll(
        character: &mut Character,
        (press, hold): (CharacterInput, CharacterInput),
        local: [f32; 2],
        step_m: f32,
    ) {
        character.set_action_motion(rolling(local, step_m));
        character.step(press, &Flat, SEA);
        for _ in 1..ROLL_RECORDS {
            character.step(hold, &Flat, SEA);
        }
        character.set_action_motion(ActionMotion::default());
    }

    #[test]
    fn dodge_followed_by_opposite_key_brakes_instead_of_flipping_velocity() {
        // Live 2026-12-05 (`live-20261205c` c=564..582): holding S right as a forward dodge ends
        // must brake along the forward dodge heading (~25 m/s²) instead of flipping +9.1 -> -9.1
        // m/s in one tick.
        let mut character = Character::new(origin());
        character.set_equip_load(EquipLoad::Fast);
        roll(
            &mut character,
            (keyed(1, 0, |k| k.dodge = true), input(0, 0)),
            FORWARD_ROLL,
            ROLL_STEP_M,
        );
        // The back key in the record the roll ends must still move forward (braking), NOT flip
        // backward at 9 m/s.
        let before = character.position();
        character.step(input(-1, 0), &Flat, SEA);
        assert!(!character.is_dodging());
        let vy = (character.position().y - before.y) / DT;
        assert!(
            vy > 6.5 && vy < 9.0,
            "post-dodge reversal must brake forward (~8.2 m/s), got {vy}"
        );
    }

    #[test]
    fn fast_dodge_released_with_no_keys_stops_immediately() {
        // Live 2026-12-05 (`live-20261205c` c=1099..1116): releasing all keys right as a fast
        // roll ends enters Idle_Crouch -> Stand_FromCrouch at 0 m/s instead of sliding 1.9 m.
        let mut character = Character::new(origin());
        character.set_equip_load(EquipLoad::Fast);
        roll(
            &mut character,
            (keyed(0, -1, |k| k.dodge = true), input(0, -1)),
            [-1.0, 0.0],
            ROLL_STEP_M,
        );
        let before = character.position();
        character.step(input(0, 0), &Flat, SEA);
        assert!(!character.is_dodging());
        assert!(
            before.horizontal_distance(character.position()) < CLOSE && character.is_resting(),
            "fast roll released with no keys must stop at 0 m/s"
        );
    }

    #[test]
    fn the_base_layers_idle_stands_the_body_keys_held_or_not_with_keyboard_and_controller() {
        // Live play `test-20261208c` records 4712..4716: a drawn sprint released at 4713 slid
        // in `Nav_Stop`, the aim key cut it to `Idle` at 4716 and the client stood from there.
        let moving = |pad: bool| {
            let intent = if pad {
                Intent::default().with_stick(Some([0.0, 1.0]))
            } else {
                Intent {
                    forward: 1,
                    ..Intent::default()
                }
            };
            CharacterInput {
                intent,
                yaw: 0.0,
                dt_s: DT,
            }
        };
        for pad in [false, true] {
            let mut character = Character::new(origin());
            character.set_faces_camera(true);
            settle(&mut character, moving(pad));
            character.step(input(0, 0), &Flat, SEA);
            let sliding = character.position();
            character.set_base_idle(true);
            character.step(input(0, 0), &Flat, SEA);
            let idle = character.position();
            character.step(input(0, 0), &Flat, SEA);
            assert!(
                sliding.horizontal_distance(idle) < CLOSE
                    && idle.horizontal_distance(character.position()) < CLOSE
                    && character.is_resting(),
                "pad {pad}: the base layer's Idle with no key stands the body at once"
            );
            // A movement key in a record that still plays Idle (the runner refused the move)
            // moves nothing; the runner's move action moves the body.
            character.step(moving(pad), &Flat, SEA);
            character.step(moving(pad), &Flat, SEA);
            assert!(
                idle.horizontal_distance(character.position()) < CLOSE && character.is_resting(),
                "pad {pad}: a key held in Idle moves nothing"
            );
            character.set_base_idle(false);
            character.step(moving(pad), &Flat, SEA);
            character.step(moving(pad), &Flat, SEA);
            assert!(
                idle.horizontal_distance(character.position()) > CLOSE,
                "pad {pad}: a key moves the body out of Idle"
            );
        }
    }

    #[test]
    fn brief_stop_side_strafe_reversal_brakes_from_reduced_speed_before_push_off() {
        // Live 2026-12-05 (`live-20261205d` c=635, c=1076, c=2257, c=2347, c=2386;
        // `live-20261205g` c=39312..39324): a side reversal across a brief `Nav_Stop` keeps
        // braking from the speed left after the stop instead of restarting the direct turn's
        // full-speed `7.10 m/s` root-motion curve. It crosses zero, then pushes off the new way.
        let mut character = side_sprinter();
        character.set_faces_camera(true);
        run(&mut character, 20, 0, 1);
        assert!(speed(&character) > 5.0);
        run(&mut character, 2, 0, 0);
        let mut vx = Vec::new();
        for _ in 0..11 {
            let p0 = character.position();
            character.step(input(0, -1), &Flat, SEA);
            vx.push((character.position().x - p0.x) / DT);
        }
        let push_tick = vx
            .iter()
            .position(|v| *v < 0.0)
            .expect("brief-stop reversal pushes off the new way");
        let slide_m: f32 = vx[..push_tick].iter().sum::<f32>() * DT;
        assert!(
            vx[0] > 3.0 && vx[0] < 5.0,
            "first reversal tick must keep the reduced speed, not restart at 7.10 m/s: {vx:?}"
        );
        assert!(
            (6..=8).contains(&push_tick),
            "reduced-speed braking must cross zero around tick 7, got tick {push_tick}: {vx:?}"
        );
        assert!(
            vx[push_tick] < -3.0,
            "the first new-way tick must use the turn push-off, got {vx:?}"
        );
        assert!(
            slide_m > 0.30 && slide_m < 0.60,
            "the reduced-speed slide must stay below the direct turn's 0.98 m, got {slide_m:.3} m"
        );
    }

    #[test]
    fn drawn_five_tick_stop_side_reversal_enters_sprint_180_after_one_strafe_tick() {
        // Live 2026-12-06 (`live-20261206a` c=7501..7519, c=7547..7566): drawn side strafe
        // reversed after 5..6 stop ticks (past `Nav_Stop` 100 ms `CanTransition`) plays one
        // `Strafe` tick (`v ~ 1.8 m/s`) then enters `Sprint_*_180` (`7.10 -> 6.50 m/s`) in the
        // record the runner starts it ([`Character::set_sprint_180_turns`]).
        const STRAFE_RECORDS: usize = 1;
        let mut character = side_sprinter();
        character.set_faces_camera(true);
        run(&mut character, 20, 0, -1);
        run(&mut character, 5, 0, 0);
        let mut vx = Vec::new();
        for record in 0..4 {
            character.set_sprint_180_turns(record >= STRAFE_RECORDS);
            let p0 = character.position();
            character.step(input(0, 1), &Flat, SEA);
            vx.push((character.position().x - p0.x) / DT);
        }
        assert!(
            vx[0] < 0.0 && vx[0] > -4.0,
            "first reversal tick plays reduced-speed strafe brake, got {vx:?}"
        );
        assert!(
            vx[1] < -6.5,
            "second reversal tick enters Sprint_*_180 (-7.10 m/s), got {vx:?}"
        );
        assert!(
            vx[2] < -6.0 && vx[2] > -7.0,
            "third reversal tick follows Sprint_*_180 (-6.50 m/s), got {vx:?}"
        );
    }

    #[test]
    fn fast_back_dodge_followed_by_forward_resets_velocity_after_one_tick() {
        // Live 2026-12-05 (`live-20261205d` c=1448..1465): fast back-dodge followed immediately by
        // forward (`W`) plays one `25 m/s²` frame (`-7.57 m/s`), then enters `Sprint` from rest
        // (`+0.67 -> +1.33 m/s`) instead of braking backward for 11 ticks.
        let mut character = Character::new(origin());
        character.set_equip_load(EquipLoad::Fast);
        roll(
            &mut character,
            (keyed(-1, 0, |k| k.dodge = true), input(-1, 0)),
            BACK_ROLL,
            BACK_ROLL_STEP_M,
        );
        let p0 = character.position();
        character.step(input(1, 0), &Flat, SEA);
        assert!(!character.is_dodging());
        let v1 = (character.position().y - p0.y) / DT;
        let p1 = character.position();
        character.step(input(1, 0), &Flat, SEA);
        let v2 = (character.position().y - p1.y) / DT;
        assert!(
            v1 < -7.0 && v1 > -8.0,
            "back-dodge->W must step ~-7.57 m/s, got {v1:.2}"
        );
        assert!(
            (v2 - 20.0 * DT).abs() < 0.05,
            "back-dodge->W must reset and accelerate forward (+0.67 m/s), got {v2:.2}"
        );
    }

    #[test]
    fn back_dodge_coasting_stop_then_forward_resets_velocity() {
        // Live 2026-12-05 (`live-20261205d` c=1521..1542): holding `S` after a back-dodge slows at
        // `25 m/s²` with no 1-tick lag, and releasing `S` for 2 ticks before pressing `W` resets
        // backward speed to 0 and accelerates forward immediately.
        let mut character = Character::new(origin());
        character.set_equip_load(EquipLoad::Fast);
        roll(
            &mut character,
            (keyed(-1, 0, |k| k.dodge = true), input(-1, 0)),
            BACK_ROLL,
            BACK_ROLL_STEP_M,
        );
        let p0 = character.position();
        character.step(input(-1, 0), &Flat, SEA);
        let v_back = (character.position().y - p0.y) / DT;
        assert!(
            v_back < -7.2 && v_back > -7.9,
            "holding S after back-dodge must decelerate immediately at 25 m/s² (~-7.6 m/s), got {v_back:.2}"
        );
        run(&mut character, 2, 0, 0);
        let p1 = character.position();
        character.step(input(1, 0), &Flat, SEA);
        let v_fwd = (character.position().y - p1.y) / DT;
        assert!(
            (v_fwd - 20.0 * DT).abs() < 0.05,
            "pressing W while coasting backward must reset and move forward (+0.67 m/s), got {v_fwd:.2}"
        );
    }

    #[test]
    fn sheathed_forward_diagonal_dodge_into_side_strafe_blends_from_camera_yaw() {
        // Live 2026-12-05 (`live-20261205e` c=2092..2093, c=2510..2515): a sheathed forward-right
        // fast dodge ending while holding `D` snaps heading to `camera_yaw` (y+ at yaw=0) and
        // blends the 2D velocity vector toward `D * 5.5` (x+) at `20 m/s²` (`0.01..0.04 m/s` error)
        // instead of teleporting `9.08 m/s` sideways onto `D`.
        /// The roll's speed at its end, m/s.
        const ROLL_END_MPS: f32 = 9.08;
        let mut character = Character::new(origin());
        character.set_equip_load(EquipLoad::Fast);
        roll(
            &mut character,
            (keyed(1, 1, |k| k.dodge = true), input(1, 1)),
            FORWARD_ROLL,
            ROLL_END_MPS * DT,
        );
        // The record the roll ends: release `W`, hold `D` (`forward=0, right=1`, target =
        // `(+5.5, 0)`).
        let p0 = character.position();
        character.step(input(0, 1), &Flat, SEA);
        assert!(!character.is_dodging());
        let p1 = character.position();
        let vx1 = (p1.x - p0.x) / DT;
        let vy1 = (p1.y - p0.y) / DT;
        // Starting from `(0, ~9.08)` and stepping `20 * DT = 0.667 m/s` toward `(5.5, 0)`:
        // `vx1 ≈ +0.34 m/s`, `vy1 ≈ +8.52 m/s`.
        assert!(
            vy1 > 8.0 && vx1 > 0.1 && vx1 < 1.0,
            "tick 15 post-dodge turn must carry camera-forward velocity and blend at 20 m/s², got ({vx1:.2}, {vy1:.2})"
        );
        // Tick 16: continues blending at 20 m/s² (`vy2 ≈ +7.95 m/s`, `vx2 ≈ +0.69 m/s`).
        character.step(input(0, 1), &Flat, SEA);
        let p2 = character.position();
        let vx2 = (p2.x - p1.x) / DT;
        let vy2 = (p2.y - p1.y) / DT;
        assert!(
            vy2 > 7.4 && vy2 < 8.4 && vx2 > 0.4 && vx2 < 1.2,
            "tick 16 post-dodge turn must continue 20 m/s² blend, got ({vx2:.2}, {vy2:.2})"
        );
    }

    #[test]
    fn airborne_jump_steers_toward_camera_and_blocks_a_jump_right_after_its_landing() {
        // Live 2026-12-05 (`live-20261205f` c=988..1011): turning the camera while airborne
        // steers horizontal velocity in the body's frame. This body has no runner: it faces
        // the camera ([`Character::turn_body`]); the former 100 deg/s air turn is gone (the
        // jump's facing entries turn a body with a runner).
        let mut character = Character::new(origin());
        settle(&mut character, input(1, 0));
        character.step(keyed(1, 0, |k| k.jump = true), &Flat, SEA);
        for _ in 0..MOVING_JUMP_WIND_UP {
            character.step(input(1, 0), &Flat, SEA);
        }
        assert!(character.is_lifted());
        // Turn camera 70 degrees right (-1.22 rad) while holding W in the air until landing.
        let turned = CharacterInput {
            intent: Intent::of_keys(true, false, false, false),
            yaw: -1.22,
            dt_s: DT,
        };
        let mut mid_x_vel = 0.0_f32;
        for _ in 0..35 {
            let p0 = character.position();
            character.step(turned, &Flat, SEA);
            let vx = (character.position().x - p0.x) / DT;
            if character.is_lifted() {
                mid_x_vel = vx;
            } else {
                break;
            }
        }
        assert!(
            mid_x_vel > 1.5,
            "turning camera right in mid-air must steer velocity +x, got {mid_x_vel:.2}"
        );
        // Pressing jump 2 ticks after landing is blocked by `JumpDelayTimer` (0.20 s).
        character.step(turned, &Flat, SEA);
        let jump_again = CharacterInput {
            intent: Intent {
                jump: true,
                ..turned.intent
            },
            ..turned
        };
        character.step(jump_again, &Flat, SEA);
        assert!(
            !character.is_jumping(),
            "double-jump within 0.20 s of landing must be blocked by JumpDelayTimer"
        );
    }

    #[test]
    fn a_side_sprint_reversed_after_a_short_stop_brakes_until_the_runner_plays_its_180() {
        // A side reversal after a brief stop brakes, and takes the turn clip's first slide
        // record in the record the runner plays the side sprint 180 in
        // ([`Character::set_sprint_180_turns`]), sheathed and drawn. Retail run
        // `rapid-movement-and-weapons` (2026-12-16): the slide speed comes in the 180's first
        // record, 2 to 4 records after the new side's key.
        const SPRINT_RECORDS: usize = 20;
        const MAX_STOP_RECORDS: usize = 5;
        const BRAKE_RECORDS: usize = 3;
        const SLIDE_TOLERANCE_MPS: f32 = 0.25;
        let first_slide_mps = -turn_clip_root()
            .speed_at(0)
            .expect("the slide's first record");
        let keys = |right: i8| input(0, right);
        let pad = |right: i8| CharacterInput {
            intent: Intent::default().with_stick((right != 0).then_some([f32::from(right), 0.0])),
            ..input(0, 0)
        };
        let cases = [("keys", keys as fn(i8) -> CharacterInput), ("pad", pad)]
            .into_iter()
            .flat_map(|device| [false, true].map(move |drawn| (device, drawn)));
        for ((device, way), drawn) in cases {
            for stop_records in 1..=MAX_STOP_RECORDS {
                let mut character = side_sprinter();
                character.set_faces_camera(drawn);
                for _ in 0..SPRINT_RECORDS {
                    character.step(way(1), &Flat, SEA);
                }
                for _ in 0..stop_records {
                    character.step(way(0), &Flat, SEA);
                }
                for record in 0..BRAKE_RECORDS {
                    let before = character.position();
                    character.step(way(-1), &Flat, SEA);
                    let brake_mps = (character.position().x - before.x) / DT;
                    assert!(
                        brake_mps < first_slide_mps - SLIDE_TOLERANCE_MPS,
                        "{device}, drawn {drawn}, {stop_records} stop records: record {record} \
                         with no 180 still brakes, got {brake_mps:.2} m/s"
                    );
                }
                character.set_sprint_180_turns(true);
                let before = character.position();
                character.step(way(-1), &Flat, SEA);
                let slide_mps = (character.position().x - before.x) / DT;
                assert!(
                    (slide_mps - first_slide_mps).abs() < SLIDE_TOLERANCE_MPS,
                    "{device}, drawn {drawn}, {stop_records} stop records: the 180's record \
                     takes the slide's {first_slide_mps:.2} m/s along the old way, got \
                     {slide_mps:.2}"
                );
            }
        }
    }

    #[test]
    fn a_side_sprint_turned_back_slides_by_its_turn_clip_root_and_without_the_clip_by_none() {
        // The `Sprint_*_180` slide is the clip's root ([`Sprint180Root`]), record by record.
        const SPRINT_RECORDS: usize = 20;
        const TURN_RECORDS: usize = 12;
        const SPEED_TOLERANCE_MPS: f32 = 0.01;
        let speeds = |character: &mut Character, way: fn(i8) -> CharacterInput| -> Vec<f32> {
            for _ in 0..SPRINT_RECORDS {
                character.step(way(1), &Flat, SEA);
            }
            (0..TURN_RECORDS)
                .map(|_| {
                    let before = character.position();
                    character.step(way(-1), &Flat, SEA);
                    (character.position().x - before.x) / DT
                })
                .collect()
        };
        let keys = |right: i8| input(0, right);
        let pad = |right: i8| CharacterInput {
            intent: Intent::default().with_stick(Some([f32::from(right), 0.0])),
            ..input(0, 0)
        };
        let root = turn_clip_root();
        let slid = speeds(&mut side_sprinter(), keys);
        let first = slid
            .iter()
            .position(|speed| *speed > SPRINT_SPEED_MPS + 1.0)
            .expect("the keyboard turn slides on");
        for (record, speed) in slid[first..].iter().enumerate() {
            let Some(clip) = root.speed_at(u8::try_from(record).expect("a few records")) else {
                break;
            };
            let along_old = if clip < 0.0 {
                -clip
            } else {
                -clip.min(SPRINT_SPEED_MPS)
            };
            assert!(
                (speed - along_old).abs() < SPEED_TOLERANCE_MPS,
                "record {record} of the slide: {speed:.3} m/s, the clip gives {along_old:.3}"
            );
        }
        type SideInput = fn(i8) -> CharacterInput;
        let devices: [(&str, SideInput); 2] = [("keyboard", keys), ("pad", pad)];
        for (device, way) in devices {
            let plain = speeds(&mut Character::new(origin()), way);
            assert!(
                plain
                    .iter()
                    .all(|speed| *speed <= SPRINT_SPEED_MPS + SPEED_TOLERANCE_MPS),
                "{device}: with no turn clip the body does not slide past its sprint: {plain:?}"
            );
        }
    }

    #[test]
    fn blocking_weapon_sprint_to_block_drops_to_zero_then_accelerates_without_lag() {
        // Live 2026-12-05 (`live-20261205i` c=586, 640, 696, 780): pressing shield/weapon block
        // while sprinting drops speed to `0.00 m/s` on the press tick and then accelerates at
        // `25 m/s²` (`0.83 -> 1.67 -> 2.00 m/s`). Aiming weapons (`blocks_not_aims == false`)
        // keep their normal coasting deceleration.
        let mut blocker = Character::new(origin());
        blocker.set_faces_camera(true);
        blocker.set_blocks_not_aims(true);
        for _ in 0..20 {
            blocker.step(input(1, 0), &Flat, SEA);
        }
        let block_in = CharacterInput {
            intent: Intent {
                block: true,
                ..Intent::of_keys(true, false, false, false)
            },
            yaw: 0.0,
            dt_s: DT,
        };
        let p0 = blocker.position();
        blocker.step(block_in, &Flat, SEA);
        let p1 = blocker.position();
        assert!(
            (p1.y - p0.y).abs() < 0.001,
            "block press tick must drop to 0.00 m/s, moved {:.4} m",
            p1.y - p0.y
        );
        blocker.step(block_in, &Flat, SEA);
        let p2 = blocker.position();
        let v2 = (p2.y - p1.y) / DT;
        assert!(
            (v2 - 0.833).abs() < 0.05,
            "first tick after block press must move ~0.83 m/s, got {v2:.3}"
        );
        blocker.step(block_in, &Flat, SEA);
        let p3 = blocker.position();
        let v3 = (p3.y - p2.y) / DT;
        assert!(
            (v3 - 1.667).abs() < 0.05,
            "second tick after block press must move ~1.67 m/s, got {v3:.3}"
        );
    }

    #[test]
    fn resuming_from_nav_stop_into_perpendicular_direction_accelerates_at_twenty_mps2() {
        // Live 2026-12-05 (`live-20261205i` c=4004..4010): resuming into a perpendicular key while
        // still coasting from `Nav_Stop` accelerates 2D velocity at `20 m/s²` (`pace.acceleration_mps2`),
        // not mid-sprint `42 m/s²` (which overshot by `0.38 m` in 6 ticks right before stairs).
        let mut character = Character::new(origin());
        character.set_faces_camera(true);
        for _ in 0..20 {
            character.step(input(1, 0), &Flat, SEA);
        }
        // Coast for 6 ticks (`Nav_Stop` -> speed ~1.8 m/s along +y).
        for _ in 0..6 {
            character.step(input(0, 0), &Flat, SEA);
        }
        let p_start = character.position();
        // Press right (+x, perpendicular) for 6 ticks.
        for _ in 0..6 {
            character.step(input(0, 1), &Flat, SEA);
        }
        let p_end = character.position();
        let dx = p_end.x - p_start.x;
        // At 20 m/s²: ~0.39 m in 6 ticks (vs ~0.77 m at 42 m/s²).
        assert!(
            dx > 0.30 && dx < 0.50,
            "perpendicular resume from Nav_Stop must travel ~0.39 m in 6 ticks, got {dx:.3} m"
        );
    }

    /// The ground of the Amrine expedition, `nw_dungeon_windsward_00`, as its players walk it.
    #[cfg(feature = "local-data")]
    fn amrine() -> (crate::LevelGround<std::sync::Arc<nw_world::WorldFile>>, f32) {
        crate::test_support::installed_player_ground("nw_dungeon_windsward_00")
    }

    /// The ground of the open world, `newworld_vitaeeterna`, as its players walk it.
    #[cfg(feature = "local-data")]
    fn open_world() -> (crate::LevelGround<std::sync::Arc<nw_world::WorldFile>>, f32) {
        crate::test_support::installed_player_ground("newworld_vitaeeterna")
    }

    /// How far a body set down on the floor of `ground` at `x` `y` (searched from `z`) walks in
    /// 1.5 s on the forward key with camera yaw `yaw`, m.
    #[cfg(feature = "local-data")]
    fn forward_walk_m((ground, sea): &(impl Ground, f32), [x, y, z]: [f32; 3], yaw: f32) -> f32 {
        const RECORDS: u32 = 45;
        let start = Position {
            x,
            y,
            z: ground.floor_at(x, y, z).expect("a floor"),
        };
        let mut character = Character::new(start);
        for _ in 0..RECORDS {
            character.step(CharacterInput { yaw, ..input(1, 0) }, ground, *sea);
        }
        start.horizontal_distance(character.position)
    }

    /// The camera yaw whose forward key walks from `from` toward `to`.
    #[cfg(feature = "local-data")]
    fn yaw_toward(from: [f32; 2], to: [f32; 2]) -> f32 {
        (from[0] - to[0]).atan2(to[1] - from[1])
    }

    /// The least a body walks in [`forward_walk_m`]'s 1.5 s along a solid it slides on, m: a
    /// third of a run's 8.25 m.
    #[cfg(feature = "local-data")]
    const SLIDE_WALK_M: f32 = 2.75;

    /// Amrine, offline on the level (2026-12-13): walking 20° into the 1.2 m stone ridge at
    /// 671.5 693.0, the body stood dead after 12 records and never moved again.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_body_walking_into_the_amrine_ridge_slides_along_it() {
        const START: [f32; 3] = [671.0, 693.2, 151.0];
        const YAW: f32 = -1.9276;
        let walked = forward_walk_m(&amrine(), START, YAW);
        assert!(walked >= SLIDE_WALK_M, "walked {walked} m");
    }

    /// Live 2026-12-14 01:19 UTC, a town railing: the forward key held at camera yaw -0.97 along
    /// a railing from 7359.0 3732.3 stood 4 to 26 records at a time at nine places in 15 m,
    /// while the client went on along it.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_body_walking_along_a_town_railing_glides_on() {
        const START: [f32; 3] = [7359.03, 3732.26, 112.0];
        const YAW: f32 = -0.9707;
        let walked = forward_walk_m(&open_world(), START, YAW);
        assert!(walked >= SLIDE_WALK_M, "walked {walked} m");
    }

    /// Retail capture (open world, 2026-12-14 replay of the windows): walking up stairs from
    /// 2766.74 4480.25 at camera yaw 1.167, retail rose from 45.69 to 48.42 m in 1 s, where
    /// the capsule slide first stood the body on the third step ([`POINT_BOTTOM_M`]).
    #[cfg(feature = "local-data")]
    #[test]
    fn a_body_walking_up_open_world_stairs_climbs_them_with_retail() {
        const START: Position = Position {
            x: 2766.74,
            y: 4480.25,
            z: 45.69,
        };
        const YAW: f32 = 1.167;
        const RECORDS: u32 = 30;
        const RETAIL_END_Z: f32 = 48.42;
        const MATCH_M: f32 = 0.5;
        let (ground, sea) = open_world();
        let mut character = Character::new(START);
        for _ in 0..RECORDS {
            character.step(
                CharacterInput {
                    yaw: YAW,
                    ..input(1, 0)
                },
                &ground,
                sea,
            );
        }
        let at = character.position();
        assert!(at.z >= RETAIL_END_Z - MATCH_M, "{at:?}");
    }

    /// Amrine, offline on the level (2026-12-13): walking south past the door frame post of
    /// `dungeon_door_ancient_a` at 887.9 604.3, the body stood at the post at 885.3 601.2.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_body_walking_into_an_amrine_door_post_slides_round_it() {
        const START: [f32; 3] = [885.2, 601.7, 142.0];
        const YAW: f32 = 3.403;
        let walked = forward_walk_m(&amrine(), START, YAW);
        assert!(walked >= SLIDE_WALK_M, "walked {walked} m");
    }

    /// Amrine, live and offline (2026-12-13): three bots stood for minutes in a nook of the
    /// rubble at 755.5 694.0, and a walk from there back toward 740.0 690.0 stood within 40
    /// records. (The nook's other sides are closed: a wall over the step-up's highest detection
    /// height to the south-west, where a retail player's walk in a capture passes 5 m off, and
    /// stones 0.46 to 1.1 m over the feet to the east.) Offline 2026-12-14 with the capsule
    /// slide: the capsule there is 0.13 m inside a rock face 1.27 m over the feet that leans over
    /// the nook from the south-west, and the way toward 740.0 690.0 goes deeper into it; the
    /// body walks out west, north and north-east (9 of 16 ways).
    #[cfg(feature = "local-data")]
    #[test]
    fn a_body_in_the_amrine_rubble_walks_back_out_of_it() {
        const START: [f32; 3] = [755.51, 693.96, 142.0];
        const BACK: [f32; 2] = [740.0, 694.0];
        let walked = forward_walk_m(&amrine(), START, yaw_toward([START[0], START[1]], BACK));
        assert!(walked >= SLIDE_WALK_M, "walked {walked} m");
    }

    /// A ground that counts each question asked of it and passes it on to `ground`.
    #[cfg(feature = "local-data")]
    struct Counted<'a, G> {
        ground: &'a G,
        questions: std::cell::Cell<u32>,
    }

    #[cfg(feature = "local-data")]
    impl<G: Ground> Counted<'_, G> {
        fn ask<R>(&self, question: impl FnOnce(&G) -> R) -> R {
            self.questions.set(self.questions.get() + 1);
            question(self.ground)
        }
    }

    #[cfg(feature = "local-data")]
    impl<G: Ground> Ground for Counted<'_, G> {
        fn height_at(&self, x: f32, y: f32) -> Option<f32> {
            self.ask(|g| g.height_at(x, y))
        }

        fn floor_at(&self, x: f32, y: f32, z: f32) -> Option<f32> {
            self.ask(|g| g.floor_at(x, y, z))
        }

        fn round_floor_at(
            &self,
            x: f32,
            y: f32,
            z: f32,
            radius_m: f32,
            rise_m: f32,
        ) -> Option<f32> {
            self.ask(|g| g.round_floor_at(x, y, z, radius_m, rise_m))
        }

        fn round_height_at(&self, x: f32, y: f32, radius_m: f32) -> Option<f32> {
            self.ask(|g| g.round_height_at(x, y, radius_m))
        }

        fn blocked(&self, from: Position, to: Position) -> bool {
            self.ask(|g| g.blocked(from, to))
        }

        fn wall(&self, from: Position, to: Position) -> Option<[f32; 2]> {
            self.ask(|g| g.wall(from, to))
        }

        fn first_solid(&self, from: Position, to: Position) -> Option<(Position, Option<u64>)> {
            self.ask(|g| g.first_solid(from, to))
        }

        fn capsule_contacts(
            &self,
            line: [Position; 2],
            radius_m: f32,
            reach_m: f32,
            contacts: &mut Vec<CapsuleContact>,
        ) {
            self.ask(|g| g.capsule_contacts(line, radius_m, reach_m, contacts));
        }

        fn road_share(&self, x: f32, y: f32) -> f32 {
            self.ask(|g| g.road_share(x, y))
        }

        fn water_surface(&self, x: f32, y: f32, sea_level_m: f32) -> Option<f32> {
            self.ask(|g| g.water_surface(x, y, sea_level_m))
        }

        fn water_flags(&self, x: f32, y: f32) -> Option<u32> {
            self.ask(|g| g.water_flags(x, y))
        }

        fn inside_solid(&self, at: Position) -> bool {
            self.ask(|g| g.inside_solid(at))
        }

        fn no_stand(&self, feet: Position) -> bool {
            self.ask(|g| g.no_stand(feet))
        }

        fn closed_by_walk_map(&self, feet: Position) -> bool {
            self.ask(|g| g.closed_by_walk_map(feet))
        }

        fn no_stand_sized(&self, feet: Position, radius_m: f32) -> bool {
            self.ask(|g| g.no_stand_sized(feet, radius_m))
        }

        fn closed_by_walk_map_sized(&self, feet: Position, radius_m: f32) -> bool {
            self.ask(|g| g.closed_by_walk_map_sized(feet, radius_m))
        }
    }

    /// Live 2026-12-14 01:22 UTC, Prydwen: a player who ran with the forward and left keys into
    /// a stair railing at 7394.6 3717.0 stood there, and each move asked the level collision
    /// some 25,000 questions (57 ms offline, a 33 ms tick), so the sim fell 6.35 s behind, the
    /// director took it for silent and the player was moved to another sim. The capsule slide
    /// asks for the contacts once a part of the move and stops at a full stop.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_run_into_the_prydwen_stair_railing_asks_the_ground_few_questions() {
        const START: Position = Position {
            x: 7394.6465,
            y: 3717.0154,
            z: 115.136_696,
        };
        const YAW: f32 = -2.661_79;
        const MOVES: u32 = 30;
        const QUESTIONS_PER_MOVE_MAX: u32 = 6_000;
        let (level, sea) = open_world();
        let ground = Counted {
            ground: &level,
            questions: std::cell::Cell::new(0),
        };
        let mut character = Character::new(START);
        for _ in 0..MOVES {
            character.step(
                CharacterInput {
                    yaw: YAW,
                    ..input(1, -1)
                },
                &ground,
                sea,
            );
        }
        let per_move = ground.questions.get() / MOVES;
        assert!(
            per_move <= QUESTIONS_PER_MOVE_MAX,
            "{per_move} questions a move"
        );
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! A player's body as the server keeps it: its keys ([`crate::character`]), the root motion of
//! its actions and the level's physics alone move it over the level's floors. The client's
//! camera gives only the look direction (the record's yaw: the keys move the body relative to
//! it, and an attack lunges along it); no camera place, camera boom or client place ever moves,
//! lifts or floors the body. Where the client's body parts from the server's, the server's own
//! place pulls the client back: each such pull is a gap of the server's movement, to find from
//! the client's own trace.
//!
//! An attack whose action's animation drives the motion (`AnimationDrivenMotion`,
//! [`AttackMotion`]) moves the body by the animation's root, not by the keys: along the yaw of
//! the record it starts in, with the velocity it keeps, until a movement key ends it from its
//! `CanTransition` marker on, a dodge or a block ends it, or its motion is over. With the keys
//! that yaw is the camera's: the attack's `CameraRelativeFacing` (`playeractions_attack.actionlist`,
//! the `AttackFacing` player setting) faces the camera, and a held movement key neither turns
//! nor moves it (Observed, attack motion study 2026-11-21, the basic attacks the sim starts in
//! 12 retail ledgers, 128 attacks: of the 13 sword and great sword attacks with a key held other
//! than forward alone that moved the place, 11 went 4 to 23 degrees from the camera's forward
//! and 30 to 175 degrees from the keys' direction; a body that went along the keys ran backward
//! on a back key). A pad's tilted stick turns the record's yaw to the stick
//! ([`crate::character::Intent::toward_stick`]): the attack goes where the stick points
//! (Inferred: the pad's `AttackFacing_Alternate` setting, whose default is Unknown; no retail
//! ledger has stick input). The sim learns
//! of an attack after the records of its message moved the body: those records are taken again
//! with the attack's motion ([`TrackedBody::start_attack`]). An ability's fragment with an
//! animation-driven motion moves the body so too, from the record after the message that
//! pressed its key ([`TrackedBody::start_steered_motion`]).

use std::collections::VecDeque;
use std::sync::Arc;

use nw_content::player_attacks::AttackMotion;

use crate::among::CharacterBody;
use crate::character::{
    CapsuleShape, Character, CharacterInput, Intent, MountPaces, Posture, yaw_axes,
};
use crate::equip_load::EquipLoad;
use crate::movement::{Ground, Position};

/// The records a body remembers, to take them again with the motion of an attack that started
/// in them (our choice: an input message holds three records, a resent one up to six).
pub const ATTACK_REWIND_RECORDS: usize = 8;
/// Milliseconds per second.
const MS_PER_SECOND: f32 = 1_000.0;
/// How long after its press a dodge press let go before its attack's cancel window still waits
/// for it, ms. Observed, dodge study 2026-11-29 (284 retail ledgers, retail's own slayer states):
/// of the 1,070 dodge presses in an attack, a hit reaction or a roll whose own roll came late, 947
/// rolled after the key was let go (a median 359 ms after the press); in 348 of them that came
/// before the next press, the roll came 171 to 585 ms after the press (5th to 95th percentile),
/// 653 ms at the 99th, 883 ms at most. The client's own buffer time is Unknown.
pub const DODGE_BUFFER_MS: u64 = 700;

/// How far from the edge of its target's capsule an attack's `Homing` clip leaves the middle of
/// the body, m. Observed, attack motion study 2026-12-01 (`attackmotion` over 284 retail ledgers,
/// attacks retail's own slayer state confirms, no movement key, the nearest mob within 30
/// degrees of the view): from a gap of 1.5 to 4.25 m to the mob's capsule, retail's own place
/// went in until a median 0.59 to 0.76 m was left (0.69 or 0.70 m in five of the seven 0.5 m
/// bins, great sword and spear alike), farther than the animation's root motion goes (2.97 m
/// from 3.5 to 4 m, where the root motion is 1.77 m) and less far than it from a short gap
/// (0.56 m from 1 to 1.5 m); from under 0.5 m it did not move (median 0.00 m, n 60).
pub const HOMING_STOP_GAP_M: f32 = 0.7;
/// When after the attack's start its homing begins to move the body, and when the body is
/// there, ms, for a clip whose root motion goes nowhere forward. Own rule, fitted to the same
/// study: of the way retail went in, a median 7 to 18 % was done 100 ms after the start, 29 to
/// 44 % at 250 ms and 95 to 100 % at 500 ms (five attacks of three weapons, n 182).
const HOMING_FROM_MS: f32 = 70.0;
const HOMING_UNTIL_MS: f32 = 500.0;
/// The least forward root motion, m, whose curve times a homing ([`homing_share`]).
const HOMING_ROOT_MIN_M: f32 = 0.01;

/// The share of its homing's way that an attack of root motion `motion` has gone
/// `since_start_ms` after its start: the share of its clip's forward root motion done then, or,
/// for a clip that goes nowhere forward, [`HOMING_FROM_MS`] to [`HOMING_UNTIL_MS`].
///
/// Observed (VM 2026-12-10 12:47:31, records 5911 to 5924, a hatchet's charged lunge with a
/// target): the client went 0.13, 0.34, 0.48, 0.54, 0.51 and 0.25 m a record, the curve of the
/// clip's root motion, and stood still after 6 records; ours went 0.16 m a record for 13
/// records on the fitted times and ended 1.52 m from the client.
fn homing_share(motion: &AttackMotion, since_start_ms: f32) -> f32 {
    let most = motion
        .offsets
        .iter()
        .map(|[_, forward]| *forward)
        .fold(0.0, f32::max);
    if most < HOMING_ROOT_MIN_M {
        return ((since_start_ms - HOMING_FROM_MS) / (HOMING_UNTIL_MS - HOMING_FROM_MS))
            .clamp(0.0, 1.0);
    }
    (motion.offset_at(since_start_ms)[1] / most).clamp(0.0, 1.0)
}

/// What a body that starts a charge keeps of its velocity, m/s, and how fast that falls, m/s²
/// (`playeractions_attack.actionlist`, `Attack_Start_Charge`, `AnimationDrivenMotion` row
/// `InheritForwardVelocity`: `InheritVelocityMaxSpeed` 6, `Decel` 15).
const CHARGE_KEPT_MAX_MPS: f32 = 6.0;
const CHARGE_KEPT_DECEL_MPS2: f32 = 15.0;
/// The widest angle between a body's facing and its velocity at which its charge keeps the
/// velocity, as a cosine (the row's condition `IfFacingVelocityAngleDiff` at most 45 degrees).
const CHARGE_KEPT_MIN_COS: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// The motion of a charge: the root motion of its clip (`root`, from the content; it stands
/// without one), and the velocity of a body that ran forward, which it keeps
/// ([`TrackedBody::start_charge`]).
fn charge_motion(root: Option<&AttackMotion>) -> AttackMotion {
    let (step_ms, offsets) = root.map_or_else(
        || (MS_PER_SECOND, vec![[0.0; 2]; 2]),
        |root| (root.step_ms, root.offsets.clone()),
    );
    AttackMotion {
        step_ms,
        offsets,
        inherit_velocity: true,
        inherit_max_mps: Some(CHARGE_KEPT_MAX_MPS),
        decel_mps2: [CHARGE_KEPT_DECEL_MPS2; 2],
    }
}

/// One input record for a tracked body.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackInput {
    /// The keys, the look direction's yaw and the frame time.
    pub character: CharacterInput,
    /// The client starts an action in this record, or presses or holds the attack key (an
    /// attack, a charge or an ability: combat, which ends the road boost).
    pub action_started: bool,
}

/// What one record did to a tracked body.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tracked {
    /// Where the body is.
    pub position: Position,
    /// The body stands on a floor: not in a jump or a fall.
    pub on_floor: bool,
}

/// An attack whose animation moves the body.
#[derive(Debug, Clone, PartialEq)]
struct AttackPlay {
    motion: Arc<AttackMotion>,
    /// Its forward on the ground plane, once it started (a unit vector).
    forward: Option<[f32; 2]>,
    /// Ms since it started (below 0: it starts that much later).
    at_ms: f32,
    /// From this long after its start a movement key ends it, ms.
    keys_from_ms: f32,
    /// The velocity it keeps, along its right and its forward, m/s.
    kept_mps: [f32; 2],
    /// A hit reaction: it moves the body along its facing, and neither a key nor a dodge or a
    /// block ends it before `keys_from_ms`.
    held: bool,
    /// The windows a dodge ends it in, ms since its start (`CanDodgeCancel`); `None`: a dodge
    /// ends it at any time.
    dodge_windows_ms: Option<Vec<[f32; 2]>>,
    /// The body its `Homing` clip takes it to ([`TrackedBody::start_attack`]).
    target: Option<CharacterBody>,
    /// How far its homing takes it along its forward, m, once it started toward its target:
    /// this way moves it in place of its animation's root motion.
    homing_m: Option<f32>,
    /// A charge ([`TrackedBody::start_charge`]): it has no end of its own and no movement key
    /// ends it.
    charge: bool,
    /// Ms since start during which `ApplyRotation` / `ApplyCameraRelativeRotation` steers
    /// `forward` toward the camera yaw (0 for unsteered actions).
    steer_until_ms: f32,
}

impl AttackPlay {
    /// An action of motion `motion` that starts `at_ms` from now (below 0: later), whose
    /// movement keys may end it from `keys_from_ms` after its start; `held` for a hit reaction.
    const fn new(motion: Arc<AttackMotion>, keys_from_ms: f32, at_ms: f32, held: bool) -> Self {
        Self {
            motion,
            forward: None,
            at_ms,
            keys_from_ms,
            kept_mps: [0.0; 2],
            held,
            dodge_windows_ms: None,
            target: None,
            homing_m: None,
            charge: false,
            steer_until_ms: 0.0,
        }
    }

    /// Whether a dodge may end it now (`IfCanDodge`): before its start, in one of its cancel
    /// windows, or at any time for an action without them.
    fn dodge_free(&self) -> bool {
        let at_ms = self.at_ms.max(0.0);
        self.dodge_windows_ms.as_ref().is_none_or(|windows| {
            windows
                .iter()
                .any(|[from, until]| (*from..*until).contains(&at_ms))
        })
    }
}

/// One record the body took: where it stood before it, the record's input and its velocity then.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TakenRecord {
    before: Position,
    input: CharacterInput,
    velocity: [f32; 2],
    /// The record held the attack key or started an action ([`TrackInput::action_started`]).
    acting: bool,
}

/// A player's body.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackedBody {
    character: Character,
    /// The attack whose animation moves it.
    attack: Option<AttackPlay>,
    /// Its last records, oldest first ([`ATTACK_REWIND_RECORDS`]).
    taken: VecDeque<TakenRecord>,
    /// The record before held the dodge key.
    dodge_key: bool,
    /// The record before held the block/aim key.
    block_key: bool,
    /// Ms since the dodge press that waits for the attack's cancel window, while one waits.
    dodge_wait_ms: Option<f32>,
    /// A dodge or a block ended its charge while the attack key still plays it: that charge
    /// holds it no more ([`Self::start_charge`], [`Self::end_charge`]).
    charge_broken: bool,
}

impl TrackedBody {
    /// A body standing at `at`.
    pub fn new(at: Position) -> Self {
        Self {
            character: Character::new(at),
            attack: None,
            taken: VecDeque::with_capacity(ATTACK_REWIND_RECORDS),
            dodge_key: false,
            block_key: false,
            dodge_wait_ms: None,
            charge_broken: false,
        }
    }

    /// Where it is.
    pub const fn position(&self) -> Position {
        self.character.position()
    }

    /// Its velocity in the ground plane, m/s.
    pub fn velocity(&self) -> [f32; 2] {
        self.character.velocity()
    }

    /// The yaw its body faces ([`Character::body_yaw`]).
    pub const fn body_yaw(&self) -> Option<f32> {
        self.character.body_yaw()
    }

    /// The server started an attack of motion `motion` `since_ms` ago (below 0: it starts that
    /// much later), whose movement keys may end it from `keys_from_ms` after its start and a
    /// dodge in `dodge_windows_ms` (ms since its start, `CanDodgeCancel`; `None`: at any time):
    /// its animation moves the body from then on, or, with the target `target` of its `Homing`
    /// clip, the clip does: it takes the body straight toward the target until
    /// [`HOMING_STOP_GAP_M`] is left to the target's capsule, and not at all from nearer. A
    /// dodge pressed outside the windows waits for the next one while its key is held, and up to [`DODGE_BUFFER_MS`] after the press once
    /// it is let go; then the body rolls. The records the body took since its start are taken
    /// again with its motion, over `ground` with the sea at `sea_level_m`. Gives where it
    /// started: where the body stood before the first record taken again, else where it stands.
    pub fn start_attack(
        &mut self,
        motion: Arc<AttackMotion>,
        (keys_from_ms, dodge_windows_ms): (f32, Option<Vec<[f32; 2]>>),
        target: Option<CharacterBody>,
        since_ms: f32,
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) -> Position {
        self.charge_broken = false;
        self.start_play(
            |at_ms| AttackPlay {
                dodge_windows_ms,
                target,
                ..AttackPlay::new(motion, keys_from_ms, at_ms, false)
            },
            since_ms,
            ground,
            sea_level_m,
        )
    }

    /// The charge of a combo step started `since_ms` ago: the attack key went down and its
    /// charge plays until the key's attack starts ([`Self::start_attack`]) or the charge ends
    /// with none ([`Self::end_charge`]). The movement keys move the body no more: the client's
    /// charge is a full-body action whose animation alone moves the body
    /// (`playeractions_attack.actionlist`, `Attack_Start_Charge` and its combo steps:
    /// `AnimationDrivenMotion`, no movement activity; the attacks of a magic weapon play on the
    /// upper body and are no such action, external condition `UseUpperBodyAttacks`). A body
    /// that ran along its facing keeps its velocity, which falls
    /// ([`CHARGE_KEPT_MAX_MPS`], [`CHARGE_KEPT_DECEL_MPS2`], [`CHARGE_KEPT_MIN_COS`]); a dodge or
    /// a block ends the charge (`DeactivationCondition`: `IfInput` `block`). It ends the motion
    /// of the attack before it: the charge's action takes that attack's place. The records the
    /// body took since the charge's start are taken again, as an attack's.
    ///
    /// Observed, retail newchar 2026-09-18, the tutorial sword from 85.57 s: back and right keys
    /// held through the charge of the charged attack that started at 86.01 s; retail's own place
    /// did not move in those 0.4 s, and the keys alone took the body 2.2 m. Attack speed study
    /// 2026-12-01 (`navspeed` over 284 retail ledgers): with the forward key held through three
    /// or more attack presses retail's speed was a median 0.0 m/s for 1.5 s (1,238 cases), and
    /// from a sprint it fell 3.4, 1.6, 0.8, 0.4, 0.0 m/s in steps of 100 ms (120 cases).
    /// The charge's clip moves the body by its root motion (`root`, [`charge_motion`]), as an
    /// attack's clip does (Inferred: the charge actions drive the body by their animation, and
    /// the clips of some move it, up to 1.5 m for the rapier); a charge without one stands.
    pub fn start_charge(
        &mut self,
        root: Option<&AttackMotion>,
        since_ms: f32,
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) {
        if self.is_charging() || self.charge_broken {
            return;
        }
        let motion = Arc::new(charge_motion(root));
        self.start_play(
            |at_ms| AttackPlay {
                charge: true,
                ..AttackPlay::new(motion, f32::INFINITY, at_ms, false)
            },
            since_ms,
            ground,
            sea_level_m,
        );
    }

    /// The charge ended with no attack (a release that starts none, a weapon change): the keys
    /// move the body again.
    pub fn end_charge(&mut self) {
        self.charge_broken = false;
        if self.is_charging() {
            self.attack = None;
        }
    }

    /// Whether a charge holds it ([`Self::start_charge`]).
    pub fn is_charging(&self) -> bool {
        self.attack.as_ref().is_some_and(|play| play.charge)
    }

    /// The yaw (the convention of [`yaw_axes`]) of the attack, charge or ability whose
    /// animation moves the body now: the way the body faces while it lunges. `None` before its
    /// motion starts, for a hit reaction (its motion is a push, not a turn) and with no such
    /// action.
    pub fn attack_yaw(&self) -> Option<f32> {
        self.attack
            .as_ref()
            .filter(|play| !play.held)
            .and_then(|play| play.forward)
            .map(|[x, y]| (-x).atan2(y))
    }

    /// Starts the action `play` makes from the time since its start (ms; below 0: it starts
    /// that much later), `since_ms` ago: the records the body took since then are taken again
    /// with it. Gives where it started: where the body stood before the first record taken
    /// again, else where it stands.
    fn start_play(
        &mut self,
        play: impl FnOnce(f32) -> AttackPlay,
        since_ms: f32,
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) -> Position {
        let mut rewind = 0;
        let mut rewound_ms = 0.0;
        for record in self.taken.iter().rev() {
            if rewound_ms >= since_ms {
                break;
            }
            rewound_ms += record.input.dt_s * MS_PER_SECOND;
            rewind += 1;
        }
        let again: Vec<TakenRecord> = self.taken.drain(self.taken.len() - rewind..).collect();
        self.attack = Some(play(since_ms - rewound_ms));
        self.character.start_attack_motion();
        self.dodge_wait_ms = None;
        let Some(first) = again.first() else {
            return self.character.position();
        };
        let started = first.before;
        self.character.land_at(started);
        self.dodge_key = first.input.intent.dodge;
        self.block_key = first.input.intent.block;
        for record in again {
            let (driven, input) = self.attack_motion(record.input, record.velocity, record.acting);
            self.remember(record.input, record.acting);
            match driven {
                Some(driven) => {
                    self.character
                        .step_driven(input, driven, ground, sea_level_m);
                }
                None => {
                    self.character.step(input, ground, sea_level_m);
                }
            }
        }
        started
    }

    /// A hit reaction of motion `motion` starts now (`playeractions_reaction.actionlist`: the
    /// `Reaction` actions' `CharacterRelativeMovement` speed 0 and their `ReactionMotion`): its
    /// animation moves the body along its facing, and its keys, its dodge and its block move it
    /// no more until `keys_from_ms` after the start, when a movement key ends it.
    pub fn start_reaction(&mut self, motion: Arc<AttackMotion>, keys_from_ms: f32) {
        self.attack = Some(AttackPlay::new(motion, keys_from_ms, 0.0, true));
        self.character.start_attack_motion();
    }

    /// An ability's fragment of motion `motion` started `since_ms` ago (below 0: it starts that
    /// much later): the records the body took since its start are taken again with it, over
    /// `ground` with the sea at `sea_level_m`, as an attack's ([`Self::start_attack`]); its
    /// animation moves the body as an attack's does, from the keys of its first record or else
    /// the camera's forward, until a movement key ends it from `keys_from_ms` after its start
    /// on, a dodge or a block ends it, or its motion is over. Its `ApplyRotation` /
    /// `ApplyCameraRelativeRotation` markers steer it along the camera yaw until `steer_until_ms`
    /// after its start (live 2026-12-05 `live-20261205b` c=1929..1953: `Ability_Flail_Slam`
    /// steers for `0..533 ms` and locks facing thereafter). Gives where it started.
    ///
    /// Observed, retail `12a_msq_15_defeatnavigator` from 182.13 s
    /// (`Ability_Greatsword_DashAttack`, ability key 1, no movement key): the own place went
    /// 6.2 m along the camera's forward (3 to 8 degrees off) within 1.0 s of the press and
    /// stopped, where the fragment's root motion goes 6.1 m in 1.1 s; the keys alone left the
    /// body standing. Observed (VM 2026-12-10, fire staff `Burnout` loop dash): the client started
    /// the dash in record 7521 and ours, started at 0 ms in the tick after, in 7523: 2.02 m apart
    /// and a 1.88 m pull at 7524.
    pub fn start_steered_motion(
        &mut self,
        motion: Arc<AttackMotion>,
        (keys_from_ms, steer_until_ms): (f32, f32),
        since_ms: f32,
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) -> Position {
        self.start_play(
            |at_ms| AttackPlay {
                steer_until_ms: steer_until_ms.max(0.0),
                ..AttackPlay::new(motion, keys_from_ms, at_ms, false)
            },
            since_ms,
            ground,
            sea_level_m,
        )
    }

    /// A dodge breaks the hit reaction out (`playeractions_dodge.actionlist`,
    /// `Dodge_Stunlock`): the reaction's motion stops at once and the keys and the dodge move the
    /// body again. An attack's motion goes on.
    pub fn break_reaction(&mut self) {
        if self.attack.as_ref().is_some_and(|play| play.held) {
            self.attack = None;
        }
    }

    /// Keeps `input` among the records it took, with where it stands and its velocity now;
    /// `acting` for a record that held the attack key or started an action.
    fn remember(&mut self, input: CharacterInput, acting: bool) {
        if self.taken.len() == ATTACK_REWIND_RECORDS {
            self.taken.pop_front();
        }
        self.taken.push_back(TakenRecord {
            before: self.character.position(),
            input,
            velocity: self.character.velocity(),
            acting,
        });
    }

    /// The motion of the attack under way in the record of `input` (m on the ground plane),
    /// when its animation moves the body, and the record's input for the character: with a
    /// dodge press when a waiting one goes now; a body of velocity `velocity` that starts it
    /// keeps what its motion keeps of that. `None` when no attack moves it (a dodge in its
    /// window, a block, a movement key past its marker, the motion's end or an ability step the
    /// keys move ends it). In a record
    /// that holds the attack key or starts an action (`acting`) a movement key does not end an
    /// attack: the key's next charge or attack comes before the keys' motion (Own rule; the
    /// client starts `Attack_Start_Charge` from the held `attack_primary_virtual` input).
    fn attack_motion(
        &mut self,
        input: CharacterInput,
        velocity: [f32; 2],
        acting: bool,
    ) -> (Option<[f32; 2]>, CharacterInput) {
        let pressed = input.intent.dodge && !self.dodge_key;
        self.dodge_key = input.intent.dodge;
        let block_pressed = input.intent.block && !self.block_key;
        self.block_key = input.intent.block;
        let at = self.character.position();
        // An ability step that the keys move ([`Character::ability_keys`]: the great axe's
        // Whirlwind) leaves the body to the keys: its fragment root does not hold it.
        if self.character.ability_keys().is_some() {
            self.attack = None;
        }
        let Some(play) = self.attack.as_mut() else {
            self.dodge_wait_ms = None;
            return (None, input);
        };
        let CharacterInput { intent, yaw, dt_s } = input;
        let dt_ms = dt_s * MS_PER_SECOND;
        #[allow(clippy::cast_precision_loss, reason = "a buffer of under a second")]
        let buffer_ms = DODGE_BUFFER_MS as f32;
        self.dodge_wait_ms = if pressed {
            Some(0.0)
        } else {
            self.dodge_wait_ms
                .map(|waited| waited + dt_ms)
                .filter(|waited| intent.dodge || *waited <= buffer_ms)
        };
        let free = play.at_ms >= play.keys_from_ms;
        // A homing goes on to its end past a shorter animation.
        let length_ms = play.motion.length_ms();
        let length_ms = play
            .target
            .map_or(length_ms, |_| length_ms.max(HOMING_UNTIL_MS));
        let by_keys = free && intent.moves() && (play.held || !acting);
        let over = !play.charge && (play.at_ms >= length_ms || by_keys);
        let dodges = if play.held {
            intent.dodge && free
        } else {
            self.dodge_wait_ms.is_some() && play.dodge_free()
        };
        // Holding right-click before an ability starts (for example Hatchet aim -> Raging Torrent,
        // live 2026-12-05 `live-20261205a` c=1504/5562) must not cancel the new attack or ability
        // root motion on frame 1; only a fresh block press cancels a non-charge motion (while a
        // held right-click still ends an active charge).
        let blocks = (play.charge && intent.block) || (block_pressed && (free || !play.held));
        if dodges || blocks || over {
            // A hit reaction's dodge goes by its own rule (the sim's breakout:
            // [`TrackedBody::break_reaction`]); an attack's waiting dodge goes now.
            let held = play.held;
            self.charge_broken = play.charge;
            self.attack = None;
            if held {
                self.dodge_wait_ms = None;
                return (None, input);
            }
            return (None, self.with_waiting_dodge(input));
        }
        let to_ms = play.at_ms + dt_ms;
        if to_ms <= 0.0 {
            play.at_ms = to_ms;
            return (None, input);
        }
        let toward_target = play.target.and_then(|target| {
            // Toward the nearest point of its middle line: a lying body is met along it.
            let near = target.nearest_middle(at.x, at.y);
            let to = [near[0] - at.x, near[1] - at.y];
            let distance = to[0].hypot(to[1]);
            (distance > f32::EPSILON).then(|| {
                let way = (distance - target.radius_m - HOMING_STOP_GAP_M).max(0.0);
                ([to[0] / distance, to[1] / distance], way)
            })
        });
        let forward = match (play.forward, toward_target) {
            (Some(prev), _)
                if play.homing_m.is_none()
                    && play.steer_until_ms > 0.0
                    && play.at_ms < play.steer_until_ms =>
            {
                // Steer lunge facing toward camera yaw while `ApplyRotation` /
                // `ApplyCameraRelativeRotation` holds (`ApplyRotationFast` snaps in the final
                // ~67 ms of the window, live 2026-12-05 `live-20261205b` c=1936..1945).
                let cur_yaw = (-prev[0]).atan2(prev[1]);
                let mut diff = yaw - cur_yaw;
                while diff > std::f32::consts::PI {
                    diff -= std::f32::consts::TAU;
                }
                while diff < -std::f32::consts::PI {
                    diff += std::f32::consts::TAU;
                }
                let fast = play.steer_until_ms - play.at_ms <= 75.0;
                let next_yaw = if fast {
                    yaw
                } else {
                    let alpha = 1.0 - (1.0 - 0.33_f32).powf(dt_s * 30.0);
                    cur_yaw + diff * alpha
                };
                yaw_axes(next_yaw).0
            }
            (Some(forward), _) => forward,
            (None, Some((forward, way))) => {
                play.homing_m = Some(way);
                forward
            }
            (None, None) => {
                let forward = yaw_axes(yaw).0;
                let right = [forward[1], -forward[0]];
                let along = |axis: [f32; 2]| velocity[0] * axis[0] + velocity[1] * axis[1];
                let kept = [along(right), along(forward)];
                let speed = kept[0].hypot(kept[1]);
                // In CryEngine `AnimationDrivenMotion`, omitting `InheritVelocityMaxSpeed`
                // defaults to `0.0` (live 2026-12-05 `live-20261205b` c=1929..1936:
                // `Ability_Flail_Slam` has `inherit_velocity: true, inherit_max_mps: None` and
                // moves by its exact root motion with 0 inherited velocity).
                let limit = play.motion.inherit_max_mps.unwrap_or(0.0);
                // A charge keeps the velocity of a body that ran along its facing only.
                let kept_here = !play.charge || kept[1] >= speed * CHARGE_KEPT_MIN_COS;
                let share = if play.motion.inherit_velocity && kept_here && speed > f32::EPSILON {
                    (limit / speed).min(1.0)
                } else {
                    0.0
                };
                play.kept_mps = [kept[0] * share, kept[1] * share];
                forward
            }
        };
        play.forward = Some(forward);
        let right = [forward[1], -forward[0]];
        let from_ms = play.at_ms.max(0.0);
        let offset_at = |since_start_ms: f32| match play.homing_m {
            Some(way) => [0.0, way * homing_share(&play.motion, since_start_ms)],
            None => play.motion.offset_at(since_start_ms),
        };
        let (from, to) = (offset_at(from_ms), offset_at(to_ms));
        let run_s = (to_ms - from_ms) / MS_PER_SECOND;
        let mut local = [0.0; 2];
        for axis in 0..2 {
            local[axis] = to[axis] - from[axis] + play.kept_mps[axis] * run_s;
            let fall = play.motion.decel_mps2[axis] * run_s;
            play.kept_mps[axis] = if play.kept_mps[axis] > 0.0 {
                (play.kept_mps[axis] - fall).max(0.0)
            } else {
                (play.kept_mps[axis] + fall).min(0.0)
            };
        }
        play.at_ms = to_ms;
        (
            Some([
                right[0] * local[0] + forward[0] * local[1],
                right[1] * local[0] + forward[1] * local[1],
            ]),
            input,
        )
    }

    /// `input` with the dodge press of the waiting dodge, when one waits: the character rolls
    /// in this record ([`Character::forget_dodge_key`]).
    fn with_waiting_dodge(&mut self, input: CharacterInput) -> CharacterInput {
        if self.dodge_wait_ms.take().is_none() {
            return input;
        }
        self.character.forget_dodge_key();
        CharacterInput {
            intent: Intent {
                dodge: true,
                ..input.intent
            },
            ..input
        }
    }

    /// Its equip load category changes to `load` ([`Character::set_equip_load`]).
    pub const fn set_equip_load(&mut self, load: EquipLoad) {
        self.character.set_equip_load(load);
    }

    /// What the player's script runner gives the body for the next record: its facing and its
    /// clip-driven motion ([`Character::set_action_motion`]).
    pub const fn set_action_motion(&mut self, motion: crate::character::ActionMotion) {
        self.character.set_action_motion(motion);
    }

    /// The facing entry the script runner gave for the next record
    /// ([`Character::action_facing`]).
    #[must_use]
    pub fn action_facing(&self) -> Option<crate::character::BodyFacing> {
        self.character.action_facing()
    }

    /// Whether it faces the camera and strafes ([`Character::set_faces_camera`]).
    pub const fn set_faces_camera(&mut self, faces_camera: bool) {
        self.character.set_faces_camera(faces_camera);
    }

    /// Right-click on the current drawn weapon is a block rather than an aim
    /// ([`Character::set_blocks_not_aims`]).
    pub const fn set_blocks_not_aims(&mut self, blocks_not_aims: bool) {
        self.character.set_blocks_not_aims(blocks_not_aims);
    }

    /// The player's runner plays `Idle` on its base layer ([`Character::set_base_idle`]).
    pub const fn set_base_idle(&mut self, base_idle: bool) {
        self.character.set_base_idle(base_idle);
    }

    /// The traversal action the player's runner runs, with its clip
    /// ([`Character::set_traversal`]).
    pub fn set_traversal(
        &mut self,
        traversal: Option<nw_formats::mannequin_motion::Traversal>,
        clip: crate::character::TraversalClip,
    ) {
        self.character.set_traversal(traversal, clip);
    }

    /// The slide of the player's `Sprint_*_180` turn clip ([`Character::set_sprint_180_root`]).
    pub const fn set_sprint_180_root(&mut self, root: Option<crate::character::Sprint180Root>) {
        self.character.set_sprint_180_root(root);
    }

    /// Whether the runner plays a side sprint 180 ([`Character::set_sprint_180_turns`]).
    pub const fn set_sprint_180_turns(&mut self, turns: bool) {
        self.character.set_sprint_180_turns(turns);
    }

    /// The way the body's traversal detection looks
    /// ([`crate::traversal::TraversalFacts::ahead`], [`Character::traversal_way`]).
    pub const fn traversal_way(&self) -> [f32; 2] {
        self.character.traversal_way()
    }

    /// Its equip load category.
    pub const fn equip_load(&self) -> EquipLoad {
        self.character.equip_load()
    }

    /// A held `NoSprint` effect keeps it from sprinting ([`Character::set_no_sprint`]).
    pub const fn set_no_sprint(&mut self, no_sprint: bool) {
        self.character.set_no_sprint(no_sprint);
    }

    /// A held jump pad effect scales the body's next jump ([`Character::set_jump_pad`]).
    pub const fn set_jump_pad(&mut self, jump_pad: Option<crate::JumpScale>) {
        self.character.set_jump_pad(jump_pad);
    }

    /// A fragment's `ForceWalk` marker holds the body at walk speed ([`Character::set_force_walk`]).
    pub const fn set_force_walk(&mut self, force_walk: bool) {
        self.character.set_force_walk(force_walk);
    }

    /// Whether the road boost speeds up its sprint.
    pub fn has_road_boost(&self) -> bool {
        self.character.has_road_boost()
    }

    /// A hit on it: combat, which ends the road boost while its action is on
    /// ([`Character::enter_combat`]).
    pub const fn enter_combat(&mut self) {
        self.character.enter_combat();
    }

    /// It gets on a mount with `paces` ([`Character::mount`]).
    pub const fn mount(&mut self, paces: MountPaces) {
        self.character.mount(paces);
    }

    /// It gets off its mount ([`Character::dismount`]).
    pub const fn dismount(&mut self) {
        self.character.dismount();
    }

    /// Whether it rides a mount.
    pub const fn is_mounted(&self) -> bool {
        self.character.is_mounted()
    }

    /// Its mount dashes, or stops dashing ([`Character::set_mount_dash`]).
    pub const fn set_mount_dash(&mut self, dashing: bool) {
        self.character.set_mount_dash(dashing);
    }

    /// The walk key gives its mount's slow walk, or its walk.
    pub const fn set_mount_slow_walk(&mut self, slow_walk: bool) {
        self.character.set_mount_slow_walk(slow_walk);
    }

    /// Whether it stands on a floor: not in a jump or a fall (the landing of a fall, for its
    /// damage).
    pub const fn is_grounded(&self) -> bool {
        self.character.is_grounded()
    }

    /// Whether it is off its floor: lifted in a jump or falling ([`Character::is_lifted`]).
    pub const fn is_lifted(&self) -> bool {
        self.character.is_lifted()
    }

    /// Whether it swims.
    pub const fn is_swimming(&self) -> bool {
        self.character.is_swimming()
    }

    /// Whether it is in a land dodge ([`Character::is_dodging`]): a dodge press in it starts
    /// none.
    pub const fn is_dodging(&self) -> bool {
        self.character.is_dodging()
    }

    /// How it holds itself: standing, crouching or prone.
    pub const fn posture(&self) -> Posture {
        self.character.posture()
    }

    /// The shape of its capsule now ([`Character::capsule_shape`]).
    pub const fn capsule_shape(&self) -> CapsuleShape {
        self.character.capsule_shape()
    }

    /// The server puts it at `at` (a spawn, a teleport, a push): it stands there.
    pub fn stand_at(&mut self, at: Position) {
        self.character.stand_at(at);
        self.attack = None;
        self.taken.clear();
    }

    /// The body as a handoff carries it to the next sim: its motion, facing, jump, dodge, climb
    /// and mount pace go on there ([`Self::go_on_as`]).
    pub const fn carried(&self) -> Character {
        self.character
    }

    /// It goes on at `at` as `character`, the body a handoff carried from the sim before
    /// ([`Self::carried`]): with its speed and facing, not standing as after a server move
    /// ([`Self::stand_at`]). The attack the sim before followed and its records stay there.
    pub fn go_on_as(&mut self, mut character: Character, at: Position) {
        character.go_on_at(at);
        self.character = character;
        self.attack = None;
        self.taken.clear();
    }

    /// The server puts it at `at` in the air (a teleport, a respawn): it falls from there to the
    /// floor it finds.
    pub fn drop_at(&mut self, at: Position) {
        self.character.drop_at(at);
        self.attack = None;
        self.taken.clear();
    }

    /// Moves it by one input record over `ground`, with the sea at `sea_level_m`: by the
    /// record's keys, or by the motion of the action that moves it.
    pub fn record(
        &mut self,
        input: TrackInput,
        ground: &(impl Ground + ?Sized),
        sea_level_m: f32,
    ) -> Tracked {
        if input.action_started {
            self.character.enter_combat();
        }
        let (driven, character_input) = self.attack_motion(
            input.character,
            self.character.velocity(),
            input.action_started,
        );
        self.remember(input.character, input.action_started);
        match driven {
            Some(driven) => {
                self.character
                    .step_driven(character_input, driven, ground, sea_level_m);
            }
            None => {
                self.character.step(character_input, ground, sea_level_m);
            }
        }
        Tracked {
            position: self.character.position(),
            on_floor: self.character.is_grounded(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character::{CharacterInput, Intent, yaw_axes};

    const DT: f32 = 1.0 / 30.0;
    const SEA: f32 = -100.0;
    /// The height of the flat ground.
    const GROUND_Z: f32 = 10.0;
    /// The height of a target's capsule.
    const TARGET_HEIGHT_M: f32 = 1.8;

    struct Flat;

    impl Ground for Flat {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z)
        }
    }

    fn start() -> Position {
        Position {
            x: 100.0,
            y: 100.0,
            z: GROUND_Z,
        }
    }

    /// An attack whose animation moves its player 1 m forward over 300 ms.
    fn lunge() -> Arc<AttackMotion> {
        Arc::new(AttackMotion {
            step_ms: 100.0,
            offsets: vec![[0.0, 0.0], [0.0, 0.2], [0.0, 0.6], [0.0, 1.0]],
            inherit_velocity: false,
            inherit_max_mps: None,
            decel_mps2: [0.0; 2],
        })
    }

    /// A record of keys alone with the look direction's yaw `yaw`.
    fn keys(forward: i8, yaw: f32) -> TrackInput {
        TrackInput {
            character: CharacterInput {
                intent: Intent {
                    forward,
                    ..Intent::default()
                },
                yaw,
                dt_s: DT,
            },
            action_started: false,
        }
    }

    /// How close two places count as the same, m.
    const CLOSE: f32 = 1e-3;
    /// Records of 1/30 s in the lunge's 300 ms.
    const LUNGE_RECORDS: usize = 9;
    /// Records of 1/30 s in its first 100 ms.
    const FIRST_STEP_RECORDS: usize = 3;
    /// How long an attack may run before a movement key ends it, ms: longer than the lunge.
    const NO_KEYS_MS: f32 = 1_000.0;

    #[test]
    fn an_attack_moves_the_body_by_its_animation_toward_the_camera_not_by_the_keys() {
        // A quarter turn: the camera looks along -x.
        let yaw = std::f32::consts::FRAC_PI_2;
        let mut body = TrackedBody::new(start());
        body.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &Flat, SEA);
        for _ in 0..LUNGE_RECORDS {
            body.record(keys(0, yaw), &Flat, SEA);
        }
        let at = body.position();
        assert!(
            (at.x - (start().x - 1.0)).abs() < CLOSE && (at.y - start().y).abs() < CLOSE,
            "{at:?}"
        );
        body.stand_at(start());
        body.record(keys(0, yaw), &Flat, SEA);
        assert_eq!(body.position(), start(), "a server move ends the attack");
    }

    /// A movement key held at the attack's start does not turn it: the keyboard's attack faces
    /// the camera (`CameraRelativeFacing`; retail: a back key held through a great sword's first
    /// swing at 423.0 s of the newchar tutorial, the own place went 2.2 m, 11 degrees from the
    /// camera's forward), and a pad's tilted stick, which turns the record's yaw, sends it where
    /// the stick points.
    #[test]
    fn an_attack_goes_along_the_record_s_yaw_whatever_the_keys() {
        let mut back = TrackedBody::new(start());
        back.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &Flat, SEA);
        for _ in 0..LUNGE_RECORDS {
            back.record(keys(-1, 0.0), &Flat, SEA);
        }
        let at = back.position();
        assert!(
            (at.y - (start().y + 1.0)).abs() < CLOSE && (at.x - start().x).abs() < CLOSE,
            "a back key: along the camera's forward, {at:?}"
        );
        // A stick tilted right under a camera along +y: the record's yaw turns to the stick
        // (`Intent::toward_stick`).
        let (stick, yaw) = Intent::default()
            .with_stick(Some([1.0, 0.0]))
            .toward_stick(0.0);
        let mut pad = TrackedBody::new(start());
        pad.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &Flat, SEA);
        for _ in 0..LUNGE_RECORDS {
            let mut record = keys(0, yaw);
            record.character.intent = stick;
            pad.record(record, &Flat, SEA);
        }
        let at = pad.position();
        let facing = yaw_axes(yaw).0;
        assert!(
            (at.x - (start().x + facing[0])).abs() < CLOSE
                && (at.y - (start().y + facing[1])).abs() < CLOSE,
            "a stick: where it points, {at:?}"
        );
    }

    /// An ability's fragment starts with the record after the message that pressed its key
    /// ([`TrackedBody::start_steered_motion`]): the records taken before stay as they were, and its
    /// motion carries the body on from there along the camera's forward, with no movement key.
    #[test]
    fn an_ability_s_motion_starts_with_the_next_record_along_the_camera() {
        // A quarter turn: the camera looks along -x.
        let yaw = std::f32::consts::FRAC_PI_2;
        let mut body = TrackedBody::new(start());
        body.record(keys(1, yaw), &Flat, SEA);
        let pressed_at = body.position();
        body.start_steered_motion(lunge(), (NO_KEYS_MS, 0.0), 0.0, &Flat, SEA);
        assert_eq!(
            body.position(),
            pressed_at,
            "the press's record is not taken again"
        );
        for _ in 0..LUNGE_RECORDS {
            body.record(keys(0, yaw), &Flat, SEA);
        }
        let at = body.position();
        assert!(
            (at.x - (pressed_at.x - 1.0)).abs() < CLOSE && (at.y - pressed_at.y).abs() < CLOSE,
            "{at:?}"
        );
    }

    /// Fix plan 2026-12-10 step 11 (VM, fire staff `Burnout` loop dash, records 7521 to 7524):
    /// an ability's fragment that started records ago moves the body from that start, the
    /// records since then taken again with its motion, as the client's body did.
    #[test]
    fn an_ability_strike_moves_the_body_from_its_fragment_start_record() {
        // The lunge's root motion 100 ms in.
        const FIRST_STEP_M: f32 = 0.2;
        #[allow(clippy::cast_precision_loss, reason = "a few records")]
        let since_ms = FIRST_STEP_RECORDS as f32 * DT * MS_PER_SECOND;
        let mut body = TrackedBody::new(start());
        for _ in 0..FIRST_STEP_RECORDS {
            body.record(keys(1, 0.0), &Flat, SEA);
        }
        let started = body.start_steered_motion(lunge(), (NO_KEYS_MS, 0.0), since_ms, &Flat, SEA);
        assert_eq!(started, start(), "it started where the body stood then");
        let at = body.position();
        assert!(
            (at.y - start().y - FIRST_STEP_M).abs() < CLOSE && (at.x - start().x).abs() < CLOSE,
            "the records since its start went its root motion, not the keys: {at:?}"
        );
    }

    #[test]
    fn already_held_block_does_not_cancel_new_ability_root_motion_on_frame_one() {
        // Live 2026-12-05 (`live-20261205a` c=1504/5562): starting Raging Torrent while already
        // holding right-click aim must not cancel the 1.90 m forward lunge on frame 1; a fresh
        // right-click press after release still cancels it.
        let yaw = std::f32::consts::FRAC_PI_2;
        let mut body = TrackedBody::new(start());
        let mut holding_aim = keys(0, yaw);
        holding_aim.character.intent.block = true;
        body.record(holding_aim, &Flat, SEA);
        let started_at = body.position();
        body.start_steered_motion(lunge(), (NO_KEYS_MS, 0.0), 0.0, &Flat, SEA);
        for _ in 0..LUNGE_RECORDS {
            body.record(holding_aim, &Flat, SEA);
        }
        let at = body.position();
        assert!(
            (at.x - (started_at.x - 1.0)).abs() < CLOSE && (at.y - started_at.y).abs() < CLOSE,
            "already-held right-click must not cancel ability lunge: {at:?} vs {started_at:?}"
        );

        // Releasing and pressing block freshly still cancels an active lunge.
        for _ in 0..10 {
            body.record(keys(0, yaw), &Flat, SEA);
        }
        let second_start = body.position();
        body.start_steered_motion(lunge(), (NO_KEYS_MS, 0.0), 0.0, &Flat, SEA);
        body.record(holding_aim, &Flat, SEA);
        assert!(
            (body.position().x - second_start.x).abs() < CLOSE,
            "fresh block press cancels lunge: {:?}",
            body.position()
        );
    }

    #[test]
    fn steered_ability_motion_turns_with_camera_and_zero_inherits_when_max_none() {
        const STEER_UNTIL_MS: f32 = 200.0;
        // Live 2026-12-05 (`live-20261205b` c=1929..1953, `Ability_Flail_Slam`):
        // (1) `inherit_velocity: true` with `inherit_max_mps: None` inherits 0 velocity (CryEngine
        // default `InheritVelocityMaxSpeed = 0`), not +5.5 m/s sprint speed.
        // (2) `steer_until_ms = 533` steers the lunge toward camera yaw during 0..533 ms and locks
        // facing afterward.
        let mut motion = (*lunge()).clone();
        motion.inherit_velocity = true;
        motion.inherit_max_mps = None;
        let motion = Arc::new(motion);

        let mut body = TrackedBody::new(start());
        // Sprint along +y (yaw = 0) before starting the ability.
        for _ in 0..15 {
            body.record(keys(1, 0.0), &Flat, SEA);
        }
        let started_at = body.position();
        body.start_steered_motion(motion, (NO_KEYS_MS, STEER_UNTIL_MS), 0.0, &Flat, SEA);
        // Rotate camera to +x (-PI/2) halfway through the lunge.
        for i in 0..LUNGE_RECORDS {
            let yaw = if i < 2 {
                0.0
            } else {
                -std::f32::consts::FRAC_PI_2
            };
            body.record(keys(0, yaw), &Flat, SEA);
        }
        let end = body.position();
        let moved_m = (end.x - started_at.x).hypot(end.y - started_at.y);
        assert!(
            moved_m < 1.15,
            "inherit_max_mps=None must not add 5.5 m/s sprint velocity on top of 1 m lunge: moved {moved_m} m"
        );
        assert!(
            end.x - started_at.x > 0.35,
            "steered lunge must curve toward +x camera yaw: dx={}",
            end.x - started_at.x
        );
    }

    /// Others see a player face the way its attack lunges ([`TrackedBody::attack_yaw`]):
    /// the camera's forward for a still stick or keys, the stick's way for a tilted stick; a hit
    /// reaction pushes the body and turns nothing.
    #[test]
    fn an_attack_gives_the_yaw_it_lunges_along_and_a_reaction_none() {
        const CAMERA_YAW: f32 = std::f32::consts::FRAC_PI_2;
        let mut keyboard = TrackedBody::new(start());
        keyboard.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &Flat, SEA);
        assert_eq!(keyboard.attack_yaw(), None, "before its motion starts");
        keyboard.record(keys(-1, CAMERA_YAW), &Flat, SEA);
        let yaw = keyboard.attack_yaw().expect("lunging");
        assert!(
            (yaw - CAMERA_YAW).abs() < CLOSE,
            "a back key: the camera, {yaw}"
        );
        let (stick, stick_yaw) = Intent::default()
            .with_stick(Some([1.0, 0.0]))
            .toward_stick(CAMERA_YAW);
        let mut pad = TrackedBody::new(start());
        pad.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &Flat, SEA);
        let mut record = keys(0, stick_yaw);
        record.character.intent = stick;
        pad.record(record, &Flat, SEA);
        let yaw = pad.attack_yaw().expect("lunging");
        assert!(
            (yaw - stick_yaw).abs() < CLOSE,
            "a tilted stick: its way, {yaw}"
        );
        for _ in 0..=LUNGE_RECORDS {
            pad.record(keys(0, stick_yaw), &Flat, SEA);
        }
        assert_eq!(pad.attack_yaw(), None, "after its motion");
        let mut hit = TrackedBody::new(start());
        hit.start_reaction(lunge(), NO_KEYS_MS);
        hit.record(keys(0, CAMERA_YAW), &Flat, SEA);
        assert_eq!(hit.attack_yaw(), None, "a hit reaction");
    }

    #[test]
    fn a_hit_reaction_holds_the_keys_and_the_dodge_until_its_free_point() {
        // A stagger that pushes the body 1 m along its facing (+y) over 300 ms, free from 200 ms.
        let mut body = TrackedBody::new(start());
        body.start_reaction(lunge(), 200.0);
        let dodge = TrackInput {
            character: CharacterInput {
                intent: Intent {
                    forward: -1,
                    dodge: true,
                    ..Intent::default()
                },
                yaw: 0.0,
                dt_s: DT,
            },
            ..keys(0, 0.0)
        };
        for _ in 0..FIRST_STEP_RECORDS {
            body.record(dodge, &Flat, SEA);
        }
        assert!(
            (body.position().y - (start().y + 0.2)).abs() < CLOSE,
            "the reaction's motion, not the back key or the dodge: {:?}",
            body.position()
        );
        for _ in FIRST_STEP_RECORDS..LUNGE_RECORDS {
            body.record(keys(1, 0.0), &Flat, SEA);
        }
        assert!(
            body.position().y > start().y + 0.6 + CLOSE,
            "a key from the free point moves the body by itself: {:?}",
            body.position()
        );
    }

    #[test]
    fn a_dodge_pressed_outside_the_attack_s_windows_rolls_at_the_next_with_keyboard_and_controller()
    {
        // Dodge study 2026-11-29: 947 retail presses in an attack rolled at its window after the
        // key was let go. The lunge's cancel windows: its first 50 ms and from 200 ms.
        const WINDOWS_MS: [[f32; 2]; 2] = [[0.0, 50.0], [200.0, NO_KEYS_MS]];
        const PRESS_RECORD: usize = 2;
        const WINDOW_RECORD: usize = 6;
        let back = |stick: bool, dodge: bool| TrackInput {
            character: CharacterInput {
                intent: Intent {
                    dodge,
                    ..if stick {
                        Intent::default().with_stick(Some([0.0, -1.0]))
                    } else {
                        Intent::of_keys(false, true, false, false)
                    }
                },
                yaw: 0.0,
                dt_s: DT,
            },
            ..keys(0, 0.0)
        };
        for stick in [false, true] {
            let mut body = TrackedBody::new(start());
            body.start_attack(
                lunge(),
                (NO_KEYS_MS, Some(WINDOWS_MS.to_vec())),
                None,
                0.0,
                &Flat,
                SEA,
            );
            let mut ys = Vec::new();
            for record in 0..LUNGE_RECORDS {
                body.record(back(stick, record == PRESS_RECORD), &Flat, SEA);
                ys.push(body.position().y);
            }
            assert!(
                ys[..WINDOW_RECORD].windows(2).all(|pair| pair[1] > pair[0]),
                "the attack's motion goes on until the window: {ys:?}"
            );
            assert!(
                ys[WINDOW_RECORD] < ys[WINDOW_RECORD - 1],
                "the roll at the window, back along the keys: {ys:?}"
            );
            let mut free = TrackedBody::new(start());
            free.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &Flat, SEA);
            for record in 0..=PRESS_RECORD {
                free.record(back(stick, record == PRESS_RECORD), &Flat, SEA);
            }
            assert!(
                free.position().y < ys[PRESS_RECORD],
                "an attack without windows rolls at the press"
            );
        }
    }

    #[test]
    fn a_breakout_ends_the_reaction_s_motion_and_not_an_attack_s() {
        let mut reacting = TrackedBody::new(start());
        reacting.start_reaction(lunge(), 200.0);
        reacting.break_reaction();
        reacting.record(keys(0, 0.0), &Flat, SEA);
        assert_eq!(
            reacting.position(),
            start(),
            "no reaction motion after the breakout"
        );
        let mut attacking = TrackedBody::new(start());
        attacking.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &Flat, SEA);
        attacking.break_reaction();
        attacking.record(keys(0, 0.0), &Flat, SEA);
        assert_ne!(attacking.position(), start(), "the attack's motion goes on");
    }

    #[test]
    fn a_movement_key_takes_the_body_back_from_the_attack_s_marker_on() {
        let mut keyed = TrackedBody::new(start());
        let mut still = TrackedBody::new(start());
        keyed.start_attack(lunge(), (100.0, None), None, 0.0, &Flat, SEA);
        still.start_attack(lunge(), (100.0, None), None, 0.0, &Flat, SEA);
        for _ in 0..FIRST_STEP_RECORDS {
            keyed.record(keys(1, 0.0), &Flat, SEA);
            still.record(keys(0, 0.0), &Flat, SEA);
        }
        assert!(
            (keyed.position().y - (start().y + 0.2)).abs() < CLOSE,
            "the animation, not the keys, before the marker: {:?}",
            keyed.position()
        );
        for _ in FIRST_STEP_RECORDS..LUNGE_RECORDS {
            keyed.record(keys(1, 0.0), &Flat, SEA);
            still.record(keys(0, 0.0), &Flat, SEA);
        }
        assert!((still.position().y - (start().y + 1.0)).abs() < CLOSE);
        assert!(
            (keyed.position().y - still.position().y).abs() > CLOSE,
            "the keys moved the body from the marker on"
        );
    }

    /// An ability's motion alone moves the body: it starts with
    /// the next record, goes its root motion along the view whatever the keys or the stick
    /// hold, and ends where the motion ends; then the keys move the body again.
    #[test]
    fn an_ability_moves_the_body_by_its_motion_with_keyboard_and_controller() {
        for pad in [false, true] {
            let mut body = TrackedBody::new(start());
            body.start_steered_motion(lunge(), (NO_KEYS_MS, 0.0), 0.0, &Flat, SEA);
            assert_eq!(
                body.position(),
                start(),
                "pad {pad}: it starts with the next record"
            );
            let mut held = forward_key_or_stick(pad);
            held.character.intent.forward = -held.character.intent.forward;
            held.character.intent.stick = held.character.intent.stick.map(|[x, y]| [x, -y]);
            let facing = forward_key_or_stick(pad).character.yaw;
            held.character.yaw = facing;
            body.record(held, &Flat, SEA);
            assert!(
                body.position().y > start().y,
                "pad {pad}: the first record goes forward: {:?}",
                body.position()
            );
            for _ in 1..LUNGE_RECORDS {
                body.record(held, &Flat, SEA);
            }
            let at = body.position();
            assert!(
                (at.x - start().x).abs() < CLOSE && (at.y - (start().y + 1.0)).abs() < CLOSE,
                "pad {pad}: the root motion's end, not the back key's: {at:?}"
            );
            for _ in 0..LUNGE_RECORDS {
                body.record(held, &Flat, SEA);
            }
            assert!(
                body.position().y < at.y - CLOSE,
                "pad {pad}: the keys move it after the motion: {:?}",
                body.position()
            );
        }
    }

    /// The forward key or the full forward stick.
    fn forward_key_or_stick(pad: bool) -> TrackInput {
        let mut record = keys(1, 0.0);
        if pad {
            let (stick, yaw) = Intent::default()
                .with_stick(Some([0.0, 1.0]))
                .toward_stick(0.0);
            record.character.intent = stick;
            record.character.yaw = yaw;
        }
        record
    }

    const CHARGE_RECORDS: usize = 30;

    /// The client's charge is a full-body action: its movement keys do nothing until the
    /// attack starts or the charge ends.
    #[test]
    fn a_charge_holds_the_body_against_its_keys_with_keyboard_and_controller() {
        for pad in [false, true] {
            let mut body = TrackedBody::new(start());
            body.start_charge(None, 0.0, &Flat, SEA);
            assert!(body.is_charging());
            for _ in 0..CHARGE_RECORDS {
                body.record(forward_key_or_stick(pad), &Flat, SEA);
            }
            assert!(
                body.position().horizontal_distance(start()) < CLOSE,
                "pad {pad}: the keys moved a charging body to {:?}",
                body.position()
            );
            body.end_charge();
            assert!(!body.is_charging());
            for _ in 0..CHARGE_RECORDS {
                body.record(forward_key_or_stick(pad), &Flat, SEA);
            }
            assert!(
                body.position().y - start().y > 1.0,
                "pad {pad}: the keys move it again after the charge: {:?}",
                body.position()
            );
        }
    }

    /// A charge whose clip moves goes the clip's way from its start, and its keys add nothing
    /// ([`TrackedBody::start_charge`]).
    #[test]
    fn a_charge_goes_its_clip_s_way_whatever_its_keys_with_keyboard_and_controller() {
        /// The clip's way forward, m, over two steps of 100 ms.
        const CLIP_WAY_M: f32 = 0.8;
        const CLIP_STEP_MS: f32 = 100.0;
        let root = AttackMotion {
            step_ms: CLIP_STEP_MS,
            offsets: vec![[0.0, 0.0], [0.0, CLIP_WAY_M / 2.0], [0.0, CLIP_WAY_M]],
            inherit_velocity: false,
            inherit_max_mps: None,
            decel_mps2: [0.0; 2],
        };
        for pad in [false, true] {
            let mut body = TrackedBody::new(start());
            body.start_charge(Some(&root), 0.0, &Flat, SEA);
            for _ in 0..CHARGE_RECORDS {
                body.record(forward_key_or_stick(pad), &Flat, SEA);
            }
            let went = body.position().y - start().y;
            assert!(
                (went - CLIP_WAY_M).abs() < CLOSE,
                "pad {pad}: it went {went} m, the clip {CLIP_WAY_M} m"
            );
            assert!(body.position().x.abs() - start().x.abs() < CLOSE);
        }
    }

    /// A body that runs along its facing keeps its velocity into the charge and brakes; one
    /// that runs back stops at once.
    #[test]
    fn a_charge_brakes_a_forward_run_and_stops_another_with_keyboard_and_controller() {
        for pad in [false, true] {
            let mut body = TrackedBody::new(start());
            for _ in 0..CHARGE_RECORDS {
                body.record(forward_key_or_stick(pad), &Flat, SEA);
            }
            let speed = body.velocity()[0].hypot(body.velocity()[1]);
            assert!(speed > 3.0, "pad {pad}: it runs at {speed} m/s");
            let from = body.position();
            body.start_charge(None, 0.0, &Flat, SEA);
            for _ in 0..CHARGE_RECORDS {
                body.record(forward_key_or_stick(pad), &Flat, SEA);
            }
            let slid = body.position().y - from.y;
            let kept = speed.min(CHARGE_KEPT_MAX_MPS);
            let brake_m = kept * kept / (2.0 * CHARGE_KEPT_DECEL_MPS2);
            assert!(
                slid > 0.3 && slid < brake_m + 0.3,
                "pad {pad}: it slid {slid} m, the brake way is {brake_m} m"
            );
            let stopped = body.position();
            body.record(forward_key_or_stick(pad), &Flat, SEA);
            assert!(body.position().horizontal_distance(stopped) < CLOSE);
        }
        let mut back = TrackedBody::new(start());
        for _ in 0..CHARGE_RECORDS {
            back.record(keys(-1, 0.0), &Flat, SEA);
        }
        let from = back.position();
        back.start_charge(None, 0.0, &Flat, SEA);
        for _ in 0..CHARGE_RECORDS {
            back.record(keys(-1, 0.0), &Flat, SEA);
        }
        assert!(
            back.position().horizontal_distance(from) < CLOSE,
            "a run against the facing is not kept: {:?} from {from:?}",
            back.position()
        );
    }

    /// The server learns of a charge after its records moved the body: they are taken again.
    #[test]
    fn a_charge_the_server_learns_late_takes_its_records_again() {
        const LATE_RECORDS: usize = 3;
        let mut body = TrackedBody::new(start());
        for _ in 0..LATE_RECORDS {
            body.record(keys(1, 0.0), &Flat, SEA);
        }
        assert!(body.position().y - start().y > CLOSE, "the keys moved it");
        #[allow(clippy::cast_precision_loss, reason = "three records")]
        let since_ms = LATE_RECORDS as f32 * DT * MS_PER_SECOND;
        body.start_charge(None, since_ms, &Flat, SEA);
        assert!(
            body.position().horizontal_distance(start()) < CLOSE,
            "the charge held it from its start: {:?}",
            body.position()
        );
    }

    /// A dodge or a block ends the charge, and the same charge does not hold the body again;
    /// the next one does.
    #[test]
    fn a_dodge_or_a_block_ends_the_charge_until_the_next_one() {
        for ends_by_block in [false, true] {
            let mut body = TrackedBody::new(start());
            body.start_charge(None, 0.0, &Flat, SEA);
            let mut record = keys(1, 0.0);
            record.character.intent.block = ends_by_block;
            record.character.intent.dodge = !ends_by_block;
            body.record(record, &Flat, SEA);
            assert!(!body.is_charging(), "block {ends_by_block}");
            body.start_charge(None, 0.0, &Flat, SEA);
            assert!(!body.is_charging(), "the broken charge does not come back");
            body.end_charge();
            body.start_charge(None, 0.0, &Flat, SEA);
            assert!(body.is_charging(), "the next charge holds it");
        }
    }

    /// An attack takes the charge's place, and a movement key ends the attack as before.
    #[test]
    fn an_attack_takes_the_place_of_the_charge() {
        let mut body = TrackedBody::new(start());
        body.start_charge(None, 0.0, &Flat, SEA);
        body.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &Flat, SEA);
        assert!(!body.is_charging());
        for _ in 0..LUNGE_RECORDS {
            body.record(keys(0, 0.0), &Flat, SEA);
        }
        assert!((body.position().y - (start().y + 1.0)).abs() < CLOSE);
    }

    /// A body whose attack homes to a 0.5 m capsule at `target` (east and
    /// north of the start, m), after the homing's time, with the keys or the stick held back.
    fn homed_to(target: [f32; 2], stick: bool) -> Position {
        const TARGET_RADIUS_M: f32 = 0.5;
        const HOMING_RECORDS: usize = 15;
        let target = crate::CharacterBody {
            x: start().x + target[0],
            y: start().y + target[1],
            feet_m: start().z,
            radius_m: TARGET_RADIUS_M,
            height_m: TARGET_HEIGHT_M,
            half_line_m: [0.0, 0.0],
        };
        let mut body = TrackedBody::new(start());
        body.start_attack(lunge(), (NO_KEYS_MS, None), Some(target), 0.0, &Flat, SEA);
        let mut input = keys(-1, 0.0);
        if stick {
            input.character.intent = Intent::default().with_stick(Some([0.0, -1.0]));
        }
        for _ in 0..HOMING_RECORDS {
            body.record(input, &Flat, SEA);
        }
        body.position()
    }

    #[test]
    fn an_attack_s_homing_takes_the_body_to_its_target_with_keyboard_and_controller() {
        for stick in [false, true] {
            // 3 m ahead: 2.5 m to the capsule, farther than the lunge's 1 m of root motion.
            let ahead = homed_to([0.0, 3.0], stick);
            assert!(
                (ahead.y - start().y - (2.5 - HOMING_STOP_GAP_M)).abs() < CLOSE
                    && (ahead.x - start().x).abs() < CLOSE,
                "stick {stick}: the body stops {HOMING_STOP_GAP_M} m from the capsule: {ahead:?}"
            );
            // Off the view: the body goes straight toward the target, not along the view.
            let aside = homed_to([1.5, 2.0], stick);
            let gone = [aside.x - start().x, aside.y - start().y];
            assert!(
                (gone[0].hypot(gone[1]) - (2.0 - HOMING_STOP_GAP_M)).abs() < CLOSE
                    && (gone[0] / gone[1] - 1.5 / 2.0).abs() < CLOSE,
                "stick {stick}: toward the target: {gone:?}"
            );
        }
    }

    /// Fix plan 2026-12-10 step 11 (VM 12:47:31, a hatchet's charged lunge): the homing goes
    /// its way on the curve of the clip's root motion and is done when the clip's forward
    /// motion is ([`homing_share`]), with the keys or the stick held back.
    #[test]
    fn a_homing_attack_goes_its_way_in_the_time_of_its_root_motion() {
        const TARGET_RADIUS_M: f32 = 0.5;
        const TARGET_AHEAD_M: f32 = 3.0;
        // The lunge's root motion: 0.2 of its 1 m in the first 100 ms.
        const FIRST_STEP_SHARE: f32 = 0.2;
        let way = TARGET_AHEAD_M - TARGET_RADIUS_M - HOMING_STOP_GAP_M;
        for stick in [false, true] {
            let target = crate::CharacterBody {
                x: start().x,
                y: start().y + TARGET_AHEAD_M,
                feet_m: start().z,
                radius_m: TARGET_RADIUS_M,
                height_m: TARGET_HEIGHT_M,
                half_line_m: [0.0, 0.0],
            };
            let mut body = TrackedBody::new(start());
            body.start_attack(lunge(), (NO_KEYS_MS, None), Some(target), 0.0, &Flat, SEA);
            let mut input = keys(-1, 0.0);
            if stick {
                input.character.intent = Intent::default().with_stick(Some([0.0, -1.0]));
            }
            let gone = |body: &TrackedBody| body.position().y - start().y;
            for _ in 0..FIRST_STEP_RECORDS {
                body.record(input, &Flat, SEA);
            }
            assert!(
                (gone(&body) - way * FIRST_STEP_SHARE).abs() < CLOSE,
                "stick {stick}: 100 ms in: {}",
                gone(&body)
            );
            for _ in FIRST_STEP_RECORDS..LUNGE_RECORDS {
                body.record(input, &Flat, SEA);
            }
            assert!(
                (gone(&body) - way).abs() < CLOSE,
                "stick {stick}: done with the root motion: {}",
                gone(&body)
            );
        }
    }

    #[test]
    fn an_attack_s_homing_leaves_a_body_near_its_target_where_it_stands() {
        for stick in [false, true] {
            // 1 m ahead: 0.5 m to the capsule, nearer than the homing's stop.
            let near = homed_to([0.0, 1.0], stick);
            assert!(
                near.horizontal_distance(start()) < CLOSE,
                "stick {stick}: no step toward a target in reach: {near:?}"
            );
        }
    }

    #[test]
    fn an_attack_halts_at_the_capsule_of_the_character_it_meets() {
        // The camera looks along +y; a character's 0.4 m capsule stands 1.2 m ahead.
        let characters = [crate::CharacterBody {
            x: start().x,
            y: start().y + 1.2,
            feet_m: start().z,
            radius_m: 0.4,
            height_m: TARGET_HEIGHT_M,
            half_line_m: [0.0, 0.0],
        }];
        let ground = crate::AmongCharacters {
            ground: &Flat,
            characters: &characters,
            player_height_m: crate::character::CapsuleShape::Default.height_m(),
        };
        let mut body = TrackedBody::new(start());
        body.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &ground, SEA);
        for _ in 0..LUNGE_RECORDS {
            body.record(keys(0, 0.0), &ground, SEA);
        }
        let gone = body.position().y - start().y;
        assert!(
            gone < 1.2 - 0.4 - crate::character::PLAYER_RADIUS_M + CLOSE && gone > 0.0,
            "the capsules touch, the body goes no further: {gone}"
        );
    }

    #[test]
    fn an_attack_older_than_the_body_s_records_goes_on_from_where_it_is() {
        // Started 200 ms ago, before any record the body took: 0.6 m of its 1 m are behind it.
        let mut body = TrackedBody::new(start());
        body.start_attack(lunge(), (NO_KEYS_MS, None), None, 200.0, &Flat, SEA);
        for _ in 0..FIRST_STEP_RECORDS {
            body.record(keys(0, 0.0), &Flat, SEA);
        }
        assert!(
            (body.position().y - (start().y + 0.4)).abs() < CLOSE,
            "{:?}",
            body.position()
        );
    }

    #[test]
    fn an_attack_that_starts_later_waits_for_its_start() {
        let mut body = TrackedBody::new(start());
        body.start_attack(lunge(), (NO_KEYS_MS, None), None, -100.0, &Flat, SEA);
        for _ in 0..FIRST_STEP_RECORDS {
            body.record(keys(0, 0.0), &Flat, SEA);
        }
        assert_eq!(body.position(), start(), "not yet started");
        for _ in 0..FIRST_STEP_RECORDS {
            body.record(keys(0, 0.0), &Flat, SEA);
        }
        assert!(
            (body.position().y - (start().y + 0.2)).abs() < CLOSE,
            "{:?}",
            body.position()
        );
    }

    #[test]
    fn an_attack_the_server_learns_late_takes_its_records_again() {
        let mut late = TrackedBody::new(start());
        for _ in 0..FIRST_STEP_RECORDS {
            late.record(keys(1, 0.0), &Flat, SEA);
        }
        late.start_attack(lunge(), (NO_KEYS_MS, None), None, 100.0, &Flat, SEA);
        let mut early = TrackedBody::new(start());
        early.start_attack(lunge(), (NO_KEYS_MS, None), None, 0.0, &Flat, SEA);
        for _ in 0..FIRST_STEP_RECORDS {
            early.record(keys(1, 0.0), &Flat, SEA);
        }
        assert!(
            late.position().horizontal_distance(early.position()) < CLOSE,
            "{:?} against {:?}",
            late.position(),
            early.position()
        );
    }

    /// The tutorial galleon's upper deck ([`deck_triangles`]) over the `ftue_v2` terrain.
    fn galleon() -> crate::LevelGround<crate::test_support::FlatGround> {
        use nw_world::collision::{Body, Geometry, IDENTITY_AFFINE, LevelCollision};
        use nw_world::collision_index::CollisionIndex;
        /// The `ftue_v2` terrain under the ship, m.
        const SHIP_TERRAIN_M: f32 = 50.0;
        let triangles = deck_triangles();
        let points: Vec<[f32; 3]> = triangles.iter().flatten().copied().collect();
        let corners = (0..triangles.len())
            .map(|index| {
                let first = u16::try_from(index * 3).expect("a few triangles");
                [first, first + 1, first + 2]
            })
            .collect();
        let collision = CollisionIndex::new(LevelCollision {
            level: "ftue_v2".to_owned(),
            geometries: vec![Geometry::Mesh {
                points,
                triangles: corners,
            }],
            bodies: vec![Body {
                geometry: 0,
                place: IDENTITY_AFFINE,
            }],
            ..LevelCollision::default()
        });
        crate::LevelGround::new(
            crate::test_support::FlatGround(SHIP_TERRAIN_M),
            std::sync::Arc::new(collision),
        )
    }

    /// The triangles of `testdata/ftue-galleon-deck.txt`.
    fn deck_triangles() -> Vec<[[f32; 3]; 3]> {
        include_str!("testdata/ftue-galleon-deck.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| {
                let v: Vec<f32> = line
                    .split_whitespace()
                    .map(|value| value.parse().expect("number"))
                    .collect();
                [[v[0], v[1], v[2]], [v[3], v[4], v[5]], [v[6], v[7], v[8]]]
            })
            .collect()
    }

    /// The tutorial start: retail's own place before any key.
    const RETAIL_START: Position = Position {
        x: 478.5,
        y: 849.7,
        z: 89.382,
    };

    #[test]
    fn the_retail_start_stands_on_the_galleon_deck() {
        /// The own place's step: 4/255 m.
        const PLACE_STEP_M: f32 = 4.0 / 255.0;
        let deck = galleon()
            .floor_at(RETAIL_START.x, RETAIL_START.y, RETAIL_START.z)
            .expect("deck");
        assert!((deck - RETAIL_START.z).abs() < PLACE_STEP_M, "{deck}");
    }

    /// A retail replay: a 1 m terrain grid and the input records' keys with the retail places.
    struct Replay {
        x0: f32,
        y0: f32,
        columns: usize,
        heights: Vec<f32>,
        start: Position,
        records: Vec<(TrackInput, Option<Position>)>,
    }

    impl Ground for Replay {
        fn height_at(&self, x: f32, y: f32) -> Option<f32> {
            let (column, row) = (x - self.x0, y - self.y0);
            if column < 0.0 || row < 0.0 {
                return None;
            }
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a grid of a few dozen metres"
            )]
            let (i, j) = (column.floor() as usize, row.floor() as usize);
            let height = |i: usize, j: usize| self.heights.get(j * self.columns + i).copied();
            if i + 1 >= self.columns {
                return None;
            }
            let (u, w) = (column.fract(), row.fract());
            let south = height(i, j)? * (1.0 - u) + height(i + 1, j)? * u;
            let north = height(i, j + 1)? * (1.0 - u) + height(i + 1, j + 1)? * u;
            Some(south * (1.0 - w) + north * w)
        }
    }

    /// The replay of `text` (`testdata/*.txt`: a grid line, its heights, a start line, then one
    /// line per record: frame_s yaw, the keys forward back left right jump walk_toggle,
    /// action_started, then the retail place x y z or "-").
    fn parse_replay(text: &str) -> Replay {
        /// The record columns before the keys: frame_s and yaw.
        const KEYS_FROM: usize = 2;
        /// The key columns, `action_started` last.
        const KEY_COLUMNS: usize = 7;
        /// The column of `action_started` among the keys.
        const ACTION_STARTED: usize = 6;
        let mut lines = text.lines().filter(|line| !line.starts_with('#'));
        let numbers = |line: &str| -> Vec<f32> {
            line.split_whitespace()
                .filter_map(|word| word.parse().ok())
                .collect()
        };
        let grid = numbers(lines.next().expect("grid"));
        let [x0, y0, columns, rows] = grid[..] else {
            panic!("grid line: {grid:?}");
        };
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a grid of a few dozen metres"
        )]
        let (columns, rows) = (columns as usize, rows as usize);
        let heights: Vec<f32> = (0..rows)
            .flat_map(|_| numbers(lines.next().expect("heights")))
            .collect();
        let start = numbers(lines.next().expect("start"));
        let start = Position {
            x: start[0],
            y: start[1],
            z: start[2],
        };
        let flag = |value: f32| value > 0.5;
        let records = lines
            .map(|line| {
                let v = numbers(line);
                let (keys, place) = v[KEYS_FROM..].split_at(KEY_COLUMNS);
                let intent = Intent {
                    jump: flag(keys[4]),
                    walk_toggle: flag(keys[5]),
                    ..Intent::of_keys(flag(keys[0]), flag(keys[1]), flag(keys[2]), flag(keys[3]))
                };
                let input = TrackInput {
                    character: CharacterInput {
                        intent,
                        yaw: v[1],
                        dt_s: v[0],
                    },
                    action_started: flag(keys[ACTION_STARTED]),
                };
                let place = (place.len() == 3).then(|| Position {
                    x: place[0],
                    y: place[1],
                    z: place[2],
                });
                (input, place)
            })
            .collect();
        Replay {
            x0,
            y0,
            columns,
            heights,
            start,
            records,
        }
    }

    #[test]
    fn the_run_14_ship_fight_keeps_the_body_on_the_deck() {
        // Run 14 (2026-09-20): in the first sailor fight a body that took the camera's height
        // went through the deck (89.38 to 88.84 m in these records, then 82.1 m). The keys
        // move the body, and the deck of the level's collision is its floor.
        const TUTORIAL_SEA_M: f32 = 20.0;
        /// The deck's lowest point in the fight's area, m.
        const DECK_LOW_M: f32 = 89.27;
        /// How close the body stands to the deck, m.
        const ON_DECK_M: f32 = 1e-3;
        let replay = parse_replay(include_str!("testdata/run14-ship-fight.txt"));
        let ground = galleon();
        let mut body = TrackedBody::new(replay.start);
        for (record, (input, _)) in replay.records.iter().enumerate() {
            let tracked = body.record(*input, &ground, TUTORIAL_SEA_M);
            let deck = ground
                .floor_at(tracked.position.x, tracked.position.y, tracked.position.z)
                .expect("deck");
            assert!(
                (tracked.position.z - deck).abs() < ON_DECK_M && deck >= DECK_LOW_M,
                "record {record}: {tracked:?}"
            );
        }
    }

    #[test]
    fn the_places_of_a_retail_walk_by_the_keys_step_like_retails_own() {
        // Retail newchar capture, open world, 1,417 records (47 s): running, turning, stops
        // and actions. The place the server sends is the body: it must step like retail's own
        // places step, never in one snap (live 2026-09-22: a snap sent steps of 0.8 m). The
        // body goes by the keys alone from the start, with no pull back, so its distance from
        // retail's places adds up over the run (2026-12-09: median 10.0 m): the key windows of
        // `content-tool` `own_replay` measure that error.
        const OPEN_WORLD_SEA_M: f32 = 40.0;
        /// The largest step of a retail own place in this replay, m, with headroom (Observed:
        /// 0.36 m).
        const RETAIL_STEP_M: f32 = 0.40;
        let replay = parse_replay(include_str!("testdata/retail-open-world-walk.txt"));
        let mut body = TrackedBody::new(replay.start);
        let mut before = replay.start;
        let mut largest_step = 0.0_f32;
        for (input, _) in &replay.records {
            let tracked = body.record(*input, &replay, OPEN_WORLD_SEA_M);
            largest_step = largest_step.max(tracked.position.horizontal_distance(before));
            before = tracked.position;
        }
        assert!(
            largest_step < RETAIL_STEP_M,
            "largest step {largest_step} m"
        );
    }
}

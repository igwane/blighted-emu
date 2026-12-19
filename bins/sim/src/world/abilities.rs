// SPDX-License-Identifier: AGPL-3.0-or-later
//! Weapon abilities: the ability state of a player (abilities design note, ability-use-wire
//! note). The player script runner ([`nw_sim_core::cage_runner`], [`super::cage`]) runs the
//! game's own action lists on each input record, the ability keys' included. What its actions
//! ask of the ability state ([`AbilityEffect`]: cooldowns, mana, heart rune charge, spells and
//! hits) goes through [`AbilityRun::apply`], and the world carries out the events that gives
//! once a tick ([`SimWorld::tick_abilities`]).
//!
//! Observed (general-other-01): the cooldown change (2932 `cdmapN`, N the pressed key) and the
//! mana spend go out in one bundle; mana comes back at 3.259 per second in steps every 50 ms,
//! with no pause after a spend. Inferred: the cooldown starts when its action starts (retail
//! sends it at the cast, 160 to 935 ms after the press).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bevy_ecs::entity::Entity;
use nw_bus::{ConnectionRef, PlayerAbilityCooldown};
use nw_common::logging::PLAY_TARGET;
use nw_content::attribute_bonuses::AbilityStats;
use nw_content::character_points::FOCUS;
use nw_content::combat::CombatData;
use nw_content::passive_abilities::Trigger;
use nw_content::player_abilities::{SpellProjectile, SpellRow};
use nw_content::player_attacks::BasicAttack;
use nw_content::status_effects::StatusEffectRules;
use nw_formats::mannequin::{
    CageWorld, CastKind, CooldownLength, CooldownTest, ManaCompare, SlotTest, StatusTest,
};
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::paperdoll::slot;
use nw_messages::player_components::{CHARGE_COMPONENT, CHARGE_TYPE_INDEX};
use nw_messages::{AbilityCooldown, BundleMember, LookDir, MemberState};
use nw_sim_core::cage_runner::{AbilityEffect, ActionRef, CageRunner, hit_start_ms};
use nw_sim_core::cage_sources::{self, MAIN_HAND_OPTIONS, SlotTags};
use nw_sim_core::{Ground, Position, weapon_damage_scale};

use super::ability_instances::AbilityInstances;
use super::attack::Aim;
use super::gear::Gear;
use super::hit_shape::PLAYER_CAPSULE;
use super::points::Attributes;
use super::progression::Masteries;
use super::projectile::{
    AimLine, Shot, ShotEnd, ShotHit, first_on_line, flight_ms, look_meets_level, meets_head,
};
use super::spell_areas::SpellArea;
use super::status_effects::StatusEffects;
use super::{Player, SimWorld};
use crate::combat::{AttackOutcome, AttackRefusal};
use crate::mobs::Capsule;
use crate::player_content::PlayerContent;

/// Mana back per second at Focus 250 (Observed, general-other-01 and target-lock-test).
const RETAIL_MANA_REGEN_PER_S: f32 = 3.259;
/// The `ManaRate` share that Focus 250 holds: `Foc_Bonus_100_1` (0.2).
const RETAIL_MANA_RATE_SHARE: f32 = 0.2;
/// Mana back per second without a `ManaRate` share: the retail rate less its share (Inferred:
/// `ManaBaseRegenRate` is 2, the rule that gives the rest is Unknown).
pub(super) const MANA_REGEN_PER_S: f32 = RETAIL_MANA_REGEN_PER_S / (1.0 + RETAIL_MANA_RATE_SHARE);
/// `VitalsBaseData` row `Player`: `ManaBaseMax`.
pub(super) const MANA_MAX: f32 = 100.0;
/// Retail sends the mana every 50 ms while it changes (Observed).
const MANA_STEP_MS: u64 = 50;
/// The wait before mana comes back after it hit 0: `VitalsBaseData` row `Player`,
/// `ManaRegenDelayOnEmpty` 2 s (its `ManaRegenDelay` is 0).
const MANA_REGEN_DELAY_ON_EMPTY_MS: u64 = 2_000;
/// Milliseconds per second.
const MS_PER_S: f32 = 1_000.0;
/// Microseconds per millisecond.
const US_PER_MS: u64 = 1_000;
/// The end and the start of a cooldown that does not run, in a whole cooldown map (Observed:
/// every entry of retail's login maps is `(1, 1)`).
const NO_COOLDOWN_US: u64 = 1;

/// The client settings that `IfStackConfigVar` tests and that are on: each one's client default
/// is on (the creation site of `NewWorld.exe` build 25810808 passes 1) and the retail remote
/// configuration of 2026-09-18 does not set it. Weapons need no ammo
/// (`javelin.enable-ammoless-weapons`). A setting not listed is off.
pub(super) const CLIENT_SETTINGS_ON: [&str; 4] = [
    "javelin.enable-ammoless-weapons",
    "javelin.enable-inventory-while-running",
    "javelin.enable-running-on-roads",
    "javelin.musical-performances.enabled",
];

/// Status effects an ability or an action list puts on a player are of this potency (the
/// data's own).
pub(super) const OWN_EFFECT_POTENCY: f64 = 1.0;
/// The multiple of a heal that its healer does not scale.
const PLAIN_HEAL_SCALING: f64 = 1.0;
/// `TargetTypes` that take enemies, and those that take friends.
pub(super) const ENEMY_TARGETS: [&str; 2] = ["Enemy", "All"];
pub(super) const FRIEND_TARGETS: [&str; 4] = ["Friend", SELF_TARGET, GROUP_TARGET, "All"];
/// The `TargetTypes` of a spell on its caster only.
pub(super) const SELF_TARGET: &str = "Self";
/// The `TargetTypes` of a spell on its caster and the caster's group (Splash of Light,
/// `Spell_Ability_Lifestaff_SplashofLight`, the only such row).
pub(super) const GROUP_TARGET: &str = "Group";

/// The marker of a fragment entry that shows an ability's aim view ([`AbilityRun::aims`]).
const ABILITY_AIM_MARKER: &str = "AimDownSightsAbility";
/// The fragment marker that holds the body's moves in the strafe ([`AbilityRun::strafes`]).
const FORCE_STRAFE_MARKER: &str = "ForceStrafeNav";
/// The fragment marker that slows the body to `Stand_Walk` and cancels sprint
/// ([`AbilityRun::force_walks`]).
const FORCE_WALK_MARKER: &str = "ForceWalk";

/// The end of an endless cooldown (`SetCooldownTimer IndefiniteCooldown`) on either clock: the
/// end the client's `IsInfinite` test asks for ([`CooldownTest::holds`]).
const ENDLESS_END: u64 = nw_db::ENDLESS_COOLDOWN_END_US;

/// A running cooldown.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cooldown {
    /// CRC-32 of the lowercase ability id.
    ability: u32,
    /// When it ends.
    end_ms: u64,
    /// The key (0, 1 or 2) of the press that started it.
    key: usize,
    /// When it started on the client's clock (µs since 2000-01-01).
    start_us: u64,
    /// When it ends on the client's clock (µs since 2000-01-01).
    end_us: u64,
}

/// What the world must do for a player's abilities ([`AbilityRun::apply`]), in the order the
/// runner's actions asked for it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum AbilityEvent {
    /// Cast `spell` (aimed as `kind`) for action `action`.
    Cast {
        /// The action.
        action: String,
        /// The spell.
        spell: Box<SpellRow>,
        /// How it aims.
        kind: CastKind,
    },
    /// An action that started performs the ability whose lowercase id has CRC-32 `ability`
    /// (`PerformActiveAbility`): the `OnPerform` abilities of its player's curse effects and its
    /// held passives' `Performed` triggers fire ([`SimWorld::ability_performed`],
    /// [`SimWorld::performed_passives`]).
    Performed {
        /// CRC-32 of the lowercase ability id.
        ability: u32,
    },
    /// The action that performed ability `ability` stopped, and no transition clip of it handed
    /// it on to the action it asked for: the held passives' `AfterPerformed` triggers fire.
    AfterPerformed {
        /// CRC-32 of the lowercase ability id.
        ability: u32,
    },
    /// An ability step started a fragment with a hit (its `CAGE-Damage` clips, or the shot of an
    /// action that casts no spell): the hit sweeps or fires as a basic attack's
    /// (`SimWorld::start_ability_strike`). Observed in the data: the abilities' damage rows
    /// (`1h_Flail_Ability_Trip`, `1H_Sword_Attack_Spin`, ...) are named only by these clips,
    /// and no spell of the action deals them.
    Strike {
        /// The strike's number in the player's run: [`AbilityEvent::StrikeCut`] names it.
        strike: u64,
        /// The hit.
        attack: Box<BasicAttack>,
        /// How long (ms since fragment start) `ApplyRotation` / `ApplyCameraRelativeRotation`
        /// steers the strike's root motion along the camera yaw.
        steer_until_ms: f32,
        /// The own state number of the input record it started in
        /// ([`super::members::own_state_counter`]), as a basic shot's ([`FiredShot::record`]).
        record: u16,
        /// The fragment's own time in that record, ms: the strike's windows count from the
        /// fragment's start ([`nw_sim_core::cage_runner::hit_start_ms`]).
        fragment_elapsed_ms: u64,
    },
    /// The action that started strike `strike` stopped, or went on with another fragment: the
    /// strike stops at once (`SimWorld::cut_ability_strike`). Observed (capture
    /// `20261003-132318-223`, press at 254.015 s): retail's Flame Thrower struck every 0.5 s
    /// while its channel played and not after it; its fragment's damage clips go on to 24.8 s.
    StrikeCut(u64),
}

/// A basic shot that the player's actions fired (a bow's or a gun's shot fragment started:
/// [`AbilityEffect::Shot`]), or a basic swing that they played ([`AbilityEffect::Swing`]): the
/// server fires the same shot, so its projectile and its damage come with the shot the client
/// and the others play. Live 2026-11-20: the server read a bow's
/// and a gun's attack key as a melee weapon's; it fired a gun's aimed shot every 530 ms while the
/// client and the others played one shot and its 1.7 s reload, and it fired no arrow for a bow's
/// hip shots.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct FiredShot {
    /// The own state number of the input record it started in
    /// ([`super::members::own_state_counter`]).
    pub(super) record: u16,
    /// The hit of its fragment.
    pub(super) attack: Box<BasicAttack>,
    /// The fragment's own time in that record, ms: the shot's fire time counts from the
    /// fragment's start ([`nw_sim_core::cage_runner::hit_start_ms`]).
    pub(super) fragment_elapsed_ms: u64,
}

/// One input record of a player as its ability state reads it ([`AbilityRun::apply`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct AbilityRecord {
    /// The player's number.
    pub(super) player: u64,
    /// What the player's abilities that are on add to its mana and cooldowns.
    pub(super) stats: AbilityStats,
    /// The key (0, 1 or 2) of the newest ability press (`RunnerState::ability_key`; 0 before
    /// the first).
    pub(super) key: usize,
    /// Its own state number ([`super::members::own_state_counter`]).
    pub(super) counter: u16,
    /// The sim time, ms.
    pub(super) now_ms: u64,
    /// The same time on the server clock, ms since 2000-01-01.
    pub(super) server_ms: u64,
}

/// The most heart rune charge, in points: a point is a percent of the client's `chrgPcnt` (the
/// rune list tests `IfChargeAmount Equal 100`, a full charge).
const MAX_CHARGE: f32 = 100.0;

/// A player's heart rune charge (`MB::ChargeComponentReplicatedState`, own component 48): the
/// damage rows' `AttackRuneCharge` and `HitRuneCharge` points fill it (Observed: player attack
/// rows hold 0.3 to 2 points a hit, mob rows 0.1625 for the player they hit, and retail's own
/// `chrgPcnt` rose 1 to 4 a step in a fight), and a rune action's `ConsumeCharge` takes it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct RuneCharge {
    points: f32,
    /// The whole percent the client has; `None` before the first send.
    sent: Option<u8>,
}

impl RuneCharge {
    /// The charge now, points.
    pub(super) const fn points(&self) -> f32 {
        self.points
    }

    /// Adds `points` (a hit's rune charge), up to the most.
    pub(super) fn gain(&mut self, points: f32) {
        if points > 0.0 {
            self.points = (self.points + points).min(MAX_CHARGE);
        }
    }

    /// Takes `amount` points (a rune's `ConsumeCharge`), down to 0.
    fn take(&mut self, amount: u32) {
        // A charge of some tens of points.
        #[allow(clippy::cast_precision_loss, reason = "charge points up to 100")]
        let amount = amount as f32;
        self.points = (self.points - amount).max(0.0);
    }

    /// The whole percent to send when it changed since the last send.
    pub(super) fn take_change(&mut self) -> Option<u8> {
        // The charge is clamped to 0 ..= 100.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a percent from 0 to 100"
        )]
        let percent = self.points.floor() as u8;
        (self.sent != Some(percent)).then(|| {
            self.sent = Some(percent);
            percent
        })
    }
}

/// The own charge state of `percent` (`chrgPcnt`; the own card's is `01 01 00`).
pub(super) fn charge_member(percent: u8) -> BundleMember {
    BundleMember {
        component: CHARGE_COMPONENT,
        state: MemberState::Recorded {
            class: CHARGE_TYPE_INDEX,
            body: vec![CHARGE_SLOT, CHARGE_CHILD, percent],
        },
    }
}

/// The slot byte of a charge state: slot 0.
const CHARGE_SLOT: u8 = 0x01;
/// The child mask of a charge state: child 0, `chrgPcnt`.
const CHARGE_CHILD: u8 = 0x01;

/// A player's mana.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Mana {
    /// Now.
    pub current: f32,
    /// Its max.
    pub max: f32,
    /// The value the client has; `None` before the first send.
    sent: Option<f32>,
    /// The time of its last regen step.
    regen_ms: Option<u64>,
    /// The time a regen step first found it empty; `None` while it holds mana.
    empty_ms: Option<u64>,
    /// Mana back per second.
    regen_per_s: f32,
}

impl Default for Mana {
    fn default() -> Self {
        Self {
            current: MANA_MAX,
            max: MANA_MAX,
            sent: None,
            regen_ms: None,
            empty_ms: None,
            regen_per_s: MANA_REGEN_PER_S,
        }
    }
}

impl Mana {
    /// Sets the max and the regen to the shares of `stats` (`MaxMana`, `ManaRate`) of the base;
    /// the mana above a lower max is gone.
    fn set_stats(&mut self, stats: AbilityStats) {
        // Shares of a few tenths.
        #[allow(clippy::cast_possible_truncation)]
        let (max_share, rate_share) = (stats.max_mana as f32, stats.mana_rate as f32);
        self.max = MANA_MAX * (1.0 + max_share);
        self.regen_per_s = MANA_REGEN_PER_S * (1.0 + rate_share);
        self.current = self.current.min(self.max);
    }

    /// Gives back mana for the steps of [`MANA_STEP_MS`] since the last one, up to the max; an
    /// empty mana waits [`MANA_REGEN_DELAY_ON_EMPTY_MS`] first.
    fn regen(&mut self, now_ms: u64) {
        if self.current <= 0.0 {
            let refill_ms = *self.empty_ms.get_or_insert(now_ms) + MANA_REGEN_DELAY_ON_EMPTY_MS;
            if now_ms < refill_ms {
                self.regen_ms = Some(refill_ms);
                return;
            }
        }
        let from = *self.regen_ms.get_or_insert(now_ms);
        let steps = now_ms.saturating_sub(from) / MANA_STEP_MS;
        if steps == 0 {
            return;
        }
        self.regen_ms = Some(from + steps * MANA_STEP_MS);
        // A count of 50 ms steps is small.
        #[allow(clippy::cast_precision_loss)]
        let back = self.regen_per_s * (steps * MANA_STEP_MS) as f32 / MS_PER_S;
        self.current = (self.current + back).min(self.max);
        self.empty_ms = None;
    }

    /// Sets the mana a saved player had, from 0 to the max (a login).
    pub(super) fn restore(&mut self, current: f32) {
        self.current = current.clamp(0.0, self.max);
    }

    /// Gives `amount` of mana (below 0: takes it), from 0 to the max.
    pub(super) fn add(&mut self, amount: f32) {
        self.current = (self.current + amount).clamp(0.0, self.max);
    }

    /// The mana to send when it changed since the last send.
    pub fn take_change(&mut self) -> Option<f32> {
        (self.sent != Some(self.current)).then(|| {
            self.sent = Some(self.current);
            self.current
        })
    }
}

/// The abilities player `player` holds now: the points it spent in its weapon masteries (each an
/// `AbilityID`), the `EquipAbility` of its worn perks and the threshold abilities of its
/// attributes (food adds its points).
/// The parts are the player's fields, so a caller may hold others of them.
pub(super) fn held_abilities<'a>(
    (masteries, gear, attributes, effects): (
        &'a Masteries,
        Option<&'a Gear>,
        &Attributes,
        &StatusEffects,
    ),
    content: &'a PlayerContent,
) -> Vec<&'a str> {
    let rules = &content.status_effects;
    let mut abilities: Vec<&str> = masteries.spent_points().collect();
    abilities.extend(gear.into_iter().flat_map(|gear| {
        gear.worn_perks()
            .into_iter()
            .filter_map(|(perk, _)| content.perk_effects.ability_of(perk))
    }));
    // An attribute id is its place in `ATTRIBUTE_NAMES`.
    abilities.extend(content.attribute_bonuses.abilities(|attribute| {
        attributes
            .value(&content.progression.points, attribute)
            .saturating_add(effects.attribute_bonus(rules, attribute as usize))
    }));
    abilities
}

/// The markers of a player's running fragments that hold its body's moves, after one record
/// ([`CageRunner::marker`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct MoveMarkers {
    /// A fragment shows the ability's aim view ([`ABILITY_AIM_MARKER`]).
    aiming: bool,
    /// A fragment holds the body's moves in the strafe ([`FORCE_STRAFE_MARKER`]).
    strafing: bool,
    /// A fragment holds the walk ([`FORCE_WALK_MARKER`]).
    force_walking: bool,
}

impl MoveMarkers {
    /// The markers that `marker_on` says a running fragment sets.
    pub(super) fn read(marker_on: impl Fn(&str) -> bool) -> Self {
        Self {
            aiming: marker_on(ABILITY_AIM_MARKER),
            strafing: marker_on(FORCE_STRAFE_MARKER),
            force_walking: marker_on(FORCE_WALK_MARKER),
        }
    }
}

/// The ability state of one player.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct AbilityRun {
    /// The running cooldowns.
    cooldowns: Vec<Cooldown>,
    /// The cooldowns started since the last send, with the key of their press.
    cooldown_changes: Vec<(usize, AbilityCooldown)>,
    /// The running actions that perform abilities (`PerformActiveAbility`), with those
    /// abilities (CRC-32 of their lowercase ids).
    performing: HashMap<ActionRef, Vec<u32>>,
    /// The strikes started so far: the next strike's number.
    strikes_started: u64,
    /// The strike each running action's fragment started ([`AbilityEvent::Strike`]).
    strikes: HashMap<ActionRef, u64>,
    /// The running actions whose fragment's cast clips paid their spell's mana: the other cast
    /// clips of that fragment pay none.
    clips_paid: HashSet<ActionRef>,
    /// A raycast cast placed the spell of the newest ability start (`IfSpellSpawnLocationState`).
    spell_placed: bool,
    /// The move markers of the running fragments after the newest record.
    markers: MoveMarkers,
    /// What the world must do, until the next tick takes it ([`AbilityRun::take_events`]).
    events: Vec<AbilityEvent>,
    /// The newest input record read: its own state number and the sim time its message came
    /// at ([`AbilityRecord`]). The time of an older record of that message counts back from it
    /// ([`AbilityRun::record_ms`]).
    newest_record: Option<(u16, u64)>,
    /// The basic shots fired, until the attack input takes them ([`AbilityRun::take_shots`]).
    shots: Vec<FiredShot>,
    /// The basic swings played, until the attack input takes them
    /// ([`AbilityRun::take_swings`]).
    swings: Vec<FiredShot>,
    /// The mana.
    pub mana: Mana,
    /// The heart rune charge.
    pub charge: RuneCharge,
    /// The placed ability instances that are in the world ([`AbilityInstances`]).
    pub instances: AbilityInstances,
}

impl AbilityRun {
    /// The `IfCooldownTimer` test at `now_ms` ([`CooldownTest::holds`]).
    pub(super) fn cooldown_test(&self, test: &CooldownTest, now_ms: u64) -> bool {
        test.holds(
            now_ms,
            self.cooldowns
                .iter()
                .map(|cooldown| (cooldown.ability, cooldown.end_ms)),
        )
    }

    /// The heart rune charge compares with `value` so (`IfChargeAmount`).
    pub(super) fn charge_holds(&self, compare: ManaCompare, value: u32) -> bool {
        // A charge of some tens of points.
        #[allow(clippy::cast_precision_loss, reason = "charge points up to 100")]
        let value = value as f32;
        compare.holds(self.charge.points().floor(), value)
    }

    /// The mana compares with the cost `cost` so (`IfManaCost`).
    pub(super) fn mana_holds(&self, cost: f32, compare: ManaCompare) -> bool {
        compare.holds(self.mana.current, cost)
    }

    /// A raycast cast placed the spell of the newest ability start: the action that starts on
    /// the placed spell may start (`IfSpellSpawnLocationState`). Observed: the life staff's
    /// `Ability_Life_Staff_HealingWave_Loop` starts on it after the click of
    /// `Ability_Life_Staff_HealingWave` (retail `general-other-01`: the click at 79.458 s, the
    /// spell at 79.792 s, the 0.333 s of the cast fragment's `CAGE-CastSpell` clip).
    pub(super) const fn spell_placed(&self) -> bool {
        self.spell_placed
    }

    /// The time of input record `record` (an own state number), counted back from the newest
    /// record read as the attack input counts a basic shot's ([`super::attack::record_ms`]), not
    /// from the tick that takes its events: the tick comes up to a record time after it.
    /// `now_ms` before the first record.
    fn record_ms(&self, record: u16, now_ms: u64, lead: u16) -> u64 {
        let (read_ms, newest) = self
            .newest_record
            .map_or((now_ms, None), |(newest, read_ms)| {
                (read_ms, Some(newest.wrapping_sub(lead)))
            });
        super::attack::record_ms(read_ms, newest, record.wrapping_sub(lead))
    }

    /// Takes in the ability effects `effects` of the runner `runner`'s actions for one input
    /// record `record`, in their order: cooldowns, mana and charge change here, what the world
    /// must do waits for the next tick ([`AbilityRun::take_events`]) and the basic shots and
    /// swings for the attack input ([`AbilityRun::take_shots`], [`AbilityRun::take_swings`]).
    ///
    /// An action that starts starts its ability's cooldowns (`SetCooldownTimer`) and performs
    /// its abilities (`PerformActiveAbility`); an action with a mapped ability's move
    /// (`IfActiveAbilityMoveName`) starts a new use, whose spell no raycast placed yet. An
    /// action that stops ends the abilities it performed, unless one of its transition clips
    /// asked for the action that starts in its place: the ability goes on there (Observed:
    /// `Bow_RainOfArrows_Shoot` starts on the aim of `Bow_RainOfArrows_AimSubState`). A cast
    /// pays its spell's mana: a channel nothing as it starts (its fragment's `CAGE-PayManaCost`
    /// clips pay it: the flame thrower's channel spell `FireStaff_FlameThrower` costs its cost
    /// id's 2.5, which the fragment's 49 clips of that id pay), and the cast clips of one
    /// fragment one spell's mana (Inferred: the ice gauntlet's Ice Shower fragment casts five
    /// segment spells of 25 each from 0.4 to 0.67 s, one ability use). A cast with too little
    /// mana casts nothing.
    pub(super) fn apply(
        &mut self,
        effects: Vec<AbilityEffect>,
        runner: &CageRunner,
        record: &AbilityRecord,
    ) {
        self.newest_record = Some((record.counter, record.now_ms));
        let mut stopped: Vec<ActionRef> = Vec::new();
        for effect in effects {
            match effect {
                AbilityEffect::Started { action, from } => {
                    self.started(runner, (action, from), &mut stopped);
                }
                AbilityEffect::Stopped(action) => {
                    self.fragment_over(action);
                    if self.performing.contains_key(&action) {
                        stopped.push(action);
                    }
                }
                AbilityEffect::Fragment(action) => self.fragment_over(action),
                AbilityEffect::Cast {
                    action,
                    spell,
                    kind,
                    from_clip,
                } => self.cast(runner, action, spell, (kind, from_clip)),
                AbilityEffect::Cooldown {
                    ability, length, ..
                } => self.start_cooldown(runner, (&ability, length), record),
                AbilityEffect::ManaPay { cost, .. } => self.mana.add(-cost),
                AbilityEffect::ChargeTake { amount, .. } => self.charge.take(amount),
                AbilityEffect::Strike {
                    action,
                    hit,
                    steer_until_ms,
                    fragment_elapsed_ms,
                } => {
                    let strike = self.strikes_started;
                    self.strikes_started += 1;
                    self.strikes.insert(action, strike);
                    self.events.push(AbilityEvent::Strike {
                        strike,
                        attack: hit,
                        steer_until_ms,
                        record: record.counter,
                        fragment_elapsed_ms,
                    });
                }
                AbilityEffect::Shot {
                    hit,
                    fragment_elapsed_ms,
                    ..
                } => self.shots.push(FiredShot {
                    record: record.counter,
                    attack: hit,
                    fragment_elapsed_ms,
                }),
                AbilityEffect::Swing {
                    hit,
                    fragment_elapsed_ms,
                    ..
                } => self.swings.push(FiredShot {
                    record: record.counter,
                    attack: hit,
                    fragment_elapsed_ms,
                }),
            }
        }
        for action in stopped {
            if let Some(abilities) = self.performing.remove(&action) {
                self.events.extend(
                    abilities
                        .into_iter()
                        .map(|ability| AbilityEvent::AfterPerformed { ability }),
                );
            }
        }
    }

    /// Action `action` started, asked for by the transition clip of `from` when one did; the
    /// actions in `stopped` stopped before it in the same record.
    fn started(
        &mut self,
        runner: &CageRunner,
        (action, from): (ActionRef, Option<ActionRef>),
        stopped: &mut Vec<ActionRef>,
    ) {
        if let Some(from) = from
            && let Some(at) = stopped.iter().position(|own| *own == from)
        {
            stopped.swap_remove(at);
            if let Some(abilities) = self.performing.remove(&from) {
                self.performing.entry(action).or_default().extend(abilities);
            }
        }
        let (_, list_action) = runner.list_action(action);
        let Some(ability) = &list_action.ability else {
            return;
        };
        if ability.move_name.is_some() {
            self.spell_placed = false;
        }
        for id in &ability.performs {
            let crc = lowercase_crc32(id);
            let own = self.performing.entry(action).or_default();
            if !own.contains(&crc) {
                own.push(crc);
            }
            self.events.push(AbilityEvent::Performed { ability: crc });
        }
    }

    /// The fragment that action `action` played is over (the action stopped, or went on with
    /// another fragment): its strike stops and its cast clips paid nothing yet.
    fn fragment_over(&mut self, action: ActionRef) {
        if let Some(strike) = self.strikes.remove(&action) {
            self.events.push(AbilityEvent::StrikeCut(strike));
        }
        self.clips_paid.remove(&action);
    }

    /// Action `action` casts `spell` as `kind` (`from_clip`: a cast clip of its fragment) when
    /// the mana covers its cost ([`AbilityRun::apply`]). A raycast cast (`CastSpellRaycast`)
    /// spawns no spell and pays nothing: it places the spawn point of the use
    /// ([`AbilityRun::spell_placed`]), and a later plain cast or `CAGE-CastSpell` clip of the
    /// chain spawns the spell. Observed (`player-cage` table, build 25810808): each spell of a
    /// `CastSpellRaycast` is cast again later in its chain, by a plain cast or a clip:
    /// `Spell_LifeStaff_SacredGround` (`Ability_Life_Staff_HealingWave`, then the clip of
    /// `Ability_Life_Staff_HealingWave_Loop`, which starts only on `SpellSpawnLocationState
    /// RaycastPassed`), `Spell_Bow_Spell_RainOfArrows` (`Bow_RainOfArrows_AimSubState`, then
    /// `Bow_RainOfArrows_Shoot`), `FireStaff_PillarOfFire`, `Spell_Ability_FireStaff_Storm`,
    /// `IceMagic_Spell_IceStorm` (`IceMagic_IceStorm`, then `IceMagic_IceStorm_Cast`),
    /// `Spell_LifeStaff_DivineEmbrace` and `Rune_Spell_Sandworm_Cast`. Live 2026-11-10: one
    /// Sacred Ground per press.
    fn cast(
        &mut self,
        runner: &CageRunner,
        action: ActionRef,
        spell: Box<SpellRow>,
        (kind, from_clip): (CastKind, bool),
    ) {
        if kind == CastKind::Raycast {
            self.spell_placed = true;
            return;
        }
        let paid_by_clip = from_clip && self.clips_paid.contains(&action);
        let cost = match kind {
            CastKind::Channel => 0.0,
            _ if paid_by_clip => 0.0,
            _ => spell.mana_cost.unwrap_or_default(),
        };
        let (_, list_action) = runner.list_action(action);
        if self.mana.current < cost {
            tracing::debug!(
                action = %list_action.name,
                spell = %spell.id,
                cost,
                mana = self.mana.current,
                "too little mana to cast"
            );
            return;
        }
        if from_clip && cost > 0.0 {
            self.clips_paid.insert(action);
        }
        self.mana.current -= cost;
        self.events.push(AbilityEvent::Cast {
            action: list_action.name.clone(),
            spell,
            kind,
        });
    }

    /// What the world must do since the last call, in order.
    pub(super) fn take_events(&mut self) -> Vec<AbilityEvent> {
        std::mem::take(&mut self.events)
    }

    /// The basic shots fired since the last call, oldest first.
    pub(super) fn take_shots(&mut self) -> Vec<FiredShot> {
        std::mem::take(&mut self.shots)
    }

    /// The basic swings played since the last call, oldest first.
    pub(super) fn take_swings(&mut self) -> Vec<FiredShot> {
        std::mem::take(&mut self.swings)
    }

    /// Takes the move markers of the running fragments after a record ([`MoveMarkers`]).
    pub(super) const fn set_markers(&mut self, markers: MoveMarkers) {
        self.markers = markers;
    }

    /// Whether, after the newest record, a running fragment sets the [`FORCE_STRAFE_MARKER`]:
    /// the client moves its body in the strafe, with no sprint, while it holds. Observed (client
    /// trace 2026-12-03 21:53:47 to 21:53:54 UTC, Flame Thrower, whose loop sets
    /// `ForceStrafeNav` and `ForceRun` from its start): the client moved in
    /// `Strafe_MagicStaff_HeavyAim_Fire` (`2278`) while the server sent `Sprint_Start` (`1872`),
    /// and took the server's back 44 times.
    pub(super) const fn strafes(&self) -> bool {
        self.markers.strafing
    }

    /// Whether, after the newest record, a running fragment sets the [`FORCE_WALK_MARKER`]
    /// (e.g. `Ability_Hatchet_DistancingThrow_Upperbody` 0..733 ms): the client cancels sprint
    /// into strafe and walks at `Stand_Walk` speed (1.65 m/s).
    pub(super) const fn force_walks(&self) -> bool {
        self.markers.force_walking
    }

    /// Whether, after the newest record, the entry of a running fragment sets the
    /// [`ABILITY_AIM_MARKER`]: the client shows the ability's aim view, whose camera boom is
    /// shorter, and the boom's change is no body motion. Observed (client trace of a live run,
    /// 2026-11-19, `local-data/scratch-work/live-2026-11-19c/trace.log`): Penetrating Shot's
    /// press moved the camera in to a 1.03 m boom (17:35:31.27 to 31.64) until about 0.3 s after
    /// the shot (out to 7.0 m from 33.46 to 34.03); Rain of Arrows' press moved it from 7.0 m to
    /// 4.4 to 4.7 m (17:35:36.1 to 36.3) while its targeting ran; Splinter Shot did not move it.
    /// The bow's fragments set the marker so (`player_bow.adb`, build 25810808): from 0 s in the
    /// `PenetratingAim`, `HeavyAim` and `SmokeAim` entries of `Bow_ReadyWeapon_UpperBody` and
    /// `Bow_Aim_UpperBody`, in the `PenetratingAim` entry of `Bow_Shoot_UpperBody` and from 0 to
    /// 0.567 s of `Bow_Shoot_RainOfArrows`; never in `Ability_Bow_ExplosiveArrow` or the plain
    /// `Bow` aim.
    pub(super) const fn aims(&self) -> bool {
        self.markers.aiming
    }

    /// Starts the cooldown of ability `id` of length `length` (its `Cooldowns_Player` time in
    /// the runner's tables or the activity's own time, times 1 plus the `CooldownTimer` share of
    /// the record's stats; or no end) for the record's press key, at the record's times. An
    /// endless cooldown ends at [`ENDLESS_END`]. Unknown: whether retail takes the share
    /// of an activity's own time; ours takes it as it takes the table's.
    fn start_cooldown(
        &mut self,
        runner: &CageRunner,
        (id, length): (&str, CooldownLength),
        record: &AbilityRecord,
    ) {
        let AbilityRecord {
            player,
            stats,
            key,
            now_ms,
            server_ms,
            ..
        } = *record;
        let base_ms = match length {
            CooldownLength::Table => runner.cooldown_ms(id),
            CooldownLength::Fixed { ms } => Some(u64::from(ms)),
            CooldownLength::Endless => None,
        };
        // A cooldown of some seconds; a share of a few tenths.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let time_ms = match (length, base_ms) {
            (CooldownLength::Endless, _) => None,
            (_, Some(base_ms)) => {
                Some((base_ms as f64 * (1.0 + stats.cooldown).max(0.0)).round() as u64)
            }
            (_, None) => return,
        };
        let ability = lowercase_crc32(id);
        // An ability's cooldown starts with its use: the play log's line of the use.
        tracing::info!(
            target: PLAY_TARGET,
            player,
            ability = id,
            key,
            ?length,
            base_ms,
            share = stats.cooldown,
            time_ms,
            "ability used"
        );
        self.cooldowns
            .retain(|cooldown| cooldown.ability != ability && cooldown.end_ms > now_ms);
        let start_us = server_ms.saturating_mul(US_PER_MS);
        let (end_ms, end_us) = time_ms.map_or((ENDLESS_END, ENDLESS_END), |time_ms| {
            (now_ms + time_ms, start_us + time_ms * US_PER_MS)
        });
        self.cooldowns.push(Cooldown {
            ability,
            end_ms,
            key,
            start_us,
            end_us,
        });
        self.cooldown_changes.push((
            key,
            AbilityCooldown {
                ability,
                end_us,
                start_us,
            },
        ));
    }

    /// Changes the time left of each running cooldown whose ability `cut` names by `share` of it
    /// (below 0: shorter; a passive's `CooldownTimer`, Inferred: a share of the time left, as the
    /// descriptions say "reduces its cooldown by 80%"), at `now_ms` and `server_ms`; the client
    /// gets each changed one with the key of its press.
    pub(super) fn cut_cooldowns(
        &mut self,
        cut: impl Fn(u32) -> bool,
        share: f64,
        (now_ms, server_ms): (u64, u64),
    ) {
        for cooldown in &mut self.cooldowns {
            // An endless cooldown has no time left to cut.
            if !cut(cooldown.ability) || cooldown.end_ms <= now_ms || cooldown.end_ms == ENDLESS_END
            {
                continue;
            }
            // Some seconds left; a share of a few tenths.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let left_ms =
                ((cooldown.end_ms - now_ms) as f64 * (1.0 + share).max(0.0)).round() as u64;
            cooldown.end_ms = now_ms + left_ms;
            let end_us = server_ms.saturating_add(left_ms).saturating_mul(US_PER_MS);
            cooldown.end_us = end_us;
            self.cooldown_changes.push((
                cooldown.key,
                AbilityCooldown {
                    ability: cooldown.ability,
                    end_us,
                    start_us: cooldown.start_us,
                },
            ));
        }
    }

    /// The cooldowns to save: each one that was started, with its press key and its start and
    /// end on the client's clock. One that ended stays until its ability starts again; the load
    /// leaves it out.
    pub(super) fn carried_cooldowns(&self) -> Vec<PlayerAbilityCooldown> {
        self.cooldowns
            .iter()
            .map(|cooldown| PlayerAbilityCooldown {
                ability: cooldown.ability,
                key: u8::try_from(cooldown.key).unwrap_or(u8::MAX),
                start_us: cooldown.start_us,
                end_us: cooldown.end_us,
            })
            .collect()
    }

    /// Runs again the saved cooldowns `saved` that have not ended at sim ms `now_ms` (server
    /// ms `server_ms`): each goes on to its saved end, and the client gets it with the key of
    /// its press (retail sends a running cooldown as a 2932 change of that key).
    pub(super) fn restore_cooldowns(
        &mut self,
        saved: &[PlayerAbilityCooldown],
        (now_ms, server_ms): (u64, u64),
    ) {
        let server_us = server_ms.saturating_mul(US_PER_MS);
        for cooldown in saved.iter().filter(|cooldown| cooldown.end_us > server_us) {
            let key = usize::from(cooldown.key);
            self.cooldowns.push(Cooldown {
                ability: cooldown.ability,
                end_ms: if cooldown.end_us == ENDLESS_END {
                    ENDLESS_END
                } else {
                    now_ms + (cooldown.end_us - server_us) / US_PER_MS
                },
                key,
                start_us: cooldown.start_us,
                end_us: cooldown.end_us,
            });
            self.cooldown_changes.push((
                key,
                AbilityCooldown {
                    ability: cooldown.ability,
                    end_us: cooldown.end_us,
                    start_us: cooldown.start_us,
                },
            ));
        }
    }

    /// The cooldowns started since the last call, with the key (0, 1 or 2) of their press.
    pub fn take_cooldown_changes(&mut self) -> Vec<(usize, AbilityCooldown)> {
        std::mem::take(&mut self.cooldown_changes)
    }

    /// Each key's whole cooldown map for a first own state at `server_ms`: every ability of
    /// `abilities` (the `CooldownData` table) at [`NO_COOLDOWN_US`], and the cooldowns of that
    /// key that run on at their own times. The changes waiting go with them, so none is left.
    /// Observed (`general-other-01` 0.501, 169.824 and 458.665 s, each with a first own card):
    /// `cdmap1` to `cdmap3` each name the 98 abilities, all `(1, 1)`. Inferred: a cooldown that
    /// runs on keeps its end and start in its key's map (none ran at those cards). Ours sent no
    /// whole map: after a life staff cast and a swap the client showed cooldowns on the flail's
    /// keys that the server never started (live 2026-11-14).
    pub(super) fn whole_cooldown_maps(
        &mut self,
        abilities: &[u32],
        server_ms: u64,
    ) -> [Vec<AbilityCooldown>; nw_messages::MAX_MAPPED_SLOTS] {
        self.cooldown_changes.clear();
        let server_us = server_ms.saturating_mul(US_PER_MS);
        std::array::from_fn(|key| {
            abilities
                .iter()
                .map(|&ability| {
                    self.cooldowns
                        .iter()
                        .find(|cooldown| {
                            cooldown.key == key
                                && cooldown.ability == ability
                                && cooldown.end_us > server_us
                        })
                        .map_or(
                            AbilityCooldown {
                                ability,
                                end_us: NO_COOLDOWN_US,
                                start_us: NO_COOLDOWN_US,
                            },
                            |cooldown| AbilityCooldown {
                                ability,
                                end_us: cooldown.end_us,
                                start_us: cooldown.start_us,
                            },
                        )
                })
                .collect()
        })
    }
}

/// A player as its action lists read it: the tags of the weapon stance in its hand, its status
/// effects, the abilities that are on (the progression points it spent, the `EquipAbility` of
/// the perks it wears, the threshold abilities of its attribute values) and their stats.
pub(super) struct PlayerHolder<'a> {
    /// The stance tags of the weapon in its hand and in each main-hand option slot.
    slots: SlotTags,
    effects: &'a StatusEffects,
    rules: &'a StatusEffectRules,
    /// The player's number: the source of the effects it applied.
    owner: u64,
    /// The slot aliases that hold an item ([`filled_slots`]).
    filled_slots: Vec<&'static str>,
    /// The alias of the main-hand option slot in the hand ([`Gear::held_option`]).
    active_option: Option<&'static str>,
    abilities_on: Vec<&'a str>,
    /// The item classes of the weapon in the hand and of the off-hand item.
    hand_classes: Vec<&'a str>,
    stats: AbilityStats,
}

impl<'a> PlayerHolder<'a> {
    /// The player number `owner` with `masteries`, `gear`, `attributes` and `effects` whose hand
    /// holds weapon item `item` (empty: none), as its action lists and its clips read it.
    pub(super) fn of(
        (data, content): (&'a CombatData, &'a PlayerContent),
        (masteries, gear, attributes, effects, owner): (
            &'a Masteries,
            Option<&'a Gear>,
            &Attributes,
            &'a StatusEffects,
            u64,
        ),
        item: &str,
    ) -> Self {
        let slots = SlotTags::of(
            data,
            (Some(item), gear.and_then(Gear::off_hand_weapon)),
            |slot_id| gear.and_then(|gear| gear.worn_item(slot_id)),
        );
        let mut abilities_on = held_abilities((masteries, gear, attributes, effects), content);
        // A worn heart rune grants its ability (`Ability_Rune_Detonate`): the rune list's
        // actions test it.
        abilities_on.extend(
            gear.and_then(|gear| gear.worn_item(slot::HEART_GEM))
                .and_then(|rune| data.equip_ability_of_item(rune)),
        );
        let hand_classes = std::iter::once(item)
            .chain(gear.and_then(Gear::off_hand_weapon))
            .flat_map(|item| data.weapon_item_classes(item))
            .map(String::as_str)
            .collect();
        let stats = content
            .attribute_bonuses
            .stats_of(abilities_on.iter().copied());
        Self {
            slots,
            effects,
            rules: &content.status_effects,
            owner,
            filled_slots: gear.map_or_else(Vec::new, filled_slots),
            active_option: gear.and_then(Gear::held_option).and_then(|held| {
                MAIN_HAND_OPTIONS
                    .iter()
                    .find(|(_, slot_id)| *slot_id == held)
                    .map(|(alias, _)| *alias)
            }),
            abilities_on,
            hand_classes,
            stats,
        }
    }

    /// The Mannequin tags of the weapon stance in its hand.
    pub(super) fn tags(&self) -> Vec<&str> {
        self.slots.active().iter().map(String::as_str).collect()
    }

    /// The weapon class tags its hand gives a record's frame ([`SlotTags::hand_tags`]).
    pub(super) fn hand_tags(&self, drawn: bool) -> Vec<String> {
        self.slots.hand_tags(drawn)
    }

    /// It passes the status effect test `test` (`IfHasStatusEffect`,
    /// [`StatusEffects::holds_test`]).
    pub(super) fn status_holds(&self, test: &StatusTest) -> bool {
        self.effects.holds_test(self.rules, test, self.owner)
    }

    /// An item is in the slot of alias `slot` (`ACTIVE_MAIN_HAND_WEAPON`, `MAIN_HAND_OPTION_2`,
    /// `ACTIVE_OFF_HAND_WEAPON`, ...; [`cage_sources::slot_key`]).
    pub(super) fn item_in_slot(&self, slot: &str) -> bool {
        cage_sources::holds_item(&self.filled_slots, slot)
    }

    /// The Mannequin tags of the item in slot `slot`: those of its weapon stance.
    pub(super) fn tags_in_slot(&self, slot: &str) -> Vec<&str> {
        self.slots.in_slot(slot)
    }

    /// Its passive ability or upgrade `ability` is on.
    pub(super) fn ability_active(&self, ability: &str) -> bool {
        self.abilities_on
            .iter()
            .any(|own| own.eq_ignore_ascii_case(ability))
    }

    /// An item it holds in a hand (the weapon in the hand or its off-hand shield) has one of the
    /// item classes `classes` (`ActionConditionHasRequiredEquipment`).
    pub(super) fn required_equipment(&self, classes: &[String]) -> bool {
        classes.iter().any(|class| {
            self.hand_classes
                .iter()
                .any(|own| own.eq_ignore_ascii_case(class))
        })
    }

    /// What its abilities that are on add to its mana and cooldowns.
    pub(super) const fn stats(&self) -> AbilityStats {
        self.stats
    }

    /// It passes the slot test `test` ([`SlotTest::holds`]): a main-hand option is active while
    /// it is the option in the hand.
    fn slot_holds(&self, test: &SlotTest) -> bool {
        test.holds(
            || self.item_in_slot(&test.slot),
            || {
                self.active_option
                    .is_some_and(|option| option.eq_ignore_ascii_case(&test.slot))
            },
        )
    }
}

/// The tests that a player's own facts answer ([`PlayerHolder`]: tags, status effects, slots,
/// abilities on, equipment, client settings); no running action, marker or input. The clips of
/// a basic attack read them ([`SimWorld::keep_held_shapes`]), and the player script runner's
/// engine answers them so ([`super::cage::CageEngine`]).
pub(super) struct HolderWorld<'a> {
    holder: &'a PlayerHolder<'a>,
    tags: Vec<&'a str>,
}

impl<'a> HolderWorld<'a> {
    /// The tests of `holder`, with the tags of the weapon stance in its hand.
    pub(super) fn of(holder: &'a PlayerHolder<'a>) -> Self {
        Self {
            tags: holder.tags(),
            holder,
        }
    }

    /// The player's own facts.
    pub(super) const fn holder(&self) -> &PlayerHolder<'a> {
        self.holder
    }
}

impl CageWorld for HolderWorld<'_> {
    fn tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|own| own.eq_ignore_ascii_case(tag))
    }

    fn marker(&self, _marker: &str) -> bool {
        false
    }

    fn input(&self, _input: &str) -> bool {
        false
    }

    fn status_effect(&self, test: &StatusTest) -> bool {
        self.holder.status_holds(test)
    }

    fn ability_active(&self, ability: &str) -> bool {
        self.holder.ability_active(ability)
    }

    fn item_in_slot(&self, test: &SlotTest) -> bool {
        self.holder.slot_holds(test)
    }

    fn slot_holds_item(&self, slot: &str) -> bool {
        self.holder.item_in_slot(slot)
    }

    fn tag_in_slot(&self, tag: &str, slot: &str) -> bool {
        self.holder
            .tags_in_slot(slot)
            .iter()
            .any(|own| own.eq_ignore_ascii_case(tag))
    }

    fn config_var(&self, variable: &str) -> bool {
        CLIENT_SETTINGS_ON.contains(&variable)
    }

    fn required_equipment(&self, classes: &[String]) -> bool {
        self.holder.required_equipment(classes)
    }
}

/// The slot keys of `gear` that hold an item ([`cage_sources::filled_slots`]).
fn filled_slots(gear: &Gear) -> Vec<&'static str> {
    cage_sources::filled_slots(
        gear.main_weapon().is_some(),
        gear.off_hand_weapon().is_some(),
        |slot_id| gear.worn_item(slot_id).is_some(),
    )
}
/// A player that casts a spell.
pub(super) struct Caster {
    pub(super) entity: Entity,
    pub(super) connection: ConnectionRef,
    pub(super) number: u64,
    from: Position,
    view: Option<LookDir>,
    camera: Option<Position>,
    /// The newest aim point of its input, and when it came.
    aim: Option<(Position, u64)>,
    lock_target: Option<u64>,
}

impl Caster {
    /// The yaw of its look; north without one.
    pub(super) fn yaw(&self) -> f32 {
        self.view.map_or(0.0, |view| view.yaw)
    }
}

/// The status effects of a friendly projectile spell on their way to the player it met.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct EffectFlight {
    target: Entity,
    effects: Vec<String>,
    /// The number of the caster.
    source: u64,
    /// The hit of their spell ([`SimWorld::spell_heal_base`]).
    hit_amount: f64,
    /// The radius around the player in which the other players take them too.
    splash_m: f32,
    /// When they get there.
    land_ms: u64,
}

impl SimWorld {
    /// Keeps the melee shapes of the basic attack `attack` of player `entity` that strike now: a
    /// shape whose clip has a run-time condition strikes while it holds for the player's
    /// abilities, effects and hands ([`MeleeShape::condition`]; Observed: the great axe's heavy
    /// attack has a plain sphere and a `ReaperPass1PullHeavy` pull sphere,
    /// `playermaleanims_2h_meleeattach.adb`). Its grit windows are kept the same way
    /// ([`GritWindow::condition`]: `GRIT_On_Basic_Attacks` is `IfAbilityActive`). The test reads
    /// the player's own facts only ([`SimWorld::with_holder_world`]). A player with no weapon
    /// item has no abilities of one: only the shapes and windows without a condition stay.
    ///
    /// [`MeleeShape::condition`]: nw_content::player_attacks::MeleeShape::condition
    /// [`GritWindow::condition`]: nw_content::player_attacks::GritWindow::condition
    pub(super) fn keep_held_shapes(&self, entity: Entity, attack: &mut BasicAttack) {
        if !attack.has_run_time_conditions() {
            return;
        }
        let kept = self.with_holder_world(entity, |world| {
            attack.keep_held(|condition| condition.holds_in(world));
        });
        if kept.is_none() {
            attack.keep_held(|_| false);
        }
    }

    /// What `read` gives over the tests that the own facts of player `entity` answer, with the
    /// weapon item in its main hand ([`HolderWorld`]); `None` for a player with no weapon item.
    pub(super) fn with_holder_world<T>(
        &self,
        entity: Entity,
        read: impl FnOnce(&HolderWorld<'_>) -> T,
    ) -> Option<T> {
        let player = self.world.get::<Player>(entity)?;
        let (item, _) = player.gear.as_ref().and_then(Gear::main_weapon)?;
        let holder = PlayerHolder::of(
            (&self.combat.data, &self.content),
            (
                &player.masteries,
                player.gear.as_ref(),
                &player.attributes,
                &player.status_effects,
                player.number,
            ),
            item,
        );
        Some(read(&HolderWorld::of(&holder)))
    }

    /// Gives each player's mana back at `now_ms` (its max and regen by the stats of the
    /// abilities it holds), and carries out what its ability state asked since the last tick
    /// ([`AbilityRun::take_events`]): the casts go to [`SimWorld::cast_ability_spell`], the
    /// strikes start and stop, and a performed ability fires the `OnPerform` abilities of its
    /// player's curse effects ([`SimWorld::ability_performed`]) and the held passives'
    /// triggers. Gives the hits of the spells; lands the status effects of friendly projectiles
    /// due and runs the spell areas ([`super::spell_areas`]).
    pub(super) fn tick_abilities(
        &mut self,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let data = Arc::clone(&self.combat.data);
        let content = Arc::clone(&self.content);
        let lead = self.settings.own_state_lead;
        let mut casts: Vec<(Entity, String, Box<SpellRow>, CastKind)> = Vec::new();
        // Each strike with its start ([`hit_start_ms`]).
        let mut strikes: Vec<(Entity, u64, Box<BasicAttack>, f32, u64)> = Vec::new();
        let mut cuts: Vec<(Entity, u64)> = Vec::new();
        // The abilities performed and those whose action ended, by player (CRC-32 of the
        // lowercase id).
        let mut performed: Vec<(Entity, Trigger, u32)> = Vec::new();
        let mut query = self.world.query::<(Entity, &mut Player)>();
        for (entity, mut player) in query.iter_mut(&mut self.world) {
            let player = &mut *player;
            let item = player
                .gear
                .as_ref()
                .and_then(Gear::main_weapon)
                .map_or("", |(item, _)| item);
            let stats = PlayerHolder::of(
                (&data, &content),
                (
                    &player.masteries,
                    player.gear.as_ref(),
                    &player.attributes,
                    &player.status_effects,
                    player.number,
                ),
                item,
            )
            .stats();
            player.abilities.mana.set_stats(stats);
            player.abilities.mana.regen(now_ms);
            for event in player.abilities.take_events() {
                match event {
                    AbilityEvent::Cast {
                        action,
                        spell,
                        kind,
                    } => casts.push((entity, action, spell, kind)),
                    AbilityEvent::Performed { ability } => {
                        performed.push((entity, Trigger::Performed, ability));
                    }
                    AbilityEvent::AfterPerformed { ability } => {
                        performed.push((entity, Trigger::AfterPerformed, ability));
                    }
                    AbilityEvent::Strike {
                        strike,
                        attack,
                        steer_until_ms,
                        record,
                        fragment_elapsed_ms,
                    } => strikes.push((
                        entity,
                        strike,
                        attack,
                        steer_until_ms,
                        hit_start_ms(
                            player.abilities.record_ms(record, now_ms, lead),
                            fragment_elapsed_ms,
                        ),
                    )),
                    AbilityEvent::StrikeCut(strike) => cuts.push((entity, strike)),
                }
            }
        }
        for (entity, strike, attack, steer_until_ms, started_ms) in strikes {
            self.start_ability_strike(
                entity,
                (strike, *attack, steer_until_ms),
                started_ms,
                now_ms,
            );
        }
        for (entity, strike) in cuts {
            self.cut_ability_strike(entity, Some(strike), now_ms);
        }
        // The `OnPerform` abilities of the curse effects ([`super::afflictions`]) and the
        // held passives' `AbilityTrigger` rows ([`super::passives`]).
        for (entity, trigger, ability) in performed {
            if trigger == Trigger::Performed {
                self.ability_performed(entity);
            }
            self.performed_passives(entity, (trigger, ability), now_ms);
        }
        let mut results = Vec::new();
        for (entity, action, spell, kind) in casts {
            results.extend(self.cast_ability_spell(entity, &action, &spell, kind, now_ms));
        }
        self.effect_flights_due(now_ms);
        results.extend(self.tick_spell_areas(now_ms));
        results
    }
    /// Casts `spell` of ability action `action` for player `entity` at `now_ms`: a spell with a
    /// projectile flies ([`SimWorld::fire_ability_spell`]), any other opens its area at once
    /// ([`SimWorld::ability_spell_area`]).
    pub(super) fn cast_ability_spell(
        &mut self,
        entity: Entity,
        action: &str,
        spell: &SpellRow,
        kind: CastKind,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let Some(caster) = self.caster(entity) else {
            return Vec::new();
        };
        tracing::debug!(
            player = caster.number,
            action,
            spell = %spell.id,
            ?kind,
            projectile = spell.projectile.is_some(),
            "ability spell cast"
        );
        match spell.projectile {
            Some(projectile) => self.fire_ability_spell(&caster, spell, projectile, now_ms),
            None => {
                self.ability_spell_area(&caster, action, spell, now_ms);
                Vec::new()
            }
        }
    }

    /// Player `entity` as the caster of a spell.
    fn caster(&self, entity: Entity) -> Option<Caster> {
        let player = self.world.get::<Player>(entity)?;
        let body = self.world.get::<super::Body>(entity)?;
        Some(Caster {
            entity,
            connection: player.connection.clone(),
            number: player.number,
            from: body.motion.position(),
            view: player.view,
            camera: player.camera,
            aim: player.aim,
            lock_target: self
                .world
                .get::<super::Vitals>(entity)
                .and_then(|vitals| vitals.lock_target()),
        })
    }

    /// Fires the `projectile` of `spell` from `caster` at `now_ms` along the line of a basic
    /// shot ([`SimWorld::shot_aim`]): toward its locked mob, else to the aim point of its input,
    /// else to the point under its crosshair among the bodies the spell can meet. The first mob
    /// on its line takes the damage row and the status effects when its targets take enemies;
    /// the first other player on it the status effects when they take friends; both splash over
    /// the spell's radius (Inferred: a flying spell's `Radius` is its impact's). Its secondary
    /// spell opens where it ends: on what it met first, else at its range or the end of its
    /// flight (Inferred: no ground under the line is known).
    fn fire_ability_spell(
        &mut self,
        caster: &Caster,
        spell: &SpellRow,
        projectile: SpellProjectile,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let places = self.attack_places(caster.entity);
        let splash_m = spell.radius_m.unwrap_or_default();
        let shot = projectile
            .flight
            .map_or(Shot::hit_scan(projectile.range_m), |flight| {
                Shot::projectile(projectile.range_m, projectile.radius_m, flight)
            })
            .with_splash(splash_m);
        let targets = spell.target_types.as_deref().unwrap_or_default();
        let takes_enemies = ENEMY_TARGETS.contains(&targets);
        let enemy_row = spell.damage_row.as_deref().filter(|_| takes_enemies);
        // A spell on enemies with status effects and no damage row puts its effects on them.
        let reaches_enemies =
            takes_enemies && (enemy_row.is_some() || !spell.status_effects.is_empty());
        let friends = (!spell.status_effects.is_empty() && FRIEND_TARGETS.contains(&targets))
            .then(|| self.friend_places(caster.entity));
        // The crosshair meets the bodies the spell can meet: the mobs and foes when it reaches
        // enemies, the other players when it reaches friends. A lock aims at its mob, which is
        // among the mobs.
        let locked = caster.lock_target.is_some();
        let bodies: Vec<(u64, Position, Capsule)> = places
            .iter()
            .filter(|_| reaches_enemies || locked)
            .chain(friends.iter().flatten())
            .copied()
            .collect();
        let aim = Aim {
            facing: caster.view.map(|view| view.yaw),
            pitch: Some(caster.view.map_or(0.0, |view| view.pitch)),
            lock_target: caster.lock_target,
            point: fresh_aim(caster.aim, now_ms),
            camera: caster.camera,
        };
        let Some(aim) = self.shot_aim(&shot, (caster.from, aim), &bodies) else {
            return vec![Err(AttackRefusal::NoAim)];
        };
        let places = self.shot_places(&places, caster.from, aim);
        let met_mob = reaches_enemies
            .then(|| first_on_line(&shot, caster.from, aim, &places))
            .flatten();
        // A friend behind a solid of the level is not met: the shot stops at the solid, as a shot
        // at a mob does (a heal on a locked group member through a wall heals no one).
        let met_friend = friends.as_deref().and_then(|friends| {
            first_on_line(&shot, caster.from, aim, friends).filter(|met| {
                matches!(
                    self.shot_stop(&shot, (caster.from, aim), Some(*met), friends),
                    ShotEnd::Body { .. }
                )
            })
        });
        let mut results = Vec::new();
        let entity = self.shot_entity_of(
            &caster.connection,
            &shot,
            &ShotHit::plain(spell.damage_row.as_deref().unwrap_or_default()),
            (caster.from, aim),
            now_ms,
        );
        // Where the shot stops: the mob it met, a solid or the ground before it, or nowhere.
        // A spell on friends only flies to the same stop, where its secondary opens.
        let stop = self.shot_stop(&shot, (caster.from, aim), met_mob, &places);
        let end = reaches_enemies.then_some(stop);
        // The line and the end of each spell shot, to check them against the crosshair (live
        // 2026-12-08: light casts with the crosshair on a mob 14.7 m away hurt nothing).
        tracing::debug!(
            player = caster.number,
            spell = %spell.id,
            ?aim,
            ?end,
            friend = ?met_friend.map(|(friend, _)| friend),
            "ability spell fired"
        );
        let effects = (!spell.status_effects.is_empty())
            .then_some((spell.status_effects.as_slice(), caster.number));
        match end {
            Some(ShotEnd::Body {
                target: mob,
                flight_s,
            }) => {
                let hit = ShotHit {
                    damage_id: enemy_row,
                    effects,
                    headshot: meets_head(&shot, (caster.from, aim), mob, &places),
                    volume: self.line_volume(&shot, (caster.from, aim), mob, &places),
                };
                self.launch(
                    &caster.connection,
                    (shot, hit),
                    (mob, entity),
                    flight_s,
                    now_ms,
                );
            }
            Some(ShotEnd::Level { stop, flight_s }) => {
                let hit = ShotHit {
                    damage_id: enemy_row,
                    effects,
                    headshot: false,
                    volume: None,
                };
                self.launch_to_level(
                    &caster.connection,
                    (shot, hit),
                    (stop, entity),
                    flight_s,
                    now_ms,
                );
                results.push(Ok(AttackOutcome::Missed));
            }
            Some(ShotEnd::Free) => results.push(Ok(AttackOutcome::Missed)),
            None => {}
        }
        if let Some((met, flight_s)) = met_friend {
            self.effect_flights.push(EffectFlight {
                target: Entity::from_bits(met),
                effects: spell.status_effects.clone(),
                source: caster.number,
                hit_amount: self.spell_heal_base(caster.entity),
                splash_m,
                land_ms: now_ms.saturating_add(flight_ms(flight_s)),
            });
        }
        let inner: Vec<SpellRow> = spell.inner_spells().collect();
        if !inner.is_empty() {
            let (at, flight_s) = self.shot_end(caster, &shot, aim, stop, met_friend);
            let opens_ms = now_ms.saturating_add(flight_ms(flight_s));
            let heal_base = self.spell_heal_base(caster.entity);
            for inner in &inner {
                self.open_spell_area(SpellArea::new(caster, inner, at, opens_ms, heal_base));
            }
        }
        results
    }

    /// The living players but `caster` and its PvP foes ([`SimWorld::pvp_foes`]), with their
    /// bodies, as a shot meets them (by entity bits).
    fn friend_places(&mut self, caster: Entity) -> Vec<(u64, Position, Capsule)> {
        let mut query = self.world.query::<(Entity, &super::Body, &super::Vitals)>();
        let living: Vec<(Entity, Position)> = query
            .iter(&self.world)
            .filter(|(other, _, vitals)| *other != caster && !vitals.health.is_dead())
            .map(|(other, body, _)| (other, body.motion.position()))
            .collect();
        living
            .into_iter()
            .filter(|(other, _)| !self.pvp_foes(caster, *other))
            .map(|(other, at)| (other.to_bits(), at, PLAYER_CAPSULE))
            .collect()
    }

    /// Where `shot` of `caster` along `aim` ends, and after how long (seconds): at the friend it
    /// meets first, else at its `stop` ([`SimWorld::shot_stop`]: the mob, or the solid or ground
    /// in front of it), else at its end ([`Shot::end`]). Retail `general-other-01`: an Orb of
    /// Protection cast at the caster's feet spawned its impact (80.743 s) and the caster got its
    /// heal (80.826 s). Live 2026-12-12 03:27:55.356 (sim-4): the Orb stopped on the ground
    /// 1.17 m away and its heal area opened at the end of its reach, 48 m away.
    fn shot_end(
        &mut self,
        caster: &Caster,
        shot: &Shot,
        aim: AimLine,
        stop: ShotEnd,
        met_friend: Option<(u64, f32)>,
    ) -> (Position, f32) {
        let stopped = match stop {
            ShotEnd::Body { target, flight_s } => self.target_at(target).map(|at| (at, flight_s)),
            ShotEnd::Level { stop, flight_s } => Some((stop.at, flight_s)),
            ShotEnd::Free => None,
        };
        let friend = met_friend.and_then(|(bits, flight_s)| {
            let at = self
                .world
                .get::<super::Body>(Entity::from_bits(bits))?
                .motion
                .position();
            Some((at, flight_s))
        });
        let first = match (stopped, friend) {
            (Some(stopped), Some(friend)) => Some(if friend.1 < stopped.1 {
                friend
            } else {
                stopped
            }),
            (one, other) => one.or(other),
        };
        first.unwrap_or_else(|| {
            let (distance_m, time_s) = shot.end();
            (ahead_of(caster.from, aim.yaw, distance_m), time_s)
        })
    }

    /// Opens the area `spell` of `caster` at `now_ms` where the caster aims ([`aimed_point`])
    /// ([`super::spell_areas`]), and its secondary and tertiary spells' areas at the same place,
    /// within its own area ([`SpellRow::inner_spells`]). Observed in
    /// the data: the Slam upgrade `Spell_Flail_Slam_AOE_Upgrade` holds no status effect, and its
    /// damage over time is its secondary `Spell_Flail_Slam_AOE_DoT`'s `Status_Flail_HexDoT`
    /// (live 2026-11-12: without it the upgraded Slam left no damage over time). Inferred: an
    /// area that flies nowhere opens its secondary where it opens itself, as a projectile's
    /// opens where the projectile ends.
    fn ability_spell_area(&mut self, caster: &Caster, action: &str, spell: &SpellRow, now_ms: u64) {
        let reach_m = spell.cast_distance_m.unwrap_or_default().max(0.0);
        // Self-cast Life Staff spells (`*_SelfCast`, `*_SelfLoop`, `*_Self*` in
        // `player-abilities.json`: `Spell_LifeStaff_LightsEmbrace_Self`,
        // `Spell_LifeStaff_DivineEmbrace_Self*`, `Spell_LifeStaff_SacredGround_Self*`) carry
        // `cast_distance_m: 25.0` from the shared spell row, yet target the caster at `caster.from`.
        // Single-target friendly heals (`target_types: "Friend"`, `radius_m <= 1.0`, `reach_m > 0`,
        // i.e. `Spell_LifeStaff_LightsEmbrace` and `Spell_LifeStaff_DivineEmbrace*`) snap to a
        // friendly player near the aim point when one is present and default to `caster.from`
        // otherwise (live 2026-12-05 `live-20261205a` 01:00:26 UTC: `Spell_LifeStaff_LightsEmbrace`
        // with `radius_m = 0.5` landed 1.08 m ahead on the ground and missed the solo caster).
        let self_cast = action.ends_with("_SelfCast")
            || action.ends_with("_SelfLoop")
            || spell.id.contains("_Self");
        let single_friend_heal = spell.target_types.as_deref() == Some("Friend")
            && spell.radius_m.is_some_and(|radius| radius <= 1.0)
            && reach_m > 0.0;
        let at = if self_cast {
            caster.from
        } else if single_friend_heal {
            let aimed = aimed_point(&*self.ground, caster, reach_m, now_ms);
            const FRIEND_SNAP_M: f32 = 2.5;
            self.friend_places(caster.entity)
                .into_iter()
                .map(|(_, pos, _)| pos)
                .filter(|pos| {
                    pos.horizontal_distance(caster.from) <= reach_m
                        && pos.horizontal_distance(aimed) <= FRIEND_SNAP_M
                })
                .min_by(|a, b| {
                    a.horizontal_distance(aimed)
                        .total_cmp(&b.horizontal_distance(aimed))
                })
                .unwrap_or(caster.from)
        } else {
            aimed_point(&*self.ground, caster, reach_m, now_ms)
        };
        let heal_base = self.spell_heal_base(caster.entity);
        self.open_spell_area(SpellArea::new(caster, spell, at, now_ms, heal_base));
        for inner in spell.inner_spells() {
            self.open_spell_area(SpellArea::new(caster, &inner, at, now_ms, heal_base));
        }
    }

    /// The base of the `HealthModifierDamageBased` heals of the spell effects of player
    /// `caster`: the damage of the weapon in its hand at its gear score (else the config's
    /// weapon, as a hit: [`SimWorld::hit_paced`]). Inferred from the data: Sacred Ground's effect
    /// holds 0.16 and Light's Embrace's 0.8, the shares of the weapon damage their tooltips
    /// name. The spell's damage row is not in it: the heal rows hold a coefficient of 0
    /// (`LifeStaff_SacredGround`, `LifeStaff_LightsEmbrace`, `LifeStaff_DivineEmbrace`), and
    /// with it those heals gave nothing (live 2026-11-10). An effect with `UseHealScalingValue`
    /// takes it times its healer's scaling ([`SimWorld::healer_scaling`]).
    pub(super) fn spell_heal_base(&self, caster: Entity) -> f64 {
        self.held_weapon(caster).map_or_else(
            || self.bare_hands(caster).base_damage,
            |(weapon, gear_score)| weapon.base_damage * weapon_damage_scale(gear_score),
        )
    }

    /// The base of the `HealthModifierDamageBased` damage of the spell effects of player
    /// `caster` on its enemies: the heal base ([`SimWorld::spell_heal_base`]) times the
    /// attribute scaling of the weapon in its hand (else the config's), as a hit of it scales
    /// ([`SimWorld::hit_paced`]). Inferred from the data: Ice Storm's damage row
    /// `IceMagic_IceStorm` holds `DmgCoef` 0.17 and its effect `IceMagic_IceStorm_Damage`
    /// `HealthModifierDamageBased` -0.17, so a tick takes what the storm's first hit takes
    /// before the target's armor.
    pub(super) fn spell_damage_base(&self, caster: Entity) -> f64 {
        let weapon = self.hand_weapon(caster);
        self.spell_heal_base(caster) * self.damage_scaling(caster, &weapon)
    }

    /// The living players within `radius` of `centre`.
    pub(super) fn players_within(&mut self, centre: Position, radius: f32) -> Vec<Entity> {
        let mut query = self.world.query::<(Entity, &super::Body, &super::Vitals)>();
        query
            .iter(&self.world)
            .filter(|(_, body, vitals)| {
                !vitals.health.is_dead()
                    && body.motion.position().horizontal_distance(centre) <= radius
            })
            .map(|(entity, _, _)| entity)
            .collect()
    }

    /// Puts the spell `effects` of player `source`, whose spell hits for `hit_amount`, on player
    /// `entity`; with `keep_held`, an effect it holds stays as it is. An effect that scales with
    /// its healer (`UseHealScalingValue`) takes `hit_amount` times the healer's scaling
    /// ([`SimWorld::healer_scaling`]).
    pub(super) fn spell_effects_on_player(
        &mut self,
        entity: Entity,
        effects: &[String],
        (source, hit_amount): (u64, f64),
        keep_held: bool,
    ) {
        let content = Arc::clone(&self.content);
        let rules = &content.status_effects;
        let server_ms = self.server_ms;
        let scaled_amount = hit_amount * self.healer_scaling(source);
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            for effect in effects {
                if keep_held && holds_effect(&player.status_effects, rules, effect) {
                    continue;
                }
                let amount = if rules
                    .by_id(effect)
                    .is_some_and(|rule| rule.scales_with_healer)
                {
                    scaled_amount
                } else {
                    hit_amount
                };
                player
                    .status_effects
                    .add_spell_effect(rules, effect, source, amount, server_ms);
            }
        }
    }

    /// The multiple of the heals of player `healer` whose effect scales with the healer
    /// (`UseHealScalingValue`): its level and Focus
    /// ([`nw_content::attribute_damage::AttributeDamage::heal_scaling`]) times its outgoing heal
    /// mods ([`StatusEffects::outgoing_heal_scale`]). A mob, or a player not here, heals by the
    /// plain base.
    pub(super) fn healer_scaling(&mut self, healer: u64) -> f64 {
        let Some(entity) = self.player_by_number(healer) else {
            return PLAIN_HEAL_SCALING;
        };
        let Some((level, values)) = self.level_and_attributes(entity) else {
            return PLAIN_HEAL_SCALING;
        };
        let focus = values
            .get(usize::try_from(FOCUS).unwrap_or(usize::MAX))
            .copied()
            .unwrap_or_default();
        let outgoing = self
            .world
            .get::<Player>(entity)
            .map_or(PLAIN_HEAL_SCALING, |player| {
                player
                    .status_effects
                    .outgoing_heal_scale(&self.content.status_effects)
            });
        self.content.attribute_damage.heal_scaling(level, focus) * outgoing
    }

    /// Puts the spell `effects` of `source`, whose spell hits for `hit_amount`, on mob `mob` of
    /// this sim (a mob of another sim holds its effects there: Unknown how retail moves them,
    /// so they stay off); with `keep_held`, an effect it holds stays as it is. An effect with
    /// `HealthModifierDamageBased` changes the mob's health by its share of `hit_amount` each
    /// tick: Ice Storm's `IceMagic_IceStorm_Damage` (-0.17 each 0.33 s). Before, live
    /// 2026-12-03: the mob's effects held no hit, so the storm's ticks took 0 and only its first
    /// hit hurt.
    pub(super) fn spell_effects_on_mob(
        &mut self,
        mob: u64,
        effects: &[String],
        (source, hit_amount): (u64, f64),
        keep_held: bool,
    ) {
        if effects.is_empty() || self.mobs.get(mob).is_none() {
            return;
        }
        let content = Arc::clone(&self.content);
        let rules = &content.status_effects;
        let server_ms = self.server_ms;
        let held = self.mob_effects.entry(mob).or_default();
        for effect in effects {
            if keep_held && holds_effect(held, rules, effect) {
                continue;
            }
            held.add_spell_effect(rules, effect, source, hit_amount, server_ms);
        }
    }

    /// Takes the spell `effects` off player `entity`.
    pub(super) fn clear_spell_effects_on_player(&mut self, entity: Entity, effects: &[String]) {
        let content = Arc::clone(&self.content);
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            for crc in effect_crcs(&content.status_effects, effects) {
                player.status_effects.remove(crc);
            }
        }
    }

    /// Takes the spell `effects` off mob `mob`.
    pub(super) fn clear_spell_effects_on_mob(&mut self, mob: u64, effects: &[String]) {
        let content = Arc::clone(&self.content);
        if let Some(held) = self.mob_effects.get_mut(&mob) {
            for crc in effect_crcs(&content.status_effects, effects) {
                held.remove(crc);
            }
        }
    }

    /// Lands the status effects of the friendly projectiles that got to their player at
    /// `now_ms`: on it and the living players within the splash of it.
    fn effect_flights_due(&mut self, now_ms: u64) {
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.effect_flights)
            .into_iter()
            .partition(|flight| now_ms >= flight.land_ms);
        self.effect_flights = later;
        for flight in due {
            let Some(at) = self
                .world
                .get::<super::Body>(flight.target)
                .map(|body| body.motion.position())
            else {
                continue;
            };
            let mut takers = self.players_within(at, flight.splash_m);
            if let Some(source) = self.player_by_number(flight.source) {
                takers.retain(|taker| !self.pvp_foes(source, *taker));
            }
            if !takers.contains(&flight.target) {
                takers.push(flight.target);
            }
            for taker in takers {
                self.spell_effects_on_player(
                    taker,
                    &flight.effects,
                    (flight.source, flight.hit_amount),
                    false,
                );
            }
        }
    }
}

/// An aim point of the input counts for a cast for this long (retail: the point came 1 to 34
/// ms before its spell spawned in 6 casts; a point 21.9 s old was not the spell's place).
/// Inferred: the tick and the cast point of an action add to the retail 34 ms.
const AIM_POINT_MS: u64 = 200;

/// The aim point of the input `aim` (the point, when it came) that counts at `now_ms`.
pub(super) fn fresh_aim(aim: Option<(Position, u64)>, now_ms: u64) -> Option<Position> {
    aim.filter(|(_, came_ms)| now_ms.saturating_sub(*came_ms) <= AIM_POINT_MS)
        .map(|(at, _)| at)
}
/// A look this flat or higher meets no floor within reach (Inferred).
const MIN_AIM_PITCH: f32 = 0.01;
/// The smallest share of a look's length that counts as ground-plane reach: a look almost
/// straight down still gets a line of bounded length (Inferred).
const MIN_LOOK_LEVEL: f32 = 0.1;

/// Where `caster` aims a spell of reach `reach_m` at `now_ms` on `ground`, never farther than
/// the reach from the caster (Inferred: `CastDistance` is the most a cast goes). Observed in
/// the retail `general-other-01` (11 Sacred Ground and Orb of Protection area spells, their
/// `strtpos`): the aim point of the client's input (row 3) when one came with the cast (0.1 to
/// 0.5 m from the spell in 6 casts); else the point where the look from the camera meets the
/// floor (0.08 to 0.27 m in 3 casts). Rain of Arrows sends no aim point (the retail
/// `Hive_firestaff_and_bow_skill_tree` ledger at 230.128 s: the camera 5.2 m over the
/// caster's floor, the look 0.693 down, the rain 0.01 m from where that look meets the floor):
/// the look meets the level's real ground, its terrain or a solid of its structures
/// ([`look_meets_level`]), not a flat floor at the caster's height (live 2026-11-21: rains on
/// a slope opened where a flat floor would be). A ground with no data under the look falls back
/// to the caster's floor. Before, the area opened the whole reach ahead (Sacred Ground 25 m)
/// and healed nobody (live 2026-11-10); retail's were 1.7 to 20 m from the caster. Without a
/// camera or with a look that meets no floor it is the reach ahead.
fn aimed_point(ground: &dyn Ground, caster: &Caster, reach_m: f32, now_ms: u64) -> Position {
    let within_reach = |at: Position| {
        let distance_m = at.horizontal_distance(caster.from);
        if distance_m <= reach_m || distance_m <= f32::EPSILON {
            return at;
        }
        let share = reach_m / distance_m;
        let (x, y) = (
            caster.from.x + (at.x - caster.from.x) * share,
            caster.from.y + (at.y - caster.from.y) * share,
        );
        Position {
            x,
            y,
            z: ground.floor_at(x, y, at.z).unwrap_or(at.z),
        }
    };
    let yaw = caster.view.map_or(0.0, |view| view.yaw);
    let on_level = |camera: Position, view: LookDir| {
        let look = AimLine {
            yaw: view.yaw,
            pitch: view.pitch,
        };
        let range_m = (reach_m + camera.horizontal_distance(caster.from))
            / view.pitch.cos().max(MIN_LOOK_LEVEL);
        look_meets_level(ground, camera, look, range_m)
    };
    let hit = caster
        .camera
        .zip(caster.view)
        .and_then(|(camera, view)| on_level(camera, view));
    let (at, source) = if let Some(at) = fresh_aim(caster.aim, now_ms) {
        (within_reach(at), "the input's aim point")
    } else if let Some(hit) = hit {
        (within_reach(hit), "the camera's look on the level")
    } else {
        match (caster.camera, caster.view) {
            (Some(camera), Some(view))
                if view.pitch >= MIN_AIM_PITCH && camera.z > caster.from.z =>
            {
                // The pitch is positive down: the look falls `sin(pitch)` per metre.
                let along_m = (camera.z - caster.from.z) / view.pitch.sin() * view.pitch.cos();
                let floor = ahead_of(camera, yaw, along_m);
                (
                    within_reach(Position {
                        z: caster.from.z,
                        ..floor
                    }),
                    "the camera's look on the caster's floor",
                )
            }
            _ => (ahead_of(caster.from, yaw, reach_m), "the reach ahead"),
        }
    };
    // Which source placed the spell, to check each one against retail's spell places (live
    // 2026-11-21: a Rain of Arrows opened 3.8 m from its caster, from a source the log did not
    // name).
    tracing::debug!(
        player = caster.number,
        source,
        distance_m = at.horizontal_distance(caster.from),
        aim_age_ms = ?caster.aim.map(|(_, came_ms)| now_ms.saturating_sub(came_ms)),
        camera = caster.camera.is_some(),
        "spell aimed"
    );
    at
}

/// The point `distance_m` ahead of `from` along `yaw`, at its height.
fn ahead_of(from: Position, yaw: f32, distance_m: f32) -> Position {
    Position {
        x: from.x - yaw.sin() * distance_m,
        y: from.y + yaw.cos() * distance_m,
        z: from.z,
    }
}

/// Whether `held` holds the status effect `effect` (any id `rules` knows).
fn holds_effect(
    held: &super::status_effects::StatusEffects,
    rules: &StatusEffectRules,
    effect: &str,
) -> bool {
    rules.by_id(effect).is_some_and(|rule| held.holds(rule.crc))
}

/// The CRCs of the status effects `effects` that `rules` knows.
fn effect_crcs(rules: &StatusEffectRules, effects: &[String]) -> Vec<u32> {
    effects
        .iter()
        .filter_map(|effect| rules.by_id(effect).map(|rule| rule.crc))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nw_content::player_abilities::{AbilityList, ListAction};
    use nw_content::player_attacks::Flight;
    use nw_content::player_cage::{CageList, PlayerCage};
    use nw_content::status_effects::{EffectSourceRow, StatusEffectSource};
    use nw_formats::mannequin::{AbilityUse, Condition, CooldownActivity, CooldownStart};

    use super::*;
    use crate::combat::test_support::TEST_SWORD_DAMAGE;
    use crate::mobs::mob_entity;
    use crate::world::tests::{CELL_M, NOW, join, table, test_spawn, tick, world_with_spawns};

    #[test]
    fn a_first_own_state_gets_each_keys_whole_map_with_the_running_cooldowns() {
        const SERVER_MS: u64 = 1_000_000;
        const TRIP: u32 = 11;
        const SLAM: u32 = 12;
        const BLAST: u32 = 13;
        let end_us = (SERVER_MS + 5_000) * US_PER_MS;
        let start_us = (SERVER_MS - 1_000) * US_PER_MS;
        let mut run = AbilityRun::default();
        run.restore_cooldowns(
            &[
                PlayerAbilityCooldown {
                    ability: SLAM,
                    key: 1,
                    start_us,
                    end_us,
                },
                PlayerAbilityCooldown {
                    ability: BLAST,
                    key: 2,
                    start_us,
                    end_us: start_us + 1,
                },
            ],
            (0, SERVER_MS - 2_000),
        );
        let maps = run.whole_cooldown_maps(&[TRIP, SLAM, BLAST], SERVER_MS);
        let idle = |ability| AbilityCooldown {
            ability,
            end_us: NO_COOLDOWN_US,
            start_us: NO_COOLDOWN_US,
        };
        assert_eq!(maps[0], [idle(TRIP), idle(SLAM), idle(BLAST)]);
        assert_eq!(
            maps[1],
            [
                idle(TRIP),
                AbilityCooldown {
                    ability: SLAM,
                    end_us,
                    start_us,
                },
                idle(BLAST)
            ],
            "the running cooldown in its key's map"
        );
        assert_eq!(
            maps[2],
            [idle(TRIP), idle(SLAM), idle(BLAST)],
            "an ended one is idle"
        );
        assert!(
            run.take_cooldown_changes().is_empty(),
            "the maps carry the changes"
        );
    }

    /// The ability of the ledger tests ([`ledger_runner`]), its cooldown and its spell's cost.
    const SMITE: &str = "Ability_Life_Staff_Smite";
    const COOLDOWN_MS: u64 = 4_000;
    const COST: f32 = 16.0;
    const SERVER_MS: u64 = 846_279_677_606;
    /// The use of [`SMITE`] in the ledger test list: its move, its cooldown and its perform.
    const USE: ActionRef = ActionRef { list: 0, action: 0 };
    /// The step a transition clip of [`USE`] asks for: it performs [`SMITE`] too.
    const FOLLOW_UP: ActionRef = ActionRef { list: 0, action: 1 };
    /// The key of the test press.
    const KEY: usize = 1;
    /// The number of the test player.
    const PLAYER: u64 = 1;
    /// The own state number of the test record.
    const COUNTER: u16 = 7_700;
    /// A mana clip's cost (the flame thrower's cost id).
    const CLIP_COST: f32 = 2.5;
    /// Yaw toward -x.
    const FACING_WEST: f32 = std::f32::consts::FRAC_PI_2;
    const MOB_X: f32 = CELL_M / 2.0;
    const CASTER_X: f32 = MOB_X + 10.0;
    /// A row of the test combat data.
    const DAMAGE_ROW: &str = "1H_Sword_Attack1";
    const BOLT_RANGE_M: f32 = 40.0;
    const BOLT_RADIUS_M: f32 = 0.15;
    const BOLT_SPEED_MPS: f32 = 30.0;
    const BOLT_LIFETIME_S: f32 = 2.0;
    /// The second mob stands this far east of the first, nearer the caster.
    const SPLASH_GAP_M: f32 = 1.5;
    /// To the near mob (10 - 1.5 m) at 30 m/s, and a little.
    const BOLT_FLIGHT_MS: u64 = 300;
    const SPLASH_M: f32 = 3.0;
    const FAR_M: f32 = 6.0;
    /// After the hit interval of the first bolt.
    const LATER_MS: u64 = 5_000;
    const TICK_MS: u64 = 33;
    const FOCUS_MAX_MANA_SHARE: f64 = 0.1;
    const FOCUS_COOLDOWN_SHARE: f64 = -0.03;
    const FOCUS_MANA_MAX: f32 = 110.0;
    /// [`COOLDOWN_MS`] x 0.97.
    const FOCUS_COOLDOWN_MS: u64 = 3_880;
    /// One second of mana regen.
    const REGEN_PROBE_MS: u64 = 1_000;

    /// An action of the ledger test list named `name` with the ability parts `ability`.
    /// The cooldown activity of `ability` that starts the table's cooldown as its action
    /// starts.
    fn cooldown_on_start(ability: &str) -> Vec<CooldownActivity> {
        vec![CooldownActivity {
            condition: Condition::True,
            resets: false,
            ability: ability.to_owned(),
            indefinite: false,
            on_enter: CooldownStart::Enable,
            on_exit: CooldownStart::NoEffect,
        }]
    }

    fn action(name: &str, ability: AbilityUse) -> ListAction {
        ListAction {
            name: name.to_owned(),
            fragment: String::new(),
            activation: None,
            deactivation: None,
            tag_activities: Vec::new(),
            ability: Some(ability),
            casts: Vec::new(),
            charge_take: None,
            move_clears: Vec::new(),
            group_clears: Vec::new(),
            fragment_cases: Vec::new(),
            state_activities: Vec::new(),
            motion_activities: Vec::new(),
        }
    }

    /// A runner whose one list holds [`USE`] and [`FOLLOW_UP`], with [`SMITE`]'s cooldown.
    fn ledger_runner() -> CageRunner {
        let list = AbilityList {
            actions: vec![
                action(
                    "Smite",
                    AbilityUse {
                        move_name: Some(SMITE.to_owned()),
                        performs: vec![SMITE.to_owned()],
                        cooldowns: cooldown_on_start(SMITE),
                        ..AbilityUse::default()
                    },
                ),
                action(
                    "Smite_Cast",
                    AbilityUse {
                        performs: vec![SMITE.to_owned()],
                        ..AbilityUse::default()
                    },
                ),
            ],
            cooldowns_ms: BTreeMap::from([(SMITE.to_owned(), COOLDOWN_MS)]),
            ..AbilityList::default()
        };
        CageRunner::new(
            Arc::new(PlayerCage {
                lists: vec![CageList {
                    list,
                    ..CageList::default()
                }],
                ..PlayerCage::default()
            }),
            Arc::default(),
            Arc::default(),
        )
    }

    /// The test record at sim time `now_ms` with the ability stats `stats`.
    fn record(stats: AbilityStats, now_ms: u64) -> AbilityRecord {
        AbilityRecord {
            player: PLAYER,
            stats,
            key: KEY,
            counter: COUNTER,
            now_ms,
            server_ms: SERVER_MS + now_ms,
        }
    }

    /// The test record at sim time 0 with no ability stats.
    fn first_record() -> AbilityRecord {
        record(AbilityStats::default(), 0)
    }

    /// A hit of the test combat data.
    fn hit() -> Box<BasicAttack> {
        Box::new(
            crate::combat::test_support::test_player_attacks()
                .stance(nw_content::player_attacks::stance_key(
                    crate::combat::test_support::TEST_SWORD_STANCE,
                ))
                .and_then(|stance| stance.light.clone())
                .expect("light attack"),
        )
    }

    /// The cast of the test spell by [`USE`] as `kind`, from a cast clip or not.
    fn cast(kind: CastKind, from_clip: bool) -> AbilityEffect {
        AbilityEffect::Cast {
            action: USE,
            spell: Box::new(spell()),
            kind,
            from_clip,
        }
    }

    /// The spells `events` cast.
    fn casts(events: &[AbilityEvent]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, AbilityEvent::Cast { .. }))
            .count()
    }

    /// [`USE`] starts, and its cooldown activity starts Smite's cooldown of length `length`.
    fn use_with_cooldown(length: CooldownLength) -> Vec<AbilityEffect> {
        vec![
            AbilityEffect::Started {
                action: USE,
                from: None,
            },
            AbilityEffect::Cooldown {
                action: USE,
                ability: SMITE.to_owned(),
                length,
            },
        ]
    }

    #[test]
    fn a_started_use_starts_its_cooldown_for_the_press_key_and_performs_its_ability() {
        let runner = ledger_runner();
        let mut run = AbilityRun::default();
        let smite = lowercase_crc32(SMITE);
        run.apply(
            use_with_cooldown(CooldownLength::Table),
            &runner,
            &first_record(),
        );
        let start_us = SERVER_MS * US_PER_MS;
        assert_eq!(
            run.take_cooldown_changes(),
            [(
                KEY,
                AbilityCooldown {
                    ability: smite,
                    end_us: start_us + COOLDOWN_MS * US_PER_MS,
                    start_us,
                }
            )]
        );
        let test = CooldownTest {
            ability: SMITE.to_owned(),
            infinite: false,
        };
        assert!(run.cooldown_test(&test, COOLDOWN_MS - 1));
        assert!(!run.cooldown_test(&test, COOLDOWN_MS), "over at its end");
        assert_eq!(
            run.take_events(),
            [AbilityEvent::Performed { ability: smite }]
        );
    }

    #[test]
    fn a_performed_ability_ends_with_its_action_unless_its_clip_hands_it_on() {
        let runner = ledger_runner();
        let smite = lowercase_crc32(SMITE);
        let mut run = AbilityRun::default();
        let use_starts = AbilityEffect::Started {
            action: USE,
            from: None,
        };
        run.apply(vec![use_starts.clone()], &runner, &first_record());
        run.take_events();
        run.apply(
            vec![
                AbilityEffect::Stopped(USE),
                AbilityEffect::Started {
                    action: FOLLOW_UP,
                    from: Some(USE),
                },
            ],
            &runner,
            &first_record(),
        );
        assert_eq!(
            run.take_events(),
            [AbilityEvent::Performed { ability: smite }],
            "handed on: the follow-up performs it, nothing ends"
        );
        run.apply(
            vec![AbilityEffect::Stopped(FOLLOW_UP)],
            &runner,
            &first_record(),
        );
        assert_eq!(
            run.take_events(),
            [AbilityEvent::AfterPerformed { ability: smite }]
        );
        run.apply(
            vec![use_starts, AbilityEffect::Stopped(USE)],
            &runner,
            &first_record(),
        );
        assert_eq!(
            run.take_events(),
            [
                AbilityEvent::Performed { ability: smite },
                AbilityEvent::AfterPerformed { ability: smite }
            ],
            "a stop with no hand-on ends it"
        );
    }

    #[test]
    fn a_cast_pays_its_spell_a_channel_nothing_and_a_fragment_s_clips_once() {
        let runner = ledger_runner();
        let mut run = AbilityRun::default();
        run.apply(vec![cast(CastKind::Plain, false)], &runner, &first_record());
        assert!((run.mana.current - (MANA_MAX - COST)).abs() < f32::EPSILON);
        run.apply(
            vec![cast(CastKind::Channel, false)],
            &runner,
            &first_record(),
        );
        assert!(
            (run.mana.current - (MANA_MAX - COST)).abs() < f32::EPSILON,
            "a channel's clips pay it"
        );
        run.apply(
            vec![cast(CastKind::Plain, true), cast(CastKind::Plain, true)],
            &runner,
            &first_record(),
        );
        assert!(
            (run.mana.current - (MANA_MAX - 2.0 * COST)).abs() < f32::EPSILON,
            "the clips of one fragment pay one spell"
        );
        run.apply(
            vec![AbilityEffect::Fragment(USE), cast(CastKind::Plain, true)],
            &runner,
            &first_record(),
        );
        assert!(
            (run.mana.current - (MANA_MAX - 3.0 * COST)).abs() < f32::EPSILON,
            "the next fragment's clips pay again"
        );
        assert_eq!(casts(&run.take_events()), 5);
    }

    #[test]
    fn a_cast_with_too_little_mana_casts_nothing() {
        let runner = ledger_runner();
        let mut run = AbilityRun::default();
        run.mana.restore(COST - 1.0);
        run.apply(vec![cast(CastKind::Plain, false)], &runner, &first_record());
        assert!((run.mana.current - (COST - 1.0)).abs() < f32::EPSILON);
        assert!(run.take_events().is_empty());
    }

    #[test]
    fn a_raycast_places_the_spell_until_the_next_use_starts() {
        let runner = ledger_runner();
        let mut run = AbilityRun::default();
        let mana = run.mana.current;
        run.apply(
            vec![cast(CastKind::Raycast, false)],
            &runner,
            &first_record(),
        );
        assert!(run.spell_placed());
        assert!(run.take_events().is_empty(), "a raycast spawns no spell");
        assert!(
            (run.mana.current - mana).abs() < f32::EPSILON,
            "a raycast pays nothing"
        );
        run.apply(
            vec![AbilityEffect::Started {
                action: USE,
                from: None,
            }],
            &runner,
            &first_record(),
        );
        assert!(!run.spell_placed(), "a new use: no spell placed yet");
    }

    #[test]
    fn a_strike_is_cut_when_its_fragment_ends() {
        let runner = ledger_runner();
        let mut run = AbilityRun::default();
        let strike = || AbilityEffect::Strike {
            action: USE,
            hit: hit(),
            steer_until_ms: 0.0,
            fragment_elapsed_ms: TICK_MS,
        };
        run.apply(
            vec![strike(), AbilityEffect::Fragment(USE), strike()],
            &runner,
            &first_record(),
        );
        run.apply(vec![AbilityEffect::Stopped(USE)], &runner, &first_record());
        let numbers: Vec<(bool, u64)> = run
            .take_events()
            .into_iter()
            .filter_map(|event| match event {
                AbilityEvent::Strike { strike, .. } => Some((true, strike)),
                AbilityEvent::StrikeCut(strike) => Some((false, strike)),
                _ => None,
            })
            .collect();
        assert_eq!(numbers, [(true, 0), (false, 0), (true, 1), (false, 1)]);
    }

    #[test]
    fn mana_clips_pay_and_a_rune_takes_its_charge() {
        let runner = ledger_runner();
        let mut run = AbilityRun::default();
        run.charge.gain(MAX_CHARGE);
        run.apply(
            vec![
                AbilityEffect::ManaPay {
                    action: USE,
                    cost: CLIP_COST,
                },
                AbilityEffect::ChargeTake {
                    action: USE,
                    amount: 100,
                },
            ],
            &runner,
            &first_record(),
        );
        assert!((run.mana.current - (MANA_MAX - CLIP_COST)).abs() < f32::EPSILON);
        assert!(run.charge.points().abs() < f32::EPSILON);
        run.mana.restore(1.0);
        run.apply(
            vec![AbilityEffect::ManaPay {
                action: USE,
                cost: CLIP_COST,
            }],
            &runner,
            &first_record(),
        );
        assert!(run.mana.current.abs() < f32::EPSILON, "down to 0");
    }

    /// A shot waits for the attack input with its record and its fragment's own time in that
    /// record, from which its fire time counts ([`hit_start_ms`]).
    #[test]
    fn a_basic_shot_waits_for_the_attack_input_with_its_record() {
        let runner = ledger_runner();
        let mut run = AbilityRun::default();
        run.apply(
            vec![AbilityEffect::Shot {
                action: USE,
                hit: hit(),
                fragment_elapsed_ms: TICK_MS,
            }],
            &runner,
            &first_record(),
        );
        assert!(run.take_events().is_empty());
        assert_eq!(
            run.take_shots(),
            [FiredShot {
                record: COUNTER,
                attack: hit(),
                fragment_elapsed_ms: TICK_MS,
            }]
        );
    }

    #[test]
    fn the_markers_of_the_running_fragments_hold_the_moves() {
        let mut run = AbilityRun::default();
        run.set_markers(MoveMarkers::read(|marker| marker == FORCE_STRAFE_MARKER));
        assert!(run.strafes());
        assert!(!run.aims() && !run.force_walks());
        run.set_markers(MoveMarkers::read(|marker| {
            marker == FORCE_WALK_MARKER || marker == ABILITY_AIM_MARKER
        }));
        assert!(!run.strafes());
        assert!(run.aims() && run.force_walks());
    }

    /// An endless cooldown (a Power Shot load) ends at [`ENDLESS_END`] on both clocks, only the
    /// `IsInfinite` test and the plain one see it, a cut leaves it endless, and the next start
    /// of the ability (the shot's table cooldown, or an activity's own time) takes its place.
    #[test]
    fn an_endless_cooldown_runs_until_a_later_start_takes_its_place() {
        /// A time of an activity's own (`OnEnter="1.0"`).
        const OWN_MS: u32 = 1_000;
        /// A cut of half the time left.
        const HALF_CUT: f64 = -0.5;
        let runner = ledger_runner();
        let mut run = AbilityRun::default();
        let smite = lowercase_crc32(SMITE);
        let endless = CooldownTest {
            ability: SMITE.to_owned(),
            infinite: true,
        };
        let plain = CooldownTest {
            infinite: false,
            ..endless.clone()
        };
        run.apply(
            use_with_cooldown(CooldownLength::Endless),
            &runner,
            &first_record(),
        );
        let start_us = SERVER_MS * US_PER_MS;
        assert_eq!(
            run.take_cooldown_changes(),
            [(
                KEY,
                AbilityCooldown {
                    ability: smite,
                    end_us: ENDLESS_END,
                    start_us,
                },
            )],
            "the client gets the end of no end"
        );
        let far_ms = u64::from(u32::MAX);
        assert!(run.cooldown_test(&endless, far_ms) && run.cooldown_test(&plain, far_ms));
        run.cut_cooldowns(|ability| ability == smite, HALF_CUT, (0, SERVER_MS));
        assert!(run.take_cooldown_changes().is_empty(), "no time to cut");
        assert!(run.cooldown_test(&endless, far_ms));
        run.apply(
            vec![AbilityEffect::Cooldown {
                action: USE,
                ability: SMITE.to_owned(),
                length: CooldownLength::Fixed { ms: OWN_MS },
            }],
            &runner,
            &first_record(),
        );
        assert!(
            !run.cooldown_test(&endless, 0),
            "the own time takes its place"
        );
        assert!(run.cooldown_test(&plain, u64::from(OWN_MS) - 1));
        assert!(!run.cooldown_test(&plain, u64::from(OWN_MS)));
    }

    #[test]
    fn focus_shares_raise_the_mana_max_and_regen_and_shorten_the_cooldown() {
        let runner = ledger_runner();
        let stats = AbilityStats {
            max_mana: FOCUS_MAX_MANA_SHARE,
            mana_rate: 0.0,
            cooldown: FOCUS_COOLDOWN_SHARE,
        };
        let mut run = AbilityRun::default();
        run.mana.set_stats(stats);
        assert!((run.mana.max - FOCUS_MANA_MAX).abs() < 1e-3);
        run.apply(
            use_with_cooldown(CooldownLength::Table),
            &runner,
            &record(stats, 0),
        );
        let test = CooldownTest {
            ability: SMITE.to_owned(),
            infinite: false,
        };
        assert!(run.cooldown_test(&test, FOCUS_COOLDOWN_MS - 1));
        assert!(!run.cooldown_test(&test, FOCUS_COOLDOWN_MS));
        // Focus 250 (`Foc_Bonus_25_1`, `Foc_Bonus_100_1`) adds its `ManaRate` share: one second
        // gives back the retail rate.
        run.mana.set_stats(AbilityStats {
            mana_rate: f64::from(RETAIL_MANA_RATE_SHARE),
            ..stats
        });
        run.mana.current = 1.0;
        run.mana.regen(0);
        run.mana.regen(REGEN_PROBE_MS);
        assert!(
            (run.mana.current - 1.0 - RETAIL_MANA_REGEN_PER_S).abs() < 1e-3,
            "the retail rate at Focus 250: {}",
            run.mana.current
        );
    }
    const GROUND: &str = "Status_Ability_Lifestaff_SacredGround";
    const GROUND_EFFECT_S: f64 = 30.0;
    /// Sacred Ground's `Duration`.
    const GROUND_MS: i64 = 12_000;
    /// To the mob (10 m) at 30 m/s, and a little.
    const BOLT_TO_FAR_MS: u64 = 340;

    fn spell() -> SpellRow {
        SpellRow {
            id: "LifeStaff_Smite".to_owned(),
            types: None,
            shape: Some("Sphere".to_owned()),
            radius_m: Some(3.0),
            cast_distance_m: Some(20.0),
            duration_ms: Some(500),
            damage_row: None,
            status_effects: Vec::new(),
            target_types: Some("Enemy".to_owned()),
            mana_cost: Some(COST),
            projectile: None,
            clear_on_exit: false,
            clear_on_end: false,
            secondary: None,
            tertiary: None,
            slice_lasting_ms: None,
            attach_to_owner: false,
            blasts: Vec::new(),
        }
    }

    /// An area spell with a secondary spell opens both where it aims: the upgraded Slam's damage
    /// over time is its secondary's effect.
    #[test]
    fn an_area_spell_opens_its_secondary_spell_with_it() {
        let (mut world, caster) = spell_fight(&[MOB_X]);
        with_ground_effect(&mut world);
        let hex = SpellRow {
            radius_m: Some(SPLASH_M),
            damage_row: None,
            status_effects: vec![GROUND.to_owned()],
            ..spell()
        };
        let slam = SpellRow {
            radius_m: Some(SPLASH_M),
            cast_distance_m: Some(CASTER_X - MOB_X),
            secondary: Some(Box::new(hex)),
            ..spell()
        };
        world.cast_ability_spell(caster, "Test", &slam, CastKind::Plain, NOW);
        world.tick_spell_areas(NOW);
        let held = world.mob_effects.get(&mob_entity(0)).expect("effects");
        assert!(holds_effect(held, &world.content.status_effects, GROUND));
    }

    /// Oblivion (`VoidGauntlet_NullChamber_AoE`, client data): an area whose slice keeps it
    /// opens its secondary and its tertiary in its own area, with its radius, for as long as it
    /// lasts. Before, the damage over time took a point and one pass, and the empower never
    /// opened.
    #[test]
    fn an_area_opens_its_inner_spells_in_its_own_area_for_its_whole_life() {
        /// Off the aim, past a point's reach and inside the area.
        const OFF_AIM_M: f32 = 2.5;
        const LASTING_MS: u64 = 6_000;
        let (mut world, caster) = spell_fight(&[MOB_X, MOB_X + OFF_AIM_M]);
        with_ground_effect(&mut world);
        let inner = |id: &str, targets: &str| SpellRow {
            id: id.to_owned(),
            shape: None,
            radius_m: None,
            duration_ms: Some(-1),
            status_effects: vec![GROUND.to_owned()],
            target_types: Some(targets.to_owned()),
            ..spell()
        };
        let oblivion = SpellRow {
            radius_m: Some(SPLASH_M),
            cast_distance_m: Some(CASTER_X - MOB_X),
            duration_ms: Some(-1),
            target_types: Some("All".to_owned()),
            slice_lasting_ms: Some(LASTING_MS),
            secondary: Some(Box::new(inner("Dot", "Enemy"))),
            tertiary: Some(Box::new(inner("Empower", "Friend"))),
            ..spell()
        };
        world.cast_ability_spell(caster, "Test", &oblivion, CastKind::Plain, NOW);
        world.tick_spell_areas(NOW);
        assert_eq!(
            world.spell_areas.len(),
            3,
            "the area, its secondary and tertiary"
        );
        let rules = &world.content.status_effects;
        for mob in [mob_entity(0), mob_entity(1)] {
            let held = world.mob_effects.get(&mob).expect("effects");
            assert!(holds_effect(held, rules, GROUND), "mob {mob}");
        }
        world.tick_spell_areas(NOW + LASTING_MS - 1);
        assert_eq!(world.spell_areas.len(), 3, "open through its life");
        world.tick_spell_areas(NOW + LASTING_MS);
        assert!(world.spell_areas.is_empty(), "closed at its end");
    }

    #[test]
    fn the_rune_charge_fills_to_full_sends_whole_percents_and_a_rune_takes_it() {
        let mut charge = RuneCharge::default();
        assert_eq!(charge.take_change(), Some(0), "the first send");
        charge.gain(1.3);
        charge.gain(0.1625);
        assert_eq!(charge.take_change(), Some(1));
        assert_eq!(charge.take_change(), None, "no change");
        charge.gain(500.0);
        assert!(
            (charge.points() - MAX_CHARGE).abs() < f32::EPSILON,
            "a full charge at most"
        );
        assert_eq!(charge.take_change(), Some(100));
        charge.take(100);
        assert_eq!(charge.points(), 0.0);
        charge.take(100);
        assert_eq!(charge.points(), 0.0, "not below 0");
    }

    /// `IfItemInSlot` holds for the slots of the gear that hold an item: the weapon in the hand
    /// and the main-hand options with a weapon, not an empty option.
    #[test]
    fn the_filled_slots_are_those_of_the_worn_weapons() {
        let gear = super::super::gear::tests::gear_with_staff();
        let filled = filled_slots(&gear);
        assert!(filled.contains(&cage_sources::ACTIVE_MAIN_HAND));
        assert!(filled.contains(&"MAIN_HAND_OPTION_1") && filled.contains(&"MAIN_HAND_OPTION_2"));
        assert!(!filled.contains(&"MAIN_HAND_OPTION_3"), "an empty option");
        assert_eq!(
            filled.contains(&cage_sources::OFF_HAND),
            gear.off_hand_weapon().is_some()
        );
    }

    #[test]
    fn mana_comes_back_in_steps_up_to_its_max() {
        let mut mana = Mana {
            current: 50.0,
            ..Mana::default()
        };
        mana.regen(0);
        mana.regen(1_000);
        assert!((mana.current - (50.0 + MANA_REGEN_PER_S)).abs() < 1e-3);
        assert_eq!(mana.take_change(), Some(mana.current));
        assert_eq!(mana.take_change(), None, "sent");
        mana.regen(100_000);
        assert!((mana.current - MANA_MAX).abs() < f32::EPSILON);
    }

    #[test]
    fn an_empty_mana_waits_its_delay_before_it_comes_back() {
        const EMPTY_AT_MS: u64 = 10_000;
        let mut mana = Mana {
            current: 0.0,
            ..Mana::default()
        };
        mana.regen(EMPTY_AT_MS);
        mana.regen(EMPTY_AT_MS + MANA_REGEN_DELAY_ON_EMPTY_MS - 1);
        assert_eq!(mana.current, 0.0, "in the delay");
        mana.regen(EMPTY_AT_MS + MANA_REGEN_DELAY_ON_EMPTY_MS + 1_000);
        assert!(
            (mana.current - MANA_REGEN_PER_S).abs() < 1e-3,
            "one second after the delay: {}",
            mana.current
        );
        mana.add(-mana.current);
        mana.regen(EMPTY_AT_MS + 2 * MANA_REGEN_DELAY_ON_EMPTY_MS);
        mana.regen(EMPTY_AT_MS + 3 * MANA_REGEN_DELAY_ON_EMPTY_MS - 1);
        assert_eq!(mana.current, 0.0, "a new delay at each empty");
    }

    /// A world with mobs at `xs` (the test spawns' line) and player 1 at [`CASTER_X`] looking
    /// west at them, after a tick that wakes them.
    fn spell_fight(xs: &[f32]) -> (SimWorld, Entity) {
        let mut world = world_with_spawns(xs.iter().map(|x| test_spawn(*x)).collect());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, CASTER_X);
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").view = Some(LookDir {
            yaw: FACING_WEST,
            pitch: 0.0,
        });
        tick(&mut world, NOW);
        (world, entity)
    }

    /// A bolt of [`BOLT_SPEED_MPS`] that hurts enemies by the sword row, splashing `splash_m`.
    fn bolt(splash_m: Option<f32>) -> SpellRow {
        SpellRow {
            id: "Spell_Test_Bolt".to_owned(),
            shape: None,
            radius_m: splash_m,
            cast_distance_m: None,
            damage_row: Some(DAMAGE_ROW.to_owned()),
            projectile: Some(SpellProjectile {
                range_m: BOLT_RANGE_M,
                radius_m: BOLT_RADIUS_M,
                flight: Some(Flight {
                    base_speed_mps: BOLT_SPEED_MPS,
                    extra_speed_mps: 0.0,
                    time_for_max_speed_s: 0.0,
                    gravity_mps2: 0.0,
                    lifetime_s: BOLT_LIFETIME_S,
                }),
            }),
            ..spell()
        }
    }

    /// The mobs hit in `results`.
    fn hit_mobs(results: Vec<Result<AttackOutcome, AttackRefusal>>) -> Vec<u64> {
        let mut mobs: Vec<u64> = results
            .into_iter()
            .filter_map(|result| match result {
                Ok(AttackOutcome::Hit { target, .. }) => Some(target),
                _ => None,
            })
            .collect();
        mobs.sort_unstable();
        mobs
    }

    #[test]
    fn a_projectile_spell_flies_to_the_first_mob_on_its_line_and_splashes() {
        let near = MOB_X + SPLASH_GAP_M;
        let (mut world, caster) = spell_fight(&[MOB_X, near]);
        let fired = world.cast_ability_spell(caster, "Test", &bolt(None), CastKind::Plain, NOW);
        assert!(fired.is_empty(), "on its way: {fired:?}");
        // 10 m less the near mob's gap at 30 m/s.
        let flight_ms = BOLT_FLIGHT_MS;
        assert!(
            hit_mobs(world.player_swings_due(NOW + flight_ms / 2)).is_empty(),
            "still flying"
        );
        assert_eq!(
            hit_mobs(world.player_swings_due(NOW + flight_ms)),
            vec![mob_entity(1)],
            "the nearer mob only"
        );
        let splash = bolt(Some(SPLASH_M));
        world.cast_ability_spell(caster, "Test", &splash, CastKind::Plain, NOW + LATER_MS);
        assert_eq!(
            hit_mobs(world.player_swings_due(NOW + LATER_MS + flight_ms)),
            vec![mob_entity(0), mob_entity(1)],
            "the splash takes the one behind"
        );
    }

    /// Live 2026-12-08 16:45:31.66 (input 3370 of the caster, a light cast of the life staff,
    /// no aim point): the camera 2.52 m over the feet, 6.94 m behind and 0.49 m right looked
    /// 0.119 rad down at a mob 14.65 m ahead and 0.51 m right, on a floor of the level. The
    /// orb flies to the point under the crosshair and meets the mob. Before, it flew along the
    /// camera's angles from the middle of the body and met the floor 8.3 m ahead: nine casts
    /// at 0.090 to 0.119 rad hurt nothing.
    #[test]
    fn a_projectile_spell_flies_to_the_mob_under_the_crosshair() {
        const LIVE_PITCH: f32 = 0.119_281_71;
        const MOB_AHEAD_M: f32 = 14.654_81;
        const CAMERA_BEHIND_M: f32 = 6.940_81;
        const CAMERA_UP_M: f32 = 2.520_29;
        /// The camera's place right of the mob's line (live: 0.487 m right of the caster, the
        /// mob 0.505 m right).
        const CAMERA_RIGHT_OF_MOB_M: f32 = 0.487_09 - 0.505_11;
        /// `Spell_LifeStaff_Light_Projectile_Heal` (build 25810808).
        const ORB_RANGE_M: f32 = 50.0;
        const ORB_RADIUS_M: f32 = 0.15;
        const ORB_SPEED_MPS: f32 = 100.0;
        const ORB_EXTRA_SPEED_MPS: f32 = 25.0;
        const ORB_LIFETIME_S: f32 = 0.5;
        let (mut world, caster) = spell_fight(&[CASTER_X - MOB_AHEAD_M]);
        let feet = world
            .world
            .get::<super::super::Body>(caster)
            .expect("body")
            .motion
            .position();
        world.ground = Arc::new(super::super::projectile::tests::SolidFloor(feet.z));
        {
            let mut player = world.world.get_mut::<Player>(caster).expect("player");
            player.view = Some(LookDir {
                yaw: FACING_WEST,
                pitch: LIVE_PITCH,
            });
            // Facing west, right is north.
            player.camera = Some(Position {
                x: feet.x + CAMERA_BEHIND_M,
                y: feet.y + CAMERA_RIGHT_OF_MOB_M,
                z: feet.z + CAMERA_UP_M,
            });
        }
        let orb = SpellRow {
            id: "Spell_LifeStaff_Light_Projectile_Heal".to_owned(),
            target_types: Some("All".to_owned()),
            projectile: Some(SpellProjectile {
                range_m: ORB_RANGE_M,
                radius_m: ORB_RADIUS_M,
                flight: Some(Flight {
                    base_speed_mps: ORB_SPEED_MPS,
                    extra_speed_mps: ORB_EXTRA_SPEED_MPS,
                    time_for_max_speed_s: 0.0,
                    gravity_mps2: 0.0,
                    lifetime_s: ORB_LIFETIME_S,
                }),
            }),
            ..bolt(None)
        };
        let fired = world.cast_ability_spell(caster, "Test", &orb, CastKind::Plain, NOW);
        assert!(fired.is_empty(), "on its way: {fired:?}");
        assert_eq!(
            hit_mobs(world.player_swings_due(NOW + BOLT_FLIGHT_MS)),
            vec![mob_entity(0)],
            "the orb meets the mob under the crosshair"
        );
    }

    /// A projectile spell on enemies with status effects and no damage row puts its effects on
    /// the mob it meets and hurts it not.
    #[test]
    fn an_effect_spell_without_a_damage_row_puts_its_effects_on_the_mob() {
        let (mut world, caster) = spell_fight(&[MOB_X]);
        with_ground_effect(&mut world);
        let curse = SpellRow {
            damage_row: None,
            status_effects: vec![GROUND.to_owned()],
            ..bolt(None)
        };
        let fired = world.cast_ability_spell(caster, "Test", &curse, CastKind::Plain, NOW);
        assert!(fired.is_empty(), "on its way: {fired:?}");
        assert!(
            hit_mobs(world.player_swings_due(NOW + LATER_MS)).is_empty(),
            "no hit"
        );
        let held = world.mob_effects.get(&mob_entity(0)).expect("effects");
        assert!(holds_effect(held, &world.content.status_effects, GROUND));
    }

    /// Ice Storm on a mob: its effect `IceMagic_IceStorm_Damage` (`HealthModifierDamageBased`
    /// -0.17, a tick each 0.33 s; build 25810808) takes the share of the caster's damage base
    /// each tick. Before, live 2026-12-03: the mob's effect held no hit, so the storm's ticks
    /// took nothing and only its first hit hurt.
    #[test]
    fn a_lasting_area_s_damage_effect_hurts_the_mob_each_tick_by_the_casters_damage() {
        const STORM_DAMAGE: &str = "IceMagic_IceStorm_Damage";
        const SHARE: f64 = -0.17;
        const TICK_S: f64 = 0.33;
        const STORM_MS: i64 = 10_000;
        const ONE_SECOND_MS: u64 = 1_000;
        /// Ticks at 0, 0.33, 0.66 and 0.99 s: the effect has no delay before its first tick.
        const TICKS_IN_ONE_SECOND: u32 = 4;
        let (mut world, caster) = spell_fight(&[MOB_X]);
        Arc::make_mut(&mut world.content).status_effects =
            StatusEffectRules::build(StatusEffectSource {
                effects: vec![EffectSourceRow {
                    status_id: STORM_DAMAGE.to_owned(),
                    tick_s: Some(TICK_S),
                    hit_share: Some(SHARE),
                    ..EffectSourceRow::default()
                }],
                ..StatusEffectSource::default()
            });
        let storm = SpellRow {
            radius_m: Some(SPLASH_M),
            cast_distance_m: Some(CASTER_X - MOB_X),
            duration_ms: Some(STORM_MS),
            status_effects: vec![STORM_DAMAGE.to_owned()],
            ..spell()
        };
        world.cast_ability_spell(caster, "Test", &storm, CastKind::Raycast, NOW);
        world.tick_spell_areas(NOW);
        let mob = mob_entity(0);
        let health = |world: &SimWorld| world.mobs.get(mob).expect("mob").health.current();
        let before = health(&world);
        world.server_ms += ONE_SECOND_MS;
        world.tick_status_effects(NOW + ONE_SECOND_MS);
        // A tick of a few dozen points.
        let tick = (world.spell_damage_base(caster) * -SHARE).round() as u32;
        assert!(tick > 0, "the caster's damage base");
        assert_eq!(
            before - health(&world),
            tick * TICKS_IN_ONE_SECOND,
            "four ticks of {tick}"
        );
    }

    #[test]
    fn an_area_spell_hits_the_mobs_in_its_radius_ahead() {
        let (mut world, caster) = spell_fight(&[MOB_X, MOB_X - FAR_M]);
        let area = SpellRow {
            radius_m: Some(SPLASH_M),
            cast_distance_m: Some(CASTER_X - MOB_X),
            damage_row: Some(DAMAGE_ROW.to_owned()),
            ..spell()
        };
        let cast = world.cast_ability_spell(caster, "Test", &area, CastKind::Raycast, NOW);
        assert!(cast.is_empty(), "the area opens at the next pass");
        assert_eq!(
            hit_mobs(world.tick_spell_areas(NOW)),
            vec![mob_entity(0)],
            "not the far one"
        );
        assert!(
            hit_mobs(world.tick_spell_areas(NOW + TICK_MS)).is_empty(),
            "its row hits a mob once"
        );
    }

    /// The test world with the one status effect [`GROUND`] (30 s).
    fn with_ground_effect(world: &mut SimWorld) {
        Arc::make_mut(&mut world.content).status_effects =
            StatusEffectRules::build(StatusEffectSource {
                effects: vec![EffectSourceRow {
                    status_id: GROUND.to_owned(),
                    base_duration_s: Some(GROUND_EFFECT_S),
                    ..EffectSourceRow::default()
                }],
                ..StatusEffectSource::default()
            });
    }

    fn holds_ground(world: &mut SimWorld, number: u64) -> bool {
        let entity = world.player_by_number(number).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        holds_effect(
            &player.status_effects,
            &world.content.status_effects,
            GROUND,
        )
    }

    #[test]
    fn a_lasting_area_holds_its_effects_on_the_players_in_it_until_they_leave_or_it_ends() {
        let (mut world, caster) = spell_fight(&[]);
        with_ground_effect(&mut world);
        join(&mut world, 2, CASTER_X + 1.0);
        let ground = SpellRow {
            radius_m: Some(SPLASH_M),
            cast_distance_m: Some(0.0),
            duration_ms: Some(GROUND_MS),
            status_effects: vec![GROUND.to_owned()],
            target_types: Some("Friend".to_owned()),
            clear_on_exit: true,
            clear_on_end: true,
            ..spell()
        };
        world.cast_ability_spell(caster, "Test", &ground, CastKind::Raycast, NOW);
        world.tick_spell_areas(NOW);
        assert!(holds_ground(&mut world, 1) && holds_ground(&mut world, 2));
        let away = nw_bus::Point {
            x: CASTER_X + FAR_M,
            y: 10.0,
            z: 50.0,
        };
        world.teleport_player(2, away, NOW + TICK_MS);
        world.tick_spell_areas(NOW + TICK_MS);
        assert!(!holds_ground(&mut world, 2), "it left");
        assert!(holds_ground(&mut world, 1), "still in it");
        world.tick_spell_areas(NOW + GROUND_MS as u64);
        assert!(!holds_ground(&mut world, 1), "the area ended");
        assert!(world.spell_areas.is_empty());
    }

    /// A level with one wall across the caster's line west of it, at `wall_x`, over a floor at
    /// `floor_z`.
    struct WestWall {
        wall_x: f32,
        floor_z: f32,
    }

    impl nw_sim_core::Ground for WestWall {
        fn height_at(&self, _x: f32, _y: f32) -> Option<f32> {
            Some(self.floor_z)
        }

        fn first_solid(&self, from: Position, to: Position) -> Option<(Position, Option<u64>)> {
            let run = to.x - from.x;
            if run.abs() <= f32::EPSILON || (from.x - self.wall_x) * (to.x - self.wall_x) > 0.0 {
                return None;
            }
            let share = (self.wall_x - from.x) / run;
            let at = Position {
                x: self.wall_x,
                y: from.y + (to.y - from.y) * share,
                z: from.z + (to.z - from.z) * share,
            };
            Some((at, None))
        }
    }

    /// A heal bolt on friends puts its effects on the friend on its line, and not on one behind
    /// a wall: the bolt stops at the wall, as one at a mob does.
    #[test]
    fn a_heal_bolt_reaches_a_friend_in_the_open_and_not_one_behind_a_wall() {
        const FRIEND_AHEAD_M: f32 = 8.0;
        const WALL_AHEAD_M: f32 = 4.0;
        let heal = SpellRow {
            damage_row: None,
            status_effects: vec![GROUND.to_owned()],
            target_types: Some("Friend".to_owned()),
            ..bolt(None)
        };
        for (walled, heals) in [(false, true), (true, false)] {
            let (mut world, caster) = spell_fight(&[]);
            with_ground_effect(&mut world);
            join(&mut world, 2, CASTER_X - FRIEND_AHEAD_M);
            if walled {
                let floor_z = world
                    .world
                    .get::<super::super::Body>(caster)
                    .expect("body")
                    .motion
                    .position()
                    .z;
                world.ground = Arc::new(WestWall {
                    wall_x: CASTER_X - WALL_AHEAD_M,
                    floor_z,
                });
            }
            world.cast_ability_spell(caster, "Test", &heal, CastKind::Plain, NOW);
            world.tick_abilities(NOW + LATER_MS);
            assert_eq!(holds_ground(&mut world, 2), heals, "walled: {walled}");
        }
    }

    #[test]
    fn lifestaff_lights_embrace_self_cast_and_solo_cast_land_on_caster() {
        // Live 2026-12-05 (`live-20261205a` 01:00:26 UTC): `Spell_LifeStaff_LightsEmbrace`
        // (`radius_m = 0.5`, `cast_distance_m = 25.0`, `target_types = "Friend"`) landed 1.08 m
        // ahead on the ground and missed the solo caster, and `*_SelfCast` spells also carry
        // `cast_distance_m = 25.0`. Both must place the heal area on `caster.from` when solo.
        let (mut world, caster) = spell_fight(&[]);
        with_ground_effect(&mut world);
        let lights_embrace = SpellRow {
            id: "Spell_LifeStaff_LightsEmbrace".to_owned(),
            radius_m: Some(0.5),
            cast_distance_m: Some(25.0),
            duration_ms: Some(500),
            status_effects: vec![GROUND.to_owned()],
            target_types: Some("Friend".to_owned()),
            ..spell()
        };
        world.cast_ability_spell(
            caster,
            "Ability_Life_Staff_LightsEmbrace",
            &lights_embrace,
            CastKind::Raycast,
            NOW,
        );
        world.tick_spell_areas(NOW);
        assert!(
            holds_ground(&mut world, 1),
            "solo Light's Embrace must heal the caster"
        );

        let (mut self_world, self_caster) = spell_fight(&[]);
        with_ground_effect(&mut self_world);
        join(&mut self_world, 2, CASTER_X - 10.0);
        let self_embrace = SpellRow {
            id: "Spell_LifeStaff_LightsEmbrace_Self".to_owned(),
            ..lights_embrace
        };
        self_world.cast_ability_spell(
            self_caster,
            "Ability_Life_Staff_LightsEmbrace_SelfCast",
            &self_embrace,
            CastKind::Plain,
            NOW,
        );
        self_world.tick_spell_areas(NOW);
        assert!(
            holds_ground(&mut self_world, 1),
            "explicit SelfCast must heal the caster even when another friend is ahead"
        );
        assert!(
            !holds_ground(&mut self_world, 2),
            "explicit SelfCast must not jump to the far friend"
        );
    }

    /// A mob's spell area hits each player in it once by its row of the mob's damage table,
    /// and its self buff holds on the mob that cast it.
    #[test]
    fn a_mob_spell_area_hits_the_players_in_it_once_and_its_self_buff_holds_on_the_mob() {
        use crate::mob_ai::test_support::{TEST_MOB_ROW, TEST_MOB_TABLE};
        let (mut world, _) = spell_fight(&[MOB_X]);
        with_ground_effect(&mut world);
        join(&mut world, 2, MOB_X + 1.0);
        let mob = mob_entity(0);
        let at = world.mobs.get(mob).expect("mob").position;
        let blast = SpellRow {
            radius_m: Some(SPLASH_M),
            damage_row: Some(TEST_MOB_ROW.to_owned()),
            ..spell()
        };
        let area = |spell: &SpellRow| {
            SpellArea::of_mob(
                mob,
                Some(TEST_MOB_TABLE.to_owned()),
                spell,
                (at, 0.0),
                NOW,
                1.0,
            )
        };
        world.open_spell_area(area(&blast));
        assert!(world.tick_spell_areas(NOW).is_empty(), "no player attack");
        let hits = world.take_spell_area_mob_hits();
        assert!(
            matches!(hits.as_slice(), [AttackOutcome::Hit { target: 2, .. }]),
            "the near player only: {hits:?}"
        );
        world.tick_spell_areas(NOW + TICK_MS);
        assert!(world.take_spell_area_mob_hits().is_empty(), "once");
        let buff = SpellRow {
            status_effects: vec![GROUND.to_owned()],
            target_types: Some(SELF_TARGET.to_owned()),
            ..spell()
        };
        world.open_spell_area(area(&buff));
        world.tick_spell_areas(NOW + TICK_MS);
        let held = world.mob_effects.get(&mob).expect("effects");
        assert!(holds_effect(held, &world.content.status_effects, GROUND));
        assert!(!holds_ground(&mut world, 2), "not on the player");
    }

    /// Before, a spell's effects came without a heal base, so the life staff's heals
    /// (`HealthModifierDamageBased`) changed no health.
    #[test]
    fn the_heal_base_of_a_spell_is_the_casters_weapon_damage() {
        let (world, caster) = spell_fight(&[]);
        assert!((world.spell_heal_base(caster) - TEST_SWORD_DAMAGE).abs() < f64::EPSILON);
    }

    /// The healer and the healed of [`healed_in_a_second`].
    const HEALER: u64 = 1;
    /// `Status_Ability_Lifestaff_SacredGround`: `HealthModifierDamageBased` 0.16, `TickRate` 1,
    /// `UseHealScalingValue`.
    const SACRED_GROUND: &str = "Status_Ability_Lifestaff_SacredGround";
    const SACRED_GROUND_SHARE: f64 = 0.16;
    /// `Celestial_Heal_Self`: a heal without `UseHealScalingValue` (share 0.24).
    const PLAIN_HEAL: &str = "Celestial_Heal_Self";
    const PLAIN_HEAL_SHARE: f64 = 0.24;
    /// `Status_Ability_Lifestaff_SacredGround_Upgrade2`: `NonConsumableHealMod` 0.5.
    const UPGRADE_2: &str = "Status_Ability_Lifestaff_SacredGround_Upgrade2";
    /// `LifeStaff_IncreasedHealing_Passive`: `NonConsumableHealMod` 0.1.
    const STAFF_PASSIVE: &str = "LifeStaff_IncreasedHealing_Passive";
    /// `ATB_Foc_Bonus_250_1_Effect`: `HealScalingValueMultiplier` 0.01, `StackMax` 15; retail
    /// held 3 stacks from 717.507 s.
    const FOCUS_250_BONUS: &str = "ATB_Foc_Bonus_250_1_Effect";
    const FOCUS_250_STACKS: usize = 3;
    /// `Status_StatSwap_OutgoingHealing`: `HealScalingValueMultiplier` 0.01; the perk's
    /// `ScalingPerGearScore` `0,600:0.008,726:0.00` gives potency 1.2 at gear score 625.
    const OUTGOING_HEALING: &str = "Status_StatSwap_OutgoingHealing";
    const OUTGOING_HEALING_POTENCY: f64 = 1.2;
    /// `LifeStaffT5`: `BaseDamage`.
    const LIFE_STAFF_DAMAGE: f64 = 55.0;
    /// The gear score of retail's `2hStaffLife_ConquerorsMercyT5_V2` (`general-other-01`, the
    /// own paperdoll at 1792964398337).
    const RETAIL_STAFF_GEAR_SCORE: u32 = 625;
    /// `javelindata_attributefocus`: `ScalingValue` at Focus 5 and 250.
    const FOCUS_HEAL_AT_5: f64 = 0.0;
    const FOCUS_HEAL_AT_250: f64 = 5.619;
    const BASE_ATTRIBUTE: i64 = 5;
    const MAX_ATTRIBUTE: i64 = 500;
    /// The experience between two levels of the test progression.
    const LEVEL_STEP: u32 = 10;
    const LEVELS: u32 = 65;
    /// The health the player starts the heal with: two ticks fit below its max.
    const LEFT_HEALTH: u32 = 1;
    /// The heal's ticks run one a second (`TickRate` 1).
    const HEAL_TICK_MS: u64 = 1_000;
    const HEAL_TICK_S: f64 = 1.0;
    /// The server time of the cast.
    const HEAL_START_MS: u64 = 1_000;
    /// `NonConsumableHealMod` of [`UPGRADE_2`] and of [`STAFF_PASSIVE`].
    const UPGRADE_2_HEAL_MOD: f64 = 0.5;
    const STAFF_PASSIVE_HEAL_MOD: f64 = 0.1;
    /// `HealScalingValueMultiplier` of [`FOCUS_250_BONUS`] and of [`OUTGOING_HEALING`].
    const OUTGOING_HEAL_MOD: f64 = 0.01;
    /// `StackMax` of [`FOCUS_250_BONUS`].
    const FOCUS_250_STACK_MAX: i64 = 15;
    /// The Focus values of the `ScalingValue` rows.
    const BASE_FOCUS: u32 = 5;
    const RETAIL_FOCUS: u32 = 250;
    /// The VM player of 2026-11-26 01:46: level 22, its staff at gear score 800 (heal base
    /// 209.497 in the sim log).
    const VM_LEVEL: u32 = 22;
    const VM_STAFF_GEAR_SCORE: u32 = 800;

    /// The health player [`HEALER`] at `level` with `focus` Focus gets in one second from the
    /// spell `effect` it cast on itself with the heal base `heal_base`, while it holds `held`
    /// (id, potency, applications).
    fn healed_in_a_second(
        level: u32,
        focus: u32,
        heal_base: f64,
        effect: &str,
        held: &[(&str, f64, usize)],
    ) -> u32 {
        use nw_content::attribute_damage::AttributeDamage;
        use nw_content::character_points::{ATTRIBUTE_NAMES, CharacterPoints, PointRow};
        use nw_content::progression::Progression;

        use crate::world::Vitals;
        use crate::world::tests::world;

        let row = |id: &str| EffectSourceRow {
            status_id: id.to_owned(),
            ..EffectSourceRow::default()
        };
        let heal = |id: &str, share: f64, scales_with_healer: bool| EffectSourceRow {
            base_duration_s: Some(GROUND_EFFECT_S),
            tick_s: Some(HEAL_TICK_S),
            hit_share: Some(share),
            scales_with_healer,
            ..row(id)
        };
        let mut world = world();
        {
            let content = Arc::make_mut(&mut world.content);
            content.status_effects = StatusEffectRules::build(StatusEffectSource {
                effects: vec![
                    heal(SACRED_GROUND, SACRED_GROUND_SHARE, true),
                    heal(PLAIN_HEAL, PLAIN_HEAL_SHARE, false),
                    EffectSourceRow {
                        non_consumable_heal_mod: Some(UPGRADE_2_HEAL_MOD),
                        ..row(UPGRADE_2)
                    },
                    EffectSourceRow {
                        non_consumable_heal_mod: Some(STAFF_PASSIVE_HEAL_MOD),
                        ..row(STAFF_PASSIVE)
                    },
                    EffectSourceRow {
                        outgoing_heal_mod: Some(OUTGOING_HEAL_MOD),
                        stack_max: Some(FOCUS_250_STACK_MAX),
                        ..row(FOCUS_250_BONUS)
                    },
                    EffectSourceRow {
                        outgoing_heal_mod: Some(OUTGOING_HEAL_MOD),
                        ..row(OUTGOING_HEALING)
                    },
                ],
                ..StatusEffectSource::default()
            });
            let focus = usize::try_from(FOCUS).expect("index");
            content.attribute_damage = AttributeDamage::new([]).with_heal_values([
                (focus, BASE_FOCUS, FOCUS_HEAL_AT_5),
                (focus, RETAIL_FOCUS, FOCUS_HEAL_AT_250),
            ]);
            content.progression = Progression::build(
                (0..LEVELS).map(|level| (i64::from(level), i64::from(level * LEVEL_STEP))),
                [],
                [],
            );
            content.progression.points = CharacterPoints::build(
                Vec::new(),
                ATTRIBUTE_NAMES
                    .iter()
                    .flat_map(|name| [(*name, BASE_ATTRIBUTE), (*name, MAX_ATTRIBUTE)])
                    .collect::<Vec<_>>(),
                [],
                [],
                [],
                std::iter::empty::<PointRow<'_>>(),
            );
        }
        join(&mut world, HEALER, 0.0);
        let entity = world.player_by_number(HEALER).expect("player");
        let base = u32::try_from(BASE_ATTRIBUTE).expect("base");
        {
            let rules = Arc::clone(&world.content);
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            player.experience = (level - 1) * LEVEL_STEP;
            player.attributes = Attributes::of(&[(FOCUS, focus - base)], 0);
            for (id, potency, applications) in held {
                for _ in 0..*applications {
                    assert!(player.status_effects.add_by_id(
                        &rules.status_effects,
                        id,
                        *potency,
                        HEALER,
                        HEAL_START_MS
                    ));
                }
            }
        }
        let start = {
            let mut vitals = world.world.get_mut::<Vitals>(entity).expect("vitals");
            let hurt = vitals.health.max() - LEFT_HEALTH;
            vitals.health.take(hurt);
            vitals.health.current()
        };
        world.server_ms = HEAL_START_MS;
        world.spell_effects_on_player(entity, &[effect.to_owned()], (HEALER, heal_base), false);
        let health = |world: &mut SimWorld, at_ms: u64| {
            world.server_ms = at_ms;
            world.tick_status_effects(NOW);
            world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .health
                .current()
        };
        let first = health(&mut world, HEAL_START_MS);
        assert!(first > start, "the first tick heals at once");
        health(&mut world, HEAL_START_MS + HEAL_TICK_MS) - first
    }

    /// Retail `general-other-01` from 727.537 s: the own player (level 65, Focus 250, the
    /// gear score 625 life staff, Sacred Ground's `Upgrade2` and the staff passive held, 3
    /// stacks of the Focus 250 bonus and the staff's outgoing healing perk) healed 356.69 a
    /// second in its own Sacred Ground (727.203 to 728.172 s and 729.205 to 730.188 s). The rule
    /// gives 354.0, 0.75 % short (Unknown: the rest); before, the heal took the weapon damage
    /// alone and gave 33.5 a second to a level 22 player.
    #[test]
    fn a_heal_that_scales_with_its_healer_takes_its_level_focus_and_heal_mods() {
        /// Retail's heal a second.
        const RETAIL_HEAL: f64 = 356.69;
        /// What the rule gives for it, and how far from retail the test lets it be.
        const RULE_HEAL: u32 = 354;
        const RETAIL_GAP: f64 = 0.01;
        let staff = LIFE_STAFF_DAMAGE * weapon_damage_scale(RETAIL_STAFF_GEAR_SCORE);
        let retail = healed_in_a_second(
            LEVELS,
            RETAIL_FOCUS,
            staff,
            SACRED_GROUND,
            &[
                (UPGRADE_2, OWN_EFFECT_POTENCY, 1),
                (STAFF_PASSIVE, OWN_EFFECT_POTENCY, 1),
                (FOCUS_250_BONUS, OWN_EFFECT_POTENCY, FOCUS_250_STACKS),
                (OUTGOING_HEALING, OUTGOING_HEALING_POTENCY, 1),
            ],
        );
        assert!(retail.abs_diff(RULE_HEAL) <= 1, "{retail}");
        assert!((f64::from(retail) / RETAIL_HEAL - 1.0).abs() < RETAIL_GAP);
        // The VM player at Focus 5: 0.16 x 209.5 x 1.525.
        const LEVEL_22_HEAL: u32 = 51;
        let staff_800 = LIFE_STAFF_DAMAGE * weapon_damage_scale(VM_STAFF_GEAR_SCORE);
        assert_eq!(
            healed_in_a_second(VM_LEVEL, BASE_FOCUS, staff_800, SACRED_GROUND, &[]),
            LEVEL_22_HEAL
        );
        // A heal without `UseHealScalingValue` keeps the plain base: 0.24 x 209.5.
        const PLAIN_HEAL_AMOUNT: u32 = 50;
        assert_eq!(
            healed_in_a_second(VM_LEVEL, BASE_FOCUS, staff_800, PLAIN_HEAL, &[]),
            PLAIN_HEAL_AMOUNT
        );
    }

    /// `general-other-01` at 79.810 s: no aim point, the camera 4.70 m over the floor, the
    /// look 0.6977 down; retail's Sacred Ground opened 0.15 m from where that look meets the
    /// floor. At 663.957 s the input carried the aim point, 0.11 m from the spell.
    #[test]
    fn an_area_spell_opens_at_the_aim_point_or_where_the_look_meets_the_floor() {
        const REACH_M: f32 = 25.0;
        const CAMERA_HEIGHT_M: f32 = 4.70;
        const PITCH: f32 = 0.697_677_43;
        let (world, entity) = spell_fight(&[]);
        let caster = world.caster(entity).expect("caster");
        let from = caster.from;
        let looking = Caster {
            view: Some(LookDir {
                yaw: 0.0,
                pitch: PITCH,
            }),
            camera: Some(Position {
                z: from.z + CAMERA_HEIGHT_M,
                ..from
            }),
            aim: None,
            ..world.caster(entity).expect("caster")
        };
        let floor = aimed_point(&*world.ground, &looking, REACH_M, NOW);
        let along_m = CAMERA_HEIGHT_M / PITCH.tan();
        assert!((floor.y - (from.y + along_m)).abs() < 0.01 && (floor.x - from.x).abs() < 0.01);
        assert!((floor.z - from.z).abs() < f32::EPSILON);
        let aim = Position {
            x: from.x + 3.0,
            y: from.y + 4.0,
            z: from.z,
        };
        let aiming = Caster {
            aim: Some((aim, NOW)),
            ..world.caster(entity).expect("caster")
        };
        assert_eq!(
            aimed_point(&*world.ground, &aiming, REACH_M, NOW + AIM_POINT_MS),
            aim
        );
        let stale = aimed_point(&*world.ground, &aiming, REACH_M, NOW + AIM_POINT_MS + 1);
        assert_ne!(stale, aim, "an old aim point is not the cast's");
        let far = Caster {
            aim: Some((
                Position {
                    x: from.x + 2.0 * REACH_M,
                    ..from
                },
                NOW,
            )),
            ..world.caster(entity).expect("caster")
        };
        let clamped = aimed_point(&*world.ground, &far, REACH_M, NOW);
        assert!((clamped.horizontal_distance(from) - REACH_M).abs() < 0.01);
    }

    /// Ground that rises northward from the caster: `RISE` metres per metre.
    struct Slope {
        base_m: f32,
        from_y: f32,
    }

    /// The slope's rise per metre north.
    const RISE: f32 = 0.25;

    impl Ground for Slope {
        fn height_at(&self, _x: f32, y: f32) -> Option<f32> {
            Some(self.base_m + (y - self.from_y).max(0.0) * RISE)
        }
    }

    /// A look down a slope that rises ahead meets the slope, nearer than a flat floor at the
    /// caster's height would be (Rain of Arrows sends no aim point: the look on the level's real
    /// ground places it, [`look_meets_level`]). Live 2026-11-21: the server placed every rain on
    /// a flat floor at its caster's height.
    #[test]
    fn a_spell_without_an_aim_point_opens_where_the_look_meets_a_rising_ground() {
        const REACH_M: f32 = 50.0;
        const CAMERA_HEIGHT_M: f32 = 5.0;
        const PITCH: f32 = 0.3;
        /// The terrain walk finds the entry within its halvings.
        const NEAR_M: f32 = 0.01;
        let (world, entity) = spell_fight(&[]);
        let caster = world.caster(entity).expect("caster");
        let from = caster.from;
        let looking = Caster {
            view: Some(LookDir {
                yaw: 0.0,
                pitch: PITCH,
            }),
            camera: Some(Position {
                z: from.z + CAMERA_HEIGHT_M,
                ..from
            }),
            aim: None,
            ..caster
        };
        let slope = Slope {
            base_m: from.z,
            from_y: from.y,
        };
        let at = aimed_point(&slope, &looking, REACH_M, NOW);
        // The look falls `sin` per metre while the slope rises `RISE * cos`: they meet at `t`.
        let along_m = CAMERA_HEIGHT_M / (PITCH.sin() + RISE * PITCH.cos());
        let expected_y = from.y + along_m * PITCH.cos();
        assert!(
            (at.y - expected_y).abs() < NEAR_M && (at.x - from.x).abs() < NEAR_M,
            "on the slope: {at:?}, expected y {expected_y}"
        );
        let flat_y = from.y + CAMERA_HEIGHT_M / PITCH.tan();
        assert!(at.y < flat_y, "nearer than the flat floor at {flat_y}");
        assert!(
            (at.z - slope.height_at(at.x, at.y).expect("height")).abs() < NEAR_M,
            "on the ground's height"
        );
    }

    /// The retail Rain of Arrows of the `Hive_firestaff_and_bow_skill_tree` ledger at
    /// 230.128 s (`spellplace`, 2026-11-21): the camera at (4345.212, 6451.484, 133.646), the
    /// look yaw -0.9535 and pitch 0.6935, no aim point; the rain opened at (4350.21, 6455.00).
    /// The look on the real ground of the open world, its terrain and its solids, gives that
    /// place.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_retail_rain_of_arrows_opens_where_the_look_meets_the_real_ground() {
        const OPEN_WORLD_LEVEL: &str = "newworld_vitaeeterna";
        const REACH_M: f32 = 50.0;
        const CASTER: Position = Position {
            x: 4347.75,
            y: 6453.90,
            z: 128.422_74,
        };
        const CAMERA: Position = Position {
            x: 4345.212,
            y: 6451.484,
            z: 133.646_15,
        };
        const LOOK: LookDir = LookDir {
            yaw: -0.953_475_8,
            pitch: 0.693_490_1,
        };
        const RETAIL_RAIN: [f32; 2] = [4350.21, 6455.00];
        /// Within this of retail's place: the look and the camera of the input came 33 ms
        /// before the spell, and the look on the floor gave retail's places to 0.08 to 0.27 m in
        /// `general-other-01` (live 2026-11-21 study: 0.23 m here; on the terrain alone, under
        /// the structure the caster stood on, 2.06 m).
        const NEAR_M: f32 = 0.3;
        // The live sim's ground (`run::load_level`): the terrain and the level's solids. The
        // caster stood 1.6 m over the terrain, on a structure, and the rain opened on it.
        let (level, _) = nw_sim_core::test_support::installed_player_ground(OPEN_WORLD_LEVEL);
        let (world, entity) = spell_fight(&[]);
        let caster = Caster {
            from: CASTER,
            view: Some(LOOK),
            camera: Some(CAMERA),
            aim: None,
            ..world.caster(entity).expect("caster")
        };
        let at = aimed_point(&level, &caster, REACH_M, NOW);
        let off_m = (at.x - RETAIL_RAIN[0]).hypot(at.y - RETAIL_RAIN[1]);
        assert!(off_m < NEAR_M, "{off_m} m from retail's rain: {at:?}");
    }

    /// Retail spawns a projectile entity per shot (projectile study 2026-11-11): a card of the
    /// slice and its projectile state, the time anchor two ticks later, the hit on the state,
    /// and the entity gone its stuck lifetime and one second after the hit.
    #[test]
    fn a_shot_spawns_its_projectile_entity_and_shows_its_hit() {
        const SHOTS: &str = r#"{"source": "test", "shots": [
            {"damage_row": "BowAttack_Hipshot", "row_index": 178,
             "asset": "62020140260a501ba88c5f0f781b76e4", "component": 1,
             "position_component": null, "ranged_attack": 250, "weapon_effect": true,
             "base_speed_mps": 100.0, "flying_lifetime_s": 10.0, "stuck_lifetime_s": 8.0,
             "seen": 1}]}"#;
        const ROW: &str = "BowAttack_Hipshot";
        const NEAR_M: f32 = 1.0;
        const ANCHOR_MS: u64 = 66;
        const FLIGHT_MS: u64 = 300;
        const STUCK_MS: u64 = 8_000;
        const AFTER_END_MS: u64 = 1_000;
        const MOB_NUMBER: u64 = 7;
        let (mut world, caster) = spell_fight(&[]);
        Arc::make_mut(&mut world.content).shot_entities =
            nw_content::shot_entities::ShotEntities::parse(SHOTS).expect("shots");
        let from = world.caster(caster).expect("caster").from;
        let north = AimLine {
            yaw: 0.0,
            pitch: 0.0,
        };
        assert_eq!(
            world.spawn_shot_entity(caster, "No_Such_Row", (from, north), NOW),
            None,
            "a row without an entity"
        );
        let number = world
            .spawn_shot_entity(caster, ROW, (from, north), NOW)
            .expect("the arrow");
        assert_eq!(
            world
                .stations
                .numbers_near(from, NEAR_M)
                .collect::<Vec<_>>(),
            [number]
        );
        let state = |world: &SimWorld| {
            let slot = crate::world::slots::Slot {
                interest: 1,
                new: true,
            };
            let group = world.stations.group(number, slot).expect("its card");
            assert!(matches!(
                group.members[0].state,
                MemberState::GdeMetadata(_)
            ));
            group
                .members
                .iter()
                .find_map(|member| match member.state {
                    MemberState::Projectile(state) => Some((member.component, state)),
                    _ => None,
                })
                .expect("its projectile state")
        };
        let (component, card) = state(&world);
        assert_eq!(component, 1, "the slice's component");
        assert_eq!(
            (card.ranged_attack, card.damage_row),
            (Some(250), Some(178))
        );
        let velocity = card.velocity.expect("velocity");
        assert!(velocity[0].abs() < 0.01 && (velocity[1] - 100.0).abs() < 0.01);
        assert!(card.owner.is_some() && card.weapon_effect.is_some());
        assert_eq!(card.time_anchor_us, None, "the anchor comes later");
        let known = crate::world::slots::Slot {
            interest: 1,
            new: false,
        };
        assert_eq!(world.stations.group(number, known), None, "no change yet");
        world.tick_shot_entities(NOW + ANCHOR_MS);
        assert!(state(&world).1.time_anchor_us.is_some());
        let change = world.stations.group(number, known).expect("the anchor");
        assert_eq!(change.members.len(), 1, "the changed state alone");
        world.shot_entity_hit(number, MOB_NUMBER, from, NOW + FLIGHT_MS);
        let hit = state(&world).1;
        assert!(hit.collided_with.is_some() && hit.flags.is_some());
        world.tick_shot_entities(NOW + FLIGHT_MS + STUCK_MS + AFTER_END_MS - 1);
        assert_eq!(world.stations.numbers_near(from, NEAR_M).count(), 1);
        world.tick_shot_entities(NOW + FLIGHT_MS + STUCK_MS + AFTER_END_MS);
        assert_eq!(
            world.stations.numbers_near(from, NEAR_M).count(),
            0,
            "gone after its stuck lifetime"
        );
    }

    /// Retail spawns a spell entity per cast (Sacred Ground's circle: slice
    /// `spell_aoe_heal_foe`, 8,253 cards). Before, the server spawned none and the spell did
    /// not show (live 2026-11-10).
    #[test]
    fn an_area_spell_with_a_slice_spawns_its_entity_until_it_ends() {
        const SLICES: &str = r#"{"spells": [{
            "spell": 2055668591,
            "asset": "094588f7778354589543449b79e2a386",
            "spell_component": 1,
            "ownership_component": 2,
            "position_component": null,
            "members": ["0483310103420000"],
            "unfilled": [],
            "cards": 1
        }]}"#;
        const NEAR_M: f32 = 1.0;
        let (mut world, caster) = spell_fight(&[]);
        let ground = SpellRow {
            cast_distance_m: Some(0.0),
            duration_ms: Some(GROUND_MS),
            target_types: Some("Friend".to_owned()),
            ..spell()
        };
        assert_eq!(
            lowercase_crc32(&ground.id),
            2_055_668_591,
            "the table's spell"
        );
        Arc::make_mut(&mut world.content).spell_slices =
            nw_content::spell_slices::SpellSlices::parse(SLICES).expect("slices");
        let at = world.caster(caster).expect("caster").from;
        world.cast_ability_spell(caster, "Test", &ground, CastKind::Raycast, NOW);
        assert_eq!(
            world.stations.numbers_near(at, NEAR_M).count(),
            0,
            "not open yet"
        );
        world.tick_spell_areas(NOW);
        let numbers: Vec<u64> = world.stations.numbers_near(at, NEAR_M).collect();
        assert_eq!(numbers.len(), 1, "its entity");
        assert_eq!(world.spell_entities, [(numbers[0], NOW + GROUND_MS as u64)]);
        world.tick_spell_areas(NOW + TICK_MS);
        assert_eq!(
            world.stations.numbers_near(at, NEAR_M).count(),
            1,
            "one per area"
        );
        world.tick_spell_areas(NOW + GROUND_MS as u64);
        assert_eq!(
            world.stations.numbers_near(at, NEAR_M).count(),
            0,
            "gone with the area"
        );
        // A spell without a slice spawns nothing.
        let other = SpellRow {
            id: "Spell_Test_No_Slice".to_owned(),
            ..ground
        };
        world.cast_ability_spell(caster, "Test", &other, CastKind::Raycast, NOW);
        world.tick_spell_areas(NOW);
        assert!(world.spell_entities.is_empty());
    }

    /// A Sacred Ground entity (slice `spell_aoe_heal_foe`, `AbilityInstanceType` 3, limit 1 in
    /// the player slice) fills child 15 of the caster's state 2267 with its raw id while it is
    /// in the world (retail `20260927-223955-324` 234.425 to 246.422 s); a second one puts the
    /// first out.
    #[test]
    fn a_typed_spell_entity_is_tracked_as_an_ability_instance_of_its_caster() {
        use nw_messages::ability_instances::{AbilityInstance, AbilityInstanceTrackingState};
        const SLICES: &str = r#"{"spells": [{
            "spell": 2055668591,
            "asset": "094588f7778354589543449b79e2a386",
            "spell_component": 1,
            "ownership_component": 2,
            "position_component": null,
            "members": ["0483310103420000"],
            "unfilled": [],
            "cards": 1
        }]}"#;
        const INSTANCES: &str = r#"{"limits": {"3": 1}, "slices": {
            "094588f7778354589543449b79e2a386": {
                "path": "slices/items/weapons/spell_aoe_heal_foe.dynamicslice",
                "instance_type": 3
            }}}"#;
        const SACRED_GROUND_CHILD: u8 = 15;
        let (mut world, caster) = spell_fight(&[]);
        let ground = SpellRow {
            cast_distance_m: Some(0.0),
            duration_ms: Some(GROUND_MS),
            target_types: Some("Friend".to_owned()),
            ..spell()
        };
        let content = Arc::make_mut(&mut world.content);
        content.spell_slices =
            nw_content::spell_slices::SpellSlices::parse(SLICES).expect("slices");
        content.ability_instances = serde_json::from_str(INSTANCES).expect("instances");
        let sent = |world: &mut SimWorld| {
            let member = world
                .world
                .get_mut::<Player>(caster)
                .expect("caster")
                .abilities
                .instances
                .take_member(false)?;
            let MemberState::Recorded { body, .. } = member.state else {
                panic!("a recorded body");
            };
            let mut reader = nw_messages::wire::Reader::new(&body);
            AbilityInstanceTrackingState::read(&mut reader).ok()
        };
        // The raw id on the card of the spell entity of slot key `number`, while it is placed.
        let card_ref = |world: &SimWorld, number: u64| {
            world.stations.members(number)?.iter().find_map(|member| {
                match (&member.state, member.component) {
                    (MemberState::GdeMetadata(card), super::super::crafting::CARD_COMPONENT) => {
                        card.gde_ref
                    }
                    _ => None,
                }
            })
        };
        world.cast_ability_spell(caster, "Test", &ground, CastKind::Raycast, NOW);
        world.tick_spell_areas(NOW);
        let first = world.spell_entities[0].0;
        let made = sent(&mut world).expect("made");
        let [(child, slot)] = made.slots[..] else {
            panic!("one slot: {made:?}");
        };
        assert_eq!(child, SACRED_GROUND_CHILD);
        assert_eq!(card_ref(&world, first), Some(slot.raw_id));
        assert_eq!(
            slot,
            AbilityInstance::of_entity(slot.created_ns, slot.raw_id)
        );
        world.cast_ability_spell(caster, "Test", &ground, CastKind::Raycast, NOW + TICK_MS);
        world.tick_spell_areas(NOW + TICK_MS);
        let second = sent(&mut world).expect("the second");
        assert_eq!(second.slots[0].0, SACRED_GROUND_CHILD);
        assert_ne!(second.slots[0].1.raw_id, slot.raw_id, "the second entity");
        assert_eq!(card_ref(&world, first), None, "the first went");
        assert_eq!(world.spell_entities.len(), 1);
        world.tick_spell_areas(NOW + TICK_MS + GROUND_MS as u64);
        let gone = sent(&mut world).expect("emptied");
        assert_eq!(gone.slots, [(SACRED_GROUND_CHILD, AbilityInstance::EMPTY)]);
    }

    /// The upgraded Flail Slam's slice numbers its components its own way (retail, 59 of 59
    /// groups of the survey: position 2, spell state 4, delayed events 5 to 10). The spell
    /// state on component 1 crashed the client (live 2026-11-10 and 2026-11-11).
    #[test]
    fn a_spell_entity_sends_each_state_on_its_slice_s_component() {
        const SLICES: &str = r#"{"spells": [{
            "spell": 2055668591,
            "asset": "3e1b0819440a5b919418bd82cf136b90",
            "spell_component": 4,
            "ownership_component": null,
            "position_component": 2,
            "members": ["0583310103450000"],
            "unfilled": [],
            "cards": 1
        }]}"#;
        const NEAR_M: f32 = 1.0;
        const INTEREST: u16 = 5;
        let (mut world, caster) = spell_fight(&[]);
        let slam = SpellRow {
            cast_distance_m: Some(0.0),
            ..spell()
        };
        Arc::make_mut(&mut world.content).spell_slices =
            nw_content::spell_slices::SpellSlices::parse(SLICES).expect("slices");
        let at = world.caster(caster).expect("caster").from;
        world.cast_ability_spell(caster, "Test", &slam, CastKind::Plain, NOW);
        world.tick_spell_areas(NOW);
        let number = world
            .stations
            .numbers_near(at, NEAR_M)
            .next()
            .expect("its entity");
        let slot = super::super::slots::Slot {
            interest: INTEREST,
            new: true,
        };
        let group = world.stations.group(number, slot).expect("group");
        let component_of = |wanted: fn(&MemberState) -> bool| {
            group
                .members
                .iter()
                .find(|member| wanted(&member.state))
                .map(|member| member.component)
        };
        assert_eq!(
            component_of(|state| matches!(state, MemberState::Spell(_))),
            Some(4)
        );
        assert_eq!(
            component_of(|state| matches!(state, MemberState::Ownership(_))),
            None
        );
        let position = group
            .members
            .iter()
            .find_map(|member| match &member.state {
                MemberState::Position(position) => Some((member.component, *position)),
                _ => None,
            })
            .expect("its position");
        let spell_state = group
            .members
            .iter()
            .find_map(|member| match &member.state {
                MemberState::Spell(state) => Some(*state),
                _ => None,
            })
            .expect("its spell state");
        assert_eq!(position.0, 2);
        assert_eq!(position.1.position, spell_state.start, "the spell's start");
        assert_eq!(position.1.rotation, spell_state.start_rotation);
    }

    /// A slice with a state the captures give no bytes for (a vitals state) spawns no entity.
    #[test]
    fn a_slice_with_an_unfilled_state_spawns_no_entity() {
        const SLICES: &str = r#"{"spells": [{
            "spell": 2055668591,
            "asset": "212b61e7576556b1b5604f5aaaccbb54",
            "spell_component": 3,
            "ownership_component": 4,
            "position_component": null,
            "members": [],
            "unfilled": ["1:15"],
            "cards": 1
        }]}"#;
        let (mut world, caster) = spell_fight(&[]);
        let area = SpellRow {
            cast_distance_m: Some(0.0),
            ..spell()
        };
        Arc::make_mut(&mut world.content).spell_slices =
            nw_content::spell_slices::SpellSlices::parse(SLICES).expect("slices");
        world.cast_ability_spell(caster, "Test", &area, CastKind::Plain, NOW);
        world.tick_spell_areas(NOW);
        assert!(world.spell_entities.is_empty());
    }

    #[test]
    fn a_projectile_opens_its_secondary_spell_where_it_hits() {
        let (mut world, caster) = spell_fight(&[MOB_X]);
        with_ground_effect(&mut world);
        let vortex = SpellRow {
            radius_m: Some(SPLASH_M),
            damage_row: None,
            status_effects: vec![GROUND.to_owned()],
            ..spell()
        };
        let well = SpellRow {
            secondary: Some(Box::new(vortex)),
            ..bolt(None)
        };
        world.cast_ability_spell(caster, "Test", &well, CastKind::Plain, NOW);
        world.tick_spell_areas(NOW);
        assert!(world.mob_effects.is_empty(), "not there yet");
        let landed = NOW + BOLT_TO_FAR_MS;
        world.player_swings_due(landed);
        world.tick_spell_areas(landed);
        let held = world.mob_effects.get(&mob_entity(0)).expect("effects");
        assert!(holds_effect(held, &world.content.status_effects, GROUND));
    }

    /// Live 2026-12-12 03:27:55.356 (sim-4): an Orb of Protection cast 0.72 rad down met the
    /// ground 1.17 m ahead and its heal area opened 48 m away, at the end of its reach, so the
    /// lone caster got no heal. Retail `general-other-01`: the impact spawned at 80.743 s and
    /// the caster got its heal at 80.826 s. The area opens where the shot meets the ground.
    #[test]
    fn a_projectile_into_the_ground_opens_its_secondary_spell_there() {
        /// The Orb's look down of the live cast.
        const LIVE_PITCH: f32 = 0.719_472_6;
        let (mut world, caster) = spell_fight(&[]);
        with_ground_effect(&mut world);
        let feet = world
            .world
            .get::<super::super::Body>(caster)
            .expect("body")
            .motion
            .position();
        world.ground = Arc::new(super::super::projectile::tests::SolidFloor(feet.z));
        world.world.get_mut::<Player>(caster).expect("player").view = Some(LookDir {
            yaw: FACING_WEST,
            pitch: LIVE_PITCH,
        });
        let heal_area = SpellRow {
            radius_m: Some(SPLASH_M),
            damage_row: None,
            status_effects: vec![GROUND.to_owned()],
            target_types: Some("Friend".to_owned()),
            ..spell()
        };
        let orb = SpellRow {
            target_types: Some("All".to_owned()),
            secondary: Some(Box::new(heal_area)),
            ..bolt(None)
        };
        world.cast_ability_spell(caster, "Test", &orb, CastKind::Plain, NOW);
        let landed = NOW + BOLT_FLIGHT_MS;
        world.player_swings_due(landed);
        world.tick_spell_areas(landed);
        assert!(
            holds_ground(&mut world, 1),
            "the caster stands in its heal (live: the area opened 48 m away)"
        );
    }

    /// The ability tests on the sim's own path: a test player joins a test world and sends its
    /// input records through [`SimWorld::client_input`] as a live client does (the player script
    /// runner of [`super::super::cage::step`], its ability effects in [`AbilityRun::apply`], the
    /// shots the attack input takes), and the world ticks after each record (the ledger's
    /// strikes and casts). Each key sends the retail input sets of the shared record builder
    /// ([`ClientControls::slots_after`]), never one input alone.
    mod runner_path {
        use std::sync::OnceLock;

        use nw_content::character_points::{CharacterPoints, PointRow};
        use nw_content::combat::{CombatRows, WeaponRow};
        use nw_content::player_abilities::{
            AbilityCast, FragmentCast, FragmentMarker, FragmentRow, FragmentTransition, ManaPay,
            TransitionTo,
        };
        use nw_content::player_attacks::{AttackHit, MeleeShape, ShapeKind, stance_key};
        use nw_formats::mannequin::{Condition, MoveClear, TagActivity, TagCase, TagChange};
        use nw_messages::{ClientControls, ClientInputMsg, ClientKey, InputDevice, InputRecord};
        use nw_sim_core::cage_runner::{RunnerState, clock_ms, frame_us};

        use super::*;
        use crate::combat::test_support::{LIFE_STAFF, Weapon};
        use crate::world::Body;
        use crate::world::gear::{self, unix_ns};
        use crate::world::tests::{
            MANY, MAX_PLAYERS, SERVER_TIME, camera_record, connection, settings, world_with_combat,
        };

        /// The first ability key, Q.
        const Q: ClientKey = ClientKey::Ability1;
        /// The second ability key, R.
        const R: ClientKey = ClientKey::Ability2;
        /// The hold records of one tap of Q. Observed (live 2026-12-01 16:55,
        /// `bow-live-keys-2026-12-01.txt` records 2958 to 2962): a press, three holds, a release.
        const Q_TAP_HOLDS: usize = 3;
        /// The hold records of one tap of R. Observed (live 2026-12-03 17:21:07.490 UTC, a great
        /// sword, records 4989 to 4994): a press, four holds, a release.
        const R_TAP_HOLDS: usize = 4;
        /// The hold records of one tap of F. Observed (live 2026-12-01 16:55, records 2855 to
        /// 2860): a press, four holds, a release.
        const F_TAP_HOLDS: usize = 4;
        /// The hold records of one click. Observed (live 2026-12-01 16:55, records 2812 to 2819):
        /// a press, six holds, a release.
        const CLICK_TAP_HOLDS: usize = 6;
        /// The hold records of one tap of the right mouse button. Observed (live 2026-12-01
        /// 16:55, records 2967 to 2971): a press, three holds, a release.
        const RIGHT_BUTTON_TAP_HOLDS: usize = 3;

        /// The hold records of one tap of `key`, as the live taps held them; a key without a
        /// hold set (a weapon key: live 2026-12-03 17:19:25.200 UTC, record 1920) none.
        const fn tap_holds(key: ClientKey) -> usize {
            match key {
                ClientKey::Ability1 => Q_TAP_HOLDS,
                ClientKey::Ability2 => R_TAP_HOLDS,
                ClientKey::Ability3 => F_TAP_HOLDS,
                ClientKey::Attack => CLICK_TAP_HOLDS,
                ClientKey::Block => RIGHT_BUTTON_TAP_HOLDS,
                _ => 0,
            }
        }

        /// The test player's number.
        const PLAYER: u64 = 1;
        /// How far east of [`MOB_X`] the player stands, facing west: inside the flame thrower's
        /// capsule (2.75 m ahead, 1 m each way) and Wind Chill's (2.55 m ahead, 2 m each way).
        const STRIKE_MOB_DISTANCE_M: f32 = 2.5;
        /// Where the test player stands, on x.
        const PLAYER_X: f32 = MOB_X + STRIKE_MOB_DISTANCE_M;
        /// The view of the test client: level, toward the mob.
        const VIEW: LookDir = LookDir {
            yaw: FACING_WEST,
            pitch: 0.0,
        };
        /// The counter of the first record.
        const FIRST_COUNTER: u16 = 1;
        /// The level of each weapon point the test player holds.
        const POINT_LEVEL: u16 = 1;
        /// The version of each weapon tree of the test points.
        const TREE_VERSION: i64 = 1;
        /// The kit items the test player wears in its first and second main-hand options
        /// ([`gear::tests::kits`]); each takes the weapon row of its [`Armed`].
        const OPTION_ITEMS: [&str; 2] = [gear::tests::SWORD, gear::tests::STAFF];
        /// The test player's shield, a made-up item.
        const SHIELD_ITEM: &str = "TestShield";
        /// The stance of a shield in the player attack table (`MannequinTag` `Shield_OH`).
        const SHIELD_STANCE: &str = "Shield_OH";
        /// A kite shield. Observed (content bundle 25810808): `ItemClass`
        /// `Weapon+EquippableOffHand+Shield+KiteShield`.
        const KITE_SHIELD_CLASS: &str = "Weapon+EquippableOffHand+Shield+KiteShield";

        /// A weapon the test player wears: the abilities on its keys (its active weapon points,
        /// key Q first, mapped as a save without slots maps them), the other points it holds
        /// (upgrades, passives), and the item class cell of a shield in its off hand.
        #[derive(Debug, Clone)]
        struct Armed {
            weapon: Weapon,
            keys: Vec<String>,
            held: Vec<String>,
            shield: Option<&'static str>,
        }

        impl Armed {
            /// `weapon` with the abilities `keys` on its keys.
            fn of(weapon: Weapon, keys: &[&str]) -> Self {
                Self {
                    weapon,
                    keys: keys.iter().map(|key| (*key).to_owned()).collect(),
                    held: Vec::new(),
                    shield: None,
                }
            }

            /// This weapon with the points `held` too.
            fn holding(mut self, held: &[&str]) -> Self {
                self.held = held.iter().map(|point| (*point).to_owned()).collect();
                self
            }

            /// This weapon with a shield of item class cell `item_class` in the off hand.
            const fn with_shield(mut self, item_class: &'static str) -> Self {
                self.shield = Some(item_class);
                self
            }

            /// Its points: the keys' first.
            fn points(&self) -> impl Iterator<Item = &String> {
                self.keys.iter().chain(&self.held)
            }
        }

        /// What one input record and the tick after it gave.
        #[derive(Debug, Default)]
        struct Read {
            /// The ledger's world events of the record, as the tick takes them.
            events: Vec<AbilityEvent>,
            /// The cooldowns the record started, with the key of their press.
            cooldowns: Vec<(usize, AbilityCooldown)>,
            /// The attacks the record's input started (the ledger's shots and the attack keys'):
            /// each one's action and start, ms after the world's first tick.
            swings: Vec<(String, u64)>,
            /// The attacks of [`Read::swings`], in their order.
            #[cfg_attr(
                not(feature = "local-data"),
                expect(dead_code, reason = "only the retail tests read the played attacks")
            )]
            attacks: Vec<BasicAttack>,
            /// The mana the record took (its casts and clips; the tick's regen left out).
            spent: f32,
        }

        /// A test world whose player [`PLAYER`] holds a drawn weapon, and the input records it
        /// sends.
        struct Driven {
            world: SimWorld,
            entity: Entity,
            /// The counter of the next record.
            counter: u16,
            /// The time of the newest record, microseconds after the world's first tick: the
            /// sum of the records' frame times, each as the world reads it ([`frame_us`]).
            now_us: u64,
            /// The frame time of each record [`Driven::read`] sends, seconds.
            frame_s: f32,
            /// How long after each record's message the world ticks, ms (live: 0 up to a record
            /// time).
            tick_after_ms: u64,
            /// The device of the records.
            device: InputDevice,
            /// The left stick of the records; `None` at rest.
            stick: Option<[f32; 2]>,
            /// The keys that are down, each with the records it stays down in (`None`: until
            /// [`Driven::let_go`]).
            down: Vec<(ClientKey, Option<usize>)>,
            /// The controls of the newest record.
            controls: ClientControls,
            /// The camera's view of the records.
            view: LookDir,
        }

        /// A record's frame time of `frame_ms`, seconds, as the record carries it.
        fn frame_s_of(frame_ms: u64) -> f32 {
            u16::try_from(frame_ms)
                .map(f32::from)
                .expect("a short frame")
                / MS_PER_S
        }

        /// The player content of a test world of the installed runner tables: the status effect
        /// rules of the installed content bundle, read once. The retail lists apply their status
        /// effects (`Hatchet_Berserk`, `Blunderbuss_MortarShotActiveTimer`) through these rules,
        /// as the sim does, and their cooldown actions wait for those effects
        /// (`Hatchet_Berserk_Cooldown` and `Ability_Blunderbuss_MortarShot_Active`, build
        /// 25810808).
        fn installed_content() -> Arc<PlayerContent> {
            static CONTENT: OnceLock<Arc<PlayerContent>> = OnceLock::new();
            Arc::clone(CONTENT.get_or_init(|| {
                let bundle = nw_content::ContentBundle::load(&nw_content::layout::repo_layout())
                    .expect("the content bundle");
                Arc::new(PlayerContent {
                    status_effects: StatusEffectRules::from_tables(&bundle.tables),
                    ..PlayerContent::default()
                })
            }))
        }

        impl Driven {
            /// A test world of the retail attack and sequence tables, of the installed runner
            /// tables and status effect rules ([`installed_content`]), or of the hand-made `lists`
            /// when given, whose player wears `loadout` (its first weapon drawn in the first
            /// main-hand option, a second one in the second).
            fn new(lists: Option<Vec<AbilityList>>, loadout: &[Armed]) -> Self {
                Self::build(lists, loadout, false)
            }

            /// [`Driven::new`], with a test mob at [`MOB_X`] when `mob`.
            fn build(lists: Option<Vec<AbilityList>>, loadout: &[Armed], mob: bool) -> Self {
                let mut source = crate::combat::test_support::test_source();
                let base_row = source.weapons[0].1;
                let mut wear = |item: &str, row: WeaponRow, item_class: &str| {
                    let row_id = format!("{item}Row");
                    source.weapons.push((row_id.clone(), row));
                    source.item_stats.push((item.to_owned(), row_id));
                    source
                        .item_classes
                        .push((item.to_owned(), item_class.to_owned()));
                };
                for (armed, item) in loadout.iter().zip(OPTION_ITEMS) {
                    let weapon = armed.weapon;
                    let row = WeaponRow {
                        stance: weapon.stance(),
                        max_loaded_ammo: weapon.shots,
                        reload_ms: weapon.reload_ms,
                        spread_shot: weapon.spread_shot,
                        ..base_row
                    };
                    wear(item, row, weapon.item_class);
                }
                let shield = loadout.first().and_then(|armed| armed.shield);
                if let Some(item_class) = shield {
                    let row = WeaponRow {
                        stance: stance_key(SHIELD_STANCE),
                        ..base_row
                    };
                    wear(SHIELD_ITEM, row, item_class);
                }
                let data =
                    crate::combat::test_support::with_runner_tables(
                        CombatData::build(source, &CombatRows::default())
                            .expect("data")
                            .with_player_attacks(crate::combat::test_support::test_player_attacks())
                            .with_player_sequences(
                                crate::combat::test_support::test_player_sequences(),
                            ),
                    );
                let installed = lists.is_none();
                let data = match lists {
                    Some(lists) => data.with_player_cage(
                        Arc::new(PlayerCage {
                            lists: lists
                                .into_iter()
                                .map(|list| CageList {
                                    list,
                                    ..CageList::default()
                                })
                                .collect(),
                            ..PlayerCage::default()
                        }),
                        Arc::default(),
                    ),
                    None => data,
                };
                let mut combat = crate::config::tests::committed().combat_settings(
                    Arc::new(data),
                    Arc::from([]),
                    crate::combat::tests::test_mob_ai(),
                );
                combat.spawns = mob.then(|| test_spawn(MOB_X)).into_iter().collect();
                let mut world = world_with_combat(settings(MANY, MAX_PLAYERS), combat);
                if installed {
                    world.content = installed_content();
                }
                world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
                join(&mut world, PLAYER, PLAYER_X);
                let entity = world.player_by_number(PLAYER).expect("player");
                let masteries = masteries(&mut world, loadout);
                let shield_rows: Vec<(&str, &str)> = shield
                    .map(|item_class| (SHIELD_ITEM, item_class))
                    .into_iter()
                    .collect();
                let kits = gear::tests::kits_with(&shield_rows);
                let mut worn =
                    Gear::starter(&kits, gear::tests::CHARACTER, Some(gear::tests::BACKSTORY))
                        .expect("kit");
                if loadout.len() > 1 {
                    let second = kits.item(OPTION_ITEMS[1]).expect("second weapon");
                    worn.wear_new(second, slot::MAIN_HAND_OPTION_2)
                        .expect("worn");
                }
                if shield.is_some() {
                    let item = kits.item(SHIELD_ITEM).expect("shield");
                    worn.wear_new(item, slot::OFF_HAND_OPTION_1).expect("worn");
                }
                assert!(worn.draw_to_attack(unix_ns(SERVER_TIME)), "drawn");
                {
                    let mut player = world.world.get_mut::<Player>(entity).expect("player");
                    player.masteries = masteries;
                    player.gear = Some(worn);
                }
                tick(&mut world, NOW);
                Self {
                    world,
                    entity,
                    counter: FIRST_COUNTER,
                    now_us: 0,
                    frame_s: frame_s_of(TICK_MS),
                    tick_after_ms: 0,
                    device: InputDevice::Keys,
                    stick: None,
                    down: Vec::new(),
                    controls: ClientControls::new(InputDevice::Keys),
                    view: VIEW,
                }
            }

            /// The time of the newest record, ms, as the runner counts its own ([`clock_ms`]).
            const fn now_ms(&self) -> u64 {
                clock_ms(self.now_us)
            }

            /// Sends one record of [`Driven::frame_s`] in which `keys` go down for a tap; the
            /// keys that are down go on.
            fn read(&mut self, keys: &[ClientKey]) -> Read {
                self.step(keys, &[], self.frame_s)
            }

            /// Sends one record of `frame_s` in which `keys` go down for a tap and `held` are
            /// down too; the keys that are down go on.
            fn step(&mut self, keys: &[ClientKey], held: &[ClientKey], frame_s: f32) -> Read {
                self.step_with(keys, held, &[], frame_s)
            }

            /// Sends one record in which the keys that are down go on and the inputs `recorded`
            /// are written besides them (an open screen's inputs).
            #[cfg(feature = "local-data")]
            fn read_with(&mut self, recorded: &[u32]) -> Read {
                self.step_with(&[], &[], recorded, self.frame_s)
            }

            /// [`Driven::step`] with the inputs `recorded` written besides the keys.
            fn step_with(
                &mut self,
                keys: &[ClientKey],
                held: &[ClientKey],
                recorded: &[u32],
                frame_s: f32,
            ) -> Read {
                for key in keys {
                    self.press(*key, Some(1 + tap_holds(*key)));
                }
                let mut down: Vec<ClientKey> = self.down.iter().map(|(key, _)| *key).collect();
                down.extend_from_slice(held);
                let mut controls = ClientControls::new(self.device)
                    .with_keys(&down)
                    .with_recorded(recorded);
                if let Some(stick) = self.stick {
                    controls = controls.with_stick(stick);
                }
                let record = self.frame(&controls, frame_s);
                for (_, left) in &mut self.down {
                    *left = left.map(|left| left - 1);
                }
                self.down.retain(|(_, left)| *left != Some(0));
                self.controls = controls;
                self.send(record)
            }

            /// `key` goes down in the next record and stays down until [`Driven::let_go`].
            fn hold(&mut self, key: ClientKey) {
                self.press(key, None);
            }

            /// `key` comes up in the next record.
            fn let_go(&mut self, key: ClientKey) {
                self.down.retain(|(own, _)| *own != key);
            }

            /// `key` goes down in the next record, for `records` records (`None`: until let go).
            /// A key goes down again only after the record of its release.
            fn press(&mut self, key: ClientKey, records: Option<usize>) {
                assert!(
                    !self.down.iter().any(|(own, _)| *own == key)
                        && !self.controls.keys.contains(&key),
                    "{key:?} is not up yet"
                );
                self.down.push((key, records));
            }

            /// Sends empty records until every tapped key is up.
            fn keys_up(&mut self) {
                while self.down.iter().any(|(_, left)| left.is_some())
                    || self
                        .controls
                        .keys
                        .iter()
                        .any(|key| !self.down.iter().any(|(own, _)| own == key))
                {
                    self.read(&[]);
                }
            }

            /// Sends empty records up to time `until_ms`; what each gave, with its time.
            fn idle_until(&mut self, until_ms: u64) -> Vec<(u64, Read)> {
                let mut reads = Vec::new();
                while self.now_ms() + TICK_MS <= until_ms {
                    let read = self.read(&[]);
                    reads.push((self.now_ms(), read));
                }
                reads
            }

            /// The next record of `frame_s` with the action slots of `controls` after the
            /// newest record's, and the camera of a still client at its body along
            /// [`Driven::view`].
            fn frame(&self, controls: &ClientControls, frame_s: f32) -> InputRecord {
                let body = self
                    .world
                    .world
                    .get::<Body>(self.entity)
                    .expect("body")
                    .motion
                    .position();
                let mut record = camera_record(
                    self.counter,
                    body,
                    self.view,
                    [0.0; 2],
                    controls,
                    &self.controls,
                );
                record.bit_5 = Some(frame_s);
                record
            }

            /// Sends `record`, its frame time after the newest one, as a live input message,
            /// then ticks the world [`Driven::tick_after_ms`] later: what the record gave.
            fn send(&mut self, record: InputRecord) -> Read {
                self.counter = self.counter.wrapping_add(1);
                self.now_us += frame_us(record.bit_5.expect("the record's frame time"));
                let now = NOW + self.now_ms();
                let before = self.run().mana.current;
                let input = ClientInputMsg {
                    records: vec![record],
                    ..ClientInputMsg::default()
                };
                let started_before = self.world.player_swings.len();
                let _ = self.world.client_input(&connection(PLAYER), &input, now);
                let (swings, attacks) = self
                    .world
                    .player_swings
                    .iter()
                    .skip(started_before)
                    .map(|swing| {
                        (
                            (swing.attack.action.clone(), swing.started_ms - NOW),
                            swing.attack.clone(),
                        )
                    })
                    .unzip();
                let (events, cooldowns, after) = {
                    let mut player = self
                        .world
                        .world
                        .get_mut::<Player>(self.entity)
                        .expect("player");
                    (
                        player.abilities.events.clone(),
                        player.abilities.take_cooldown_changes(),
                        player.abilities.mana.current,
                    )
                };
                self.world
                    .tick(
                        now + self.tick_after_ms,
                        SERVER_TIME + self.now_ms() + self.tick_after_ms,
                    )
                    .expect("tick");
                Read {
                    events,
                    cooldowns,
                    swings,
                    attacks,
                    spent: (before - after).max(0.0),
                }
            }

            fn player(&self) -> &Player {
                self.world.world.get::<Player>(self.entity).expect("player")
            }

            /// The player's ability ledger.
            fn run(&self) -> &AbilityRun {
                &self.player().abilities
            }

            /// Sets the player's mana.
            fn set_mana(&mut self, current: f32) {
                self.world
                    .world
                    .get_mut::<Player>(self.entity)
                    .expect("player")
                    .abilities
                    .mana
                    .current = current;
            }

            /// The world's player script runner.
            fn runner(&self) -> &CageRunner {
                &self.world.cage_runner
            }

            /// The player's runner state.
            fn state(&self) -> &RunnerState {
                self.player().slayer.cage_state()
            }

            /// The running actions ([`CageRunner::running`]).
            fn running(&self) -> Vec<String> {
                self.runner().running(self.state())
            }

            /// An action named `action` runs.
            fn runs(&self, action: &str) -> bool {
                self.runner().runs(self.state(), action)
            }
        }

        /// The weapon points of `loadout` in the content of `world` (one tree per weapon, by its
        /// [`Weapon::tree`]), and the masteries that hold them: the keys' points are active and
        /// fill the mapped slots in key order.
        fn masteries(world: &mut SimWorld, loadout: &[Armed]) -> Masteries {
            Arc::make_mut(&mut world.content).progression.points = CharacterPoints::build(
                Vec::new(),
                Vec::new(),
                [],
                loadout
                    .iter()
                    .flat_map(|armed| armed.keys.iter().map(String::as_str)),
                loadout
                    .iter()
                    .map(|armed| (armed.weapon.tree(), TREE_VERSION)),
                loadout.iter().flat_map(|armed| {
                    armed.points().map(|id| PointRow {
                        id,
                        pool: armed.weapon.tree(),
                        max_level: i64::from(POINT_LEVEL),
                        requires: None,
                    })
                }),
            );
            let saved: Vec<(String, u16)> = loadout
                .iter()
                .flat_map(Armed::points)
                .map(|id| (id.clone(), POINT_LEVEL))
                .collect();
            let progression = &world.content.progression;
            Masteries::default()
                .with_points(&saved, progression)
                .with_slots(&[], progression)
        }

        /// The abilities `events` perform, then end ([`AbilityEvent::Performed`],
        /// [`AbilityEvent::AfterPerformed`]): `true` for a perform.
        fn performs(events: &[AbilityEvent]) -> Vec<(bool, u32)> {
            events
                .iter()
                .filter_map(|event| match event {
                    AbilityEvent::Performed { ability } => Some((true, *ability)),
                    AbilityEvent::AfterPerformed { ability } => Some((false, *ability)),
                    _ => None,
                })
                .collect()
        }

        /// The damage rows of the hits `events` strike.
        fn struck_rows(events: &[AbilityEvent]) -> Vec<String> {
            events
                .iter()
                .filter_map(|event| match event {
                    AbilityEvent::Strike { attack, .. } => Some(attack.damage_row.clone()),
                    _ => None,
                })
                .collect()
        }

        /// The spells `events` cast, with how they aim.
        fn cast_spells(events: &[AbilityEvent]) -> Vec<(String, CastKind)> {
            events
                .iter()
                .filter_map(|event| match event {
                    AbilityEvent::Cast { spell, kind, .. } => Some((spell.id.clone(), *kind)),
                    _ => None,
                })
                .collect()
        }

        /// The events of `reads`, in order.
        fn events_of(reads: &[(u64, Read)]) -> Vec<AbilityEvent> {
            reads
                .iter()
                .flat_map(|(_, read)| read.events.iter().cloned())
                .collect()
        }

        /// The tag that the start action of the test list sets while it runs, and that its
        /// follow-up asks for.
        const ATTACK_TAG: &str = "AttackAction";
        /// The follow-up of [`SMITE`] in the test list: it casts at [`CAST_MARKER`].
        const SMITE_CAST: &str = "Smite_Cast";
        /// The mana cost row of [`SMITE`]'s spell.
        const SMITE_COST_ROW: &str = "LifeStaff_Smite";
        /// The marker of [`SMITE`]'s fragment at which the follow-up casts.
        const CAST_MARKER: &str = "Magic_IsReadying_Smite";
        /// The length of [`SMITE`]'s fragment.
        const SMITE_FRAGMENT_MS: u64 = 1_000;
        /// The start of [`CAST_MARKER`] in [`SMITE`]'s fragment.
        const CAST_MARKER_MS: u64 = 200;
        /// Within this of an expected spend: more than the regen of one record.
        const MANA_TOLERANCE: f32 = 0.5;

        /// An action of the test list.
        fn list_action(name: &str, fragment: &str, activation: Option<Condition>) -> ListAction {
            ListAction {
                fragment: fragment.to_owned(),
                activation,
                ability: None,
                ..action(name, AbilityUse::default())
            }
        }

        /// A fragment row of the test list: `length_ms` long, no loop.
        fn fragment_row(name: &str, length_ms: u64) -> FragmentRow {
            FragmentRow {
                name: name.to_owned(),
                tags: Vec::new(),
                scopes: Vec::new(),
                length_ms,
                loops: false,
                markers: Vec::new(),
                transitions: Vec::new(),
                hit: None,
                casts: Vec::new(),
                mana_pays: Vec::new(),
            }
        }

        /// The playing fragment `fragment`.
        fn playing(fragment: &str) -> Condition {
            Condition::FragmentPlaying {
                fragment: Some(fragment.to_owned()),
                time: None,
            }
        }

        /// The press of `ability` in this record (`IfActiveAbilityMoveName`, `BackTicks` 0).
        fn pressed(ability: &str) -> Condition {
            Condition::AbilityMove {
                ability: ability.to_owned(),
                back_ticks: 0,
                hold_ticks: 0,
            }
        }

        /// The life staff's Smite as a list of the old ability table's shape: a start action on
        /// its key (its press, its mana, no cooldown, the staff's tag) that starts the cooldown,
        /// sets [`ATTACK_TAG`] and performs Smite, and a follow-up while the start's fragment
        /// plays that casts the spell by a raycast at [`CAST_MARKER`].
        fn smite_list() -> AbilityList {
            let start = ListAction {
                fragment: SMITE.to_owned(),
                activation: Some(Condition::All(vec![
                    pressed(SMITE),
                    Condition::ManaCost {
                        cost: SMITE_COST_ROW.to_owned(),
                        compare: ManaCompare::AtLeast,
                    },
                    Condition::Not(Box::new(Condition::Cooldown(CooldownTest {
                        ability: SMITE.to_owned(),
                        infinite: false,
                    }))),
                    Condition::Tag(LIFE_STAFF.tags[1].to_owned()),
                ])),
                tag_activities: vec![TagActivity {
                    condition: Condition::True,
                    resets: false,
                    cases: Vec::new(),
                    default: Some(TagCase {
                        tag: ATTACK_TAG.to_owned(),
                        on_enter: TagChange::Set,
                        on_exit: TagChange::Unset,
                        delay_ms: 0,
                    }),
                }],
                ..action(
                    SMITE,
                    AbilityUse {
                        move_name: Some(SMITE.to_owned()),
                        mana_cost: Some(SMITE_COST_ROW.to_owned()),
                        needs_ready: vec![SMITE.to_owned()],
                        performs: vec![SMITE.to_owned()],
                        cooldowns: cooldown_on_start(SMITE),
                        fragment_cooldowns: Vec::new(),
                    },
                )
            };
            let follow_up = ListAction {
                deactivation: Some(Condition::Not(Box::new(playing(SMITE)))),
                casts: vec![AbilityCast {
                    condition: Condition::Marker(CAST_MARKER.to_owned()),
                    kind: CastKind::Raycast,
                    spell: spell(),
                }],
                ..list_action(
                    SMITE_CAST,
                    "",
                    Some(Condition::All(vec![
                        playing(SMITE),
                        Condition::Tag(ATTACK_TAG.to_owned()),
                    ])),
                )
            };
            AbilityList {
                weapon_classes: vec![LIFE_STAFF.tree().to_owned()],
                actions: vec![start, follow_up],
                fragments: vec![FragmentRow {
                    markers: vec![FragmentMarker {
                        name: CAST_MARKER.to_owned(),
                        start_ms: CAST_MARKER_MS,
                        end_ms: Some(SMITE_FRAGMENT_MS),
                    }],
                    ..fragment_row(SMITE, SMITE_FRAGMENT_MS)
                }],
                cooldowns_ms: BTreeMap::from([(SMITE.to_owned(), COOLDOWN_MS)]),
                mana_costs: BTreeMap::from([(SMITE_COST_ROW.to_owned(), COST)]),
                ..AbilityList::default()
            }
        }

        /// A life staff player on the hand-made `lists` with Smite on Q.
        fn staff(lists: Vec<AbilityList>) -> Driven {
            Driven::new(Some(lists), &[Armed::of(LIFE_STAFF, &[SMITE])])
        }

        /// The tap of Q and the records over Smite's fragment and two past it (it plays out in
        /// the record after the one that reaches its end), on the hand-made `lists`: every read,
        /// with its time.
        fn pressed_through(lists: Vec<AbilityList>) -> (Driven, Vec<(u64, Read)>) {
            let mut driven = staff(lists);
            let pressed = driven.read(&[Q]);
            let mut reads = vec![(driven.now_ms(), pressed)];
            reads.extend(driven.idle_until(driven.now_ms() + SMITE_FRAGMENT_MS + 2 * TICK_MS));
            (driven, reads)
        }

        /// The tap of Q over Smite's fragment on `list`: the events, and the mana the casts and
        /// clips took (each record's drop, so the regen between records is left out).
        fn pressed_spend(list: AbilityList) -> (Vec<AbilityEvent>, f32) {
            let (_, reads) = pressed_through(vec![list]);
            let spent = reads.iter().map(|(_, read)| read.spent).sum();
            (events_of(&reads), spent)
        }

        /// The runner time from which a fragment that starts in the record of time `record_ms`
        /// ([`Driven::read`], a frame of [`TICK_MS`]) counts: the start of that record's frame.
        /// The runner counts the start record's own frame in the fragment's time
        /// (`RunnerState::record_start_ms`), as the sequence time on the wire does; retail proof:
        /// the musket's windows of 267, 633, 633 and 300 ms pass 267, 599, 599 and 267 ms after
        /// the record that started them (retail own rifle ledgers; findings 6.12 of
        /// `2026-12-03-cage-engine.md`).
        const fn fragment_start_ms(record_ms: u64) -> u64 {
            record_ms - TICK_MS
        }

        /// A pressed ability's action ends once, as its fragment ends: the ledger gives its
        /// perform at the press and its `AfterPerformed` in the record after the one that
        /// reaches the fragment's end ([`FragmentRow::played_out`]), its time counted from the
        /// start of the press record's frame ([`fragment_start_ms`]), not before or after (the
        /// old test of the second interpreter: `an_ability_ends_when_its_action_stops`).
        #[test]
        fn a_pressed_ability_performs_at_its_press_and_ends_once_with_its_fragment() {
            let (driven, reads) = pressed_through(vec![smite_list()]);
            let smite = lowercase_crc32(SMITE);
            let pressed_ms = reads[0].0;
            assert_eq!(performs(&reads[0].1.events), [(true, smite)]);
            let ends: Vec<u64> = reads
                .iter()
                .filter(|(_, read)| performs(&read.events).contains(&(false, smite)))
                .map(|(at, _)| *at)
                .collect();
            let [end_ms] = ends[..] else {
                panic!("one end: {ends:?}");
            };
            let played_out_ms = fragment_start_ms(pressed_ms) + SMITE_FRAGMENT_MS + TICK_MS;
            assert!(
                (played_out_ms..played_out_ms + TICK_MS).contains(&end_ms),
                "the end at {end_ms}, the fragment of {SMITE_FRAGMENT_MS} ms from the record at \
                 {pressed_ms}"
            );
            assert!(!driven.runs(SMITE));
        }

        /// A pressed ability whose fragment loops (the fire staff's
        /// `Ability_Fire_Staff_Speed_Loop`: `elm_fire_stf_dash_loop` loops from 0 s, and its
        /// action stops when the fragment is done) plays past any length; it goes on until its
        /// transition holds, here on the key's release (Q held, then let go), and the ability
        /// ends when the action it moved on to is done.
        #[test]
        fn a_looping_fragment_plays_its_action_until_a_transition_moves_it_on() {
            /// The input of Q's release record.
            const RELEASE: &str = "ability1_release";
            const STOP: &str = "Smite_Stop";
            const HELD_MS: u64 = 20_000;
            let mut list = smite_list();
            list.fragments[0].length_ms = 0;
            list.fragments[0].loops = true;
            list.fragments[0].transitions = vec![FragmentTransition {
                to: TransitionTo::Action(STOP.to_owned()),
                input: Some(RELEASE.to_owned()),
                condition: None,
                start_ms: 0,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }];
            list.actions.push(list_action(STOP, STOP, None));
            list.fragments.push(fragment_row(STOP, SMITE_FRAGMENT_MS));
            let mut driven = staff(vec![list]);
            let smite = lowercase_crc32(SMITE);
            let ended = |read: &Read| performs(&read.events).contains(&(false, smite));
            driven.hold(Q);
            assert!(!ended(&driven.read(&[])));
            let held = driven.idle_until(HELD_MS);
            assert!(
                !held.iter().any(|(_, read)| ended(read)),
                "the loop still plays"
            );
            assert!(driven.runs(SMITE), "the loop's action runs");
            driven.let_go(Q);
            assert!(!ended(&driven.read(&[])));
            assert!(
                driven.runs(STOP) && !driven.runs(SMITE),
                "the release moved the loop on: {:?}",
                driven.running()
            );
            let released_ms = driven.now_ms();
            let after = driven.idle_until(released_ms + SMITE_FRAGMENT_MS + 2 * TICK_MS);
            let ends: Vec<u64> = after
                .iter()
                .filter(|(_, read)| ended(read))
                .map(|(at, _)| *at)
                .collect();
            assert_eq!(
                ends.len(),
                1,
                "the ability ends with the action it moved on to: {ends:?}"
            );
            let played_out_ms = fragment_start_ms(released_ms) + SMITE_FRAGMENT_MS + TICK_MS;
            assert!(
                (played_out_ms..played_out_ms + TICK_MS).contains(&ends[0]),
                "{ends:?}"
            );
        }

        /// The Smite list whose start fragment has two entries, as the bow's ready fragment has
        /// (`player_bow.adb`, build 25810808: `Bow_ReadyWeapon_UpperBody` goes on to the plain aim
        /// in its `Bow` entry and to Penetrating Shot's aim in its `Bow+PenetratingAim` one): the
        /// default entry goes on to [`PLAIN_AIM`] at 100 ms, the [`ATTACK_TAG`] entry (the tag the
        /// start action sets) to [`ABILITY_AIM`] and shows the ability's aim view.
        fn list_with_entries() -> AbilityList {
            const TRANSITION_MS: u64 = 100;
            let mut list = smite_list();
            let to = |action: &str| FragmentTransition {
                to: TransitionTo::Action(action.to_owned()),
                input: None,
                condition: None,
                start_ms: TRANSITION_MS,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            };
            list.fragments[0].transitions = vec![to(PLAIN_AIM)];
            let mut tagged = list.fragments[0].clone();
            tagged.tags = vec![ATTACK_TAG.to_owned()];
            tagged.transitions = vec![to(ABILITY_AIM)];
            tagged.markers.push(FragmentMarker {
                name: ABILITY_AIM_MARKER.to_owned(),
                start_ms: 0,
                end_ms: None,
            });
            list.fragments.push(tagged);
            for name in [PLAIN_AIM, ABILITY_AIM] {
                list.actions.push(list_action(name, name, None));
                list.fragments.push(fragment_row(name, SMITE_FRAGMENT_MS));
            }
            list
        }

        /// The default entry's next action in [`list_with_entries`].
        const PLAIN_AIM: &str = "Smite_PlainAim";
        /// The tagged entry's next action in [`list_with_entries`].
        const ABILITY_AIM: &str = "Smite_AbilityAim";
        /// Records past the entries' 100 ms transition.
        const ENTRY_RECORDS: u64 = 5;

        /// A fragment plays the entry of the tag state: the start action sets [`ATTACK_TAG`], so
        /// its fragment goes on as its tagged entry says, and without the tag as its default
        /// entry says. Live 2026-11-19: a table of one entry per fragment sent the bow's ready
        /// step on to the plain aim, and no ability shot was fired.
        #[test]
        fn a_fragment_plays_the_entry_of_the_tag_state() {
            let moved_on = |list: AbilityList| {
                let mut driven = staff(vec![list]);
                driven.read(&[Q]);
                driven.idle_until(driven.now_ms() + ENTRY_RECORDS * TICK_MS);
                (driven.runs(PLAIN_AIM), driven.runs(ABILITY_AIM))
            };
            assert_eq!(moved_on(list_with_entries()), (false, true));
            let mut untagged = list_with_entries();
            untagged.actions[0].tag_activities.clear();
            assert_eq!(moved_on(untagged), (true, false), "the default entry");
        }

        /// The ledger aims while the entry of a running action's fragment sets the ability's aim
        /// marker ([`ABILITY_AIM_MARKER`]), and stops aiming when the action moves on to a
        /// fragment without it.
        #[test]
        fn the_run_aims_while_a_fragment_entry_shows_the_ability_aim() {
            let mut driven = staff(vec![list_with_entries()]);
            driven.read(&[]);
            assert!(!driven.run().aims(), "no press yet");
            driven.read(&[Q]);
            assert!(
                driven.run().aims(),
                "the start's tagged entry shows the aim"
            );
            driven.idle_until(driven.now_ms() + ENTRY_RECORDS * TICK_MS);
            assert!(driven.runs(ABILITY_AIM));
            assert!(
                !driven.run().aims(),
                "the aim action's fragment has no aim marker"
            );
        }

        /// An action that clears its ability's press as it starts (`Bow_Penetrating_Ready`:
        /// `ClearActiveAbilityMoveInput` of `Ability_Bow_PenetratingShot`, `OnEnter="Clear"`)
        /// leaves the press naming its ability to no test, so the aim that follows waits for a
        /// click or a new press; a new press names it again. Here a probe action starts while
        /// Smite's fragment plays and the press names Smite within 20 records
        /// (`IfActiveAbilityMoveName BackTicks="20"`).
        #[test]
        fn a_cleared_press_names_its_ability_to_no_test() {
            const PROBE: &str = "Smite_Probe";
            const BACK_TICKS: u32 = 20;
            let with_probe = |clears: bool| {
                let mut list = smite_list();
                if clears {
                    list.actions[0].move_clears = vec![MoveClear {
                        ability: SMITE.to_owned(),
                        on_enter: true,
                        on_exit: false,
                    }];
                }
                list.actions.push(list_action(
                    PROBE,
                    "",
                    Some(Condition::All(vec![
                        playing(SMITE),
                        Condition::AbilityMove {
                            ability: SMITE.to_owned(),
                            back_ticks: BACK_TICKS,
                            hold_ticks: 0,
                        },
                    ])),
                ));
                staff(vec![list])
            };
            let mut driven = with_probe(false);
            driven.read(&[Q]);
            driven.read(&[]);
            assert!(driven.runs(PROBE), "a press counts");
            let mut driven = with_probe(true);
            driven.read(&[Q]);
            driven.read(&[]);
            assert!(!driven.runs(PROBE), "the start cleared it");
            driven.keys_up();
            assert!(
                !driven.runs(PROBE),
                "the holds and the release name nothing"
            );
            driven.read(&[Q]);
            assert!(driven.runs(PROBE), "a new press counts");
        }

        /// The pressed ability's action strikes the hit of its fragment once, as it starts; an
        /// action that plays no ability (the follow-up) strikes nothing, though its fragment holds
        /// a hit too.
        #[test]
        fn the_pressed_ability_strikes_its_fragment_hit_once() {
            const FOLLOW_UP_FRAGMENT: &str = "Smite_FollowUp";
            let mut list = smite_list();
            list.fragments[0].hit = Some(*hit());
            list.actions[1].fragment = FOLLOW_UP_FRAGMENT.to_owned();
            list.fragments.push(FragmentRow {
                name: FOLLOW_UP_FRAGMENT.to_owned(),
                ..list.fragments[0].clone()
            });
            let (_, reads) = pressed_through(vec![list]);
            assert_eq!(struck_rows(&reads[0].1.events), [hit().damage_row]);
            let later = struck_rows(&events_of(&reads[1..]));
            assert!(later.is_empty(), "once, and not the follow-up's: {later:?}");
        }

        /// The action that struck stops as its fragment ends: the record it stops in cuts its
        /// strike, by the strike's number, once ([`AbilityEvent::StrikeCut`]).
        #[test]
        fn the_strike_is_cut_when_its_action_stops() {
            /// Records past the fragment's end.
            const AFTER_RECORDS: u64 = 5;
            let mut list = smite_list();
            list.fragments[0].hit = Some(*hit());
            let (mut driven, mut reads) = pressed_through(vec![list]);
            reads.extend(driven.idle_until(driven.now_ms() + AFTER_RECORDS * TICK_MS));
            let pressed_ms = reads[0].0;
            let (mut started, mut cut) = (Vec::new(), Vec::new());
            for (at, read) in &reads {
                for event in &read.events {
                    match event {
                        AbilityEvent::Strike { strike, .. } => started.push((*strike, *at)),
                        AbilityEvent::StrikeCut(strike) => cut.push((*strike, *at)),
                        _ => {}
                    }
                }
            }
            let [(strike, struck_ms)] = started[..] else {
                panic!("one strike: {started:?}");
            };
            let [(cut_strike, cut_ms)] = cut[..] else {
                panic!("one cut: {cut:?}");
            };
            assert_eq!(cut_strike, strike);
            assert!(
                cut_ms > struck_ms && cut_ms >= fragment_start_ms(pressed_ms) + SMITE_FRAGMENT_MS,
                "cut at {cut_ms} ms, as the fragment of {SMITE_FRAGMENT_MS} ms ends"
            );
        }

        /// The world starts a strike at its fragment's start, counted back from its input
        /// record's time as a basic shot's ([`AbilityRun::record_ms`], [`hit_start_ms`]), however
        /// late the tick that takes it comes: in live the tick after a record's message comes up
        /// to a record time later.
        #[test]
        fn a_strike_starts_at_its_record_however_late_the_tick_comes() {
            /// A tick at once, and one later than the message by less than a record time.
            const TICKS_AFTER_MS: [u64; 2] = [0, 20];
            for tick_after_ms in TICKS_AFTER_MS {
                let mut list = smite_list();
                list.fragments[0].hit = Some(*hit());
                let mut driven = staff(vec![list]);
                driven.tick_after_ms = tick_after_ms;
                let pressed_ms = driven.now_ms() + TICK_MS;
                driven.read(&[Q]);
                let started: Vec<u64> = driven
                    .world
                    .player_swings
                    .iter()
                    .filter(|swing| swing.attack.damage_row == hit().damage_row)
                    .map(|swing| swing.started_ms - NOW)
                    .collect();
                assert_eq!(
                    started,
                    [fragment_start_ms(pressed_ms)],
                    "a tick {tick_after_ms} ms after the record's message"
                );
            }
        }

        /// A fragment's cast clips cast their spells once their start passes, the first paying
        /// its spell's mana and the others of the play nothing (the ice gauntlet's five Ice
        /// Shower segments), and its mana clips pay their costs as they start (the fire staff's
        /// Flame Thrower). Live 2026-12-01: a table with neither clip cast and paid nothing for
        /// Incinerate, Ice Shower and Flame Thrower.
        #[test]
        fn a_fragment_casts_its_clips_and_pays_its_mana_clips() {
            const SEGMENT_MS: [u64; 2] = [100, 300];
            const PAY_MS: [u64; 2] = [0, 500];
            let mut list = smite_list();
            list.actions[1].casts.clear();
            let segment = |index: usize| FragmentCast {
                spell: SpellRow {
                    id: format!("Segment{index}"),
                    ..spell()
                },
                start_ms: SEGMENT_MS[index],
                condition: None,
            };
            list.fragments[0].casts = vec![segment(0), segment(1)];
            list.fragments[0].mana_pays = PAY_MS
                .iter()
                .map(|start_ms| ManaPay {
                    cost: CLIP_COST,
                    start_ms: *start_ms,
                })
                .collect();
            let (events, spent) = pressed_spend(list);
            assert_eq!(
                cast_spells(&events),
                [
                    ("Segment0".to_owned(), CastKind::Plain),
                    ("Segment1".to_owned(), CastKind::Plain)
                ]
            );
            let expected = COST + CLIP_COST * 2.0;
            assert!(
                (spent - expected).abs() < MANA_TOLERANCE,
                "spent {spent}, expected {expected}"
            );
        }

        /// A targeting cast is the aim: it spawns nothing and takes no mana, also in an action
        /// without a raycast cast (the ice gauntlet's `IceMagic_IceStorm_AimSubState`). Live
        /// 2026-12-01: each Ice Storm aim spawned the storm and took its mana.
        #[test]
        fn a_targeting_cast_spawns_nothing() {
            let mut list = smite_list();
            list.actions[1].casts[0].kind = CastKind::Targeting;
            let (events, spent) = pressed_spend(list);
            assert!(cast_spells(&events).is_empty());
            assert!(spent < MANA_TOLERANCE, "no mana taken: {spent}");
        }

        /// A marker test holds for the fragment's marker of another case (the ice gauntlet's
        /// `Magic_IsReady_IceStorm` test and `Magic_IsReady_Icestorm` clip): the follow-up's
        /// raycast at the marker places the spawn point. A raycast spawns no spell: the client's
        /// `CastSpellRaycast` (enter `FUN_142aa3040`, vtable `0x148108690`) only sets
        /// `SpellRaycastState` Pending and starts a ray; the cast is another call
        /// (`CAGECastSpell`, `FUN_14488c690`).
        #[test]
        fn a_marker_test_holds_for_a_marker_of_another_case() {
            let mut list = smite_list();
            list.actions[1].casts[0].condition = Condition::Marker(CAST_MARKER.to_uppercase());
            let (driven, reads) = pressed_through(vec![list]);
            assert!(
                driven.run().spell_placed(),
                "the raycast placed the spawn point"
            );
            assert!(
                cast_spells(&events_of(&reads)).is_empty(),
                "a raycast spawns no spell"
            );
        }

        /// The flail's Arcane Smite (`Ability_Flail_Slam`, `playermaleanims_1h_meleeattach.adb`):
        /// a 2.75 m sphere of `1H_Flail_Ability_Slam` while `Slam_Upgrade_Standard_Damage` holds,
        /// a 2.75 m sphere of `1H_Flail_Ability_Slam_Stagger` while
        /// `Slam_Upgrade_KiteShield_Stagger` holds (the slam on, its second upgrade on and a kite
        /// shield in the hand). The strike keeps the shape whose condition holds for the player:
        /// here the player holds the slam and its second upgrade, with a kite shield in its off
        /// hand or not.
        #[test]
        fn the_slam_strikes_its_standard_sphere_and_with_a_kite_shield_its_stagger_sphere() {
            const SLAM: &str = "Ability_Flail_Slam";
            const UPGRADE_2: &str = "Upgrade_Flail_Slam_Upgrade2";
            const KITE_SHIELD: &str = "KiteShield";
            const STANDARD_ROW: &str = "1H_Flail_Ability_Slam";
            const STAGGER_ROW: &str = "1H_Flail_Ability_Slam_Stagger";
            const SLAM_RADIUS_M: f32 = 2.75;
            let kite = || Condition::RequiredEquipment(vec![KITE_SHIELD.to_owned()]);
            let active = |ability: &str| Condition::AbilityActive(ability.to_owned());
            let standard = Condition::All(vec![
                active(SLAM),
                Condition::Any(vec![
                    Condition::Not(Box::new(Condition::All(vec![active(UPGRADE_2)]))),
                    Condition::Not(Box::new(Condition::All(vec![kite()]))),
                ]),
            ]);
            let stagger = Condition::All(vec![active(SLAM), active(UPGRADE_2), kite()]);
            let sphere = |row: Option<&str>, condition: Condition| MeleeShape {
                window_ms: [0, SMITE_FRAGMENT_MS],
                shape: ShapeKind::Sphere {
                    radius_m: SLAM_RADIUS_M,
                },
                step_ms: 0.0,
                poses: vec![nw_formats::rigid::Rigid::translation([0.0; 3])],
                damage_row: row.map(str::to_owned),
                condition: Some(condition),
                damage_key: String::new(),
            };
            let mut list = smite_list();
            list.fragments[0].hit = Some(BasicAttack {
                damage_row: STANDARD_ROW.to_owned(),
                hit: AttackHit::Melee {
                    window_ms: [0, SMITE_FRAGMENT_MS],
                    homing: None,
                    shapes: vec![sphere(None, standard), sphere(Some(STAGGER_ROW), stagger)],
                },
                ..*hit()
            });
            let struck = |kite_shield: bool| {
                let mut armed = Armed::of(LIFE_STAFF, &[SMITE]).holding(&[SLAM, UPGRADE_2]);
                if kite_shield {
                    armed = armed.with_shield(KITE_SHIELD_CLASS);
                }
                let mut driven = Driven::new(Some(vec![list.clone()]), &[armed]);
                let attack = driven
                    .read(&[Q])
                    .events
                    .into_iter()
                    .find_map(|event| match event {
                        AbilityEvent::Strike { attack, .. } => Some(*attack),
                        _ => None,
                    })
                    .expect("a strike");
                match attack.hit {
                    AttackHit::Melee { shapes, .. } => shapes
                        .into_iter()
                        .map(|shape| {
                            assert_eq!(
                                shape.shape,
                                ShapeKind::Sphere {
                                    radius_m: SLAM_RADIUS_M
                                }
                            );
                            shape
                                .damage_row
                                .unwrap_or_else(|| attack.damage_row.clone())
                        })
                        .collect::<Vec<_>>(),
                    other => panic!("a melee hit: {other:?}"),
                }
            };
            assert_eq!(
                struck(false),
                [STANDARD_ROW],
                "without a kite shield: the standard sphere"
            );
            assert_eq!(
                struck(true),
                [STAGGER_ROW],
                "with a kite shield and the second upgrade: the stagger sphere"
            );
        }

        /// A shot in the fragment of an action that casts a spell is the spell's: the action
        /// strikes and shoots nothing more.
        #[test]
        fn a_shot_of_an_action_that_casts_is_left_to_its_spell() {
            let mut list = smite_list();
            list.fragments[0].hit = Some(BasicAttack {
                hit: AttackHit::HitScan {
                    fire_ms: CAST_MARKER_MS,
                    range_m: BOLT_RANGE_M,
                },
                ..*hit()
            });
            list.actions[0].casts = list.actions[1].casts.clone();
            let mut driven = staff(vec![list]);
            let read = driven.read(&[Q]);
            assert!(struck_rows(&read.events).is_empty());
            assert!(read.swings.is_empty(), "no shot: {:?}", read.swings);
        }

        /// A transition clip moves the running action on into an action of another list that is
        /// on (the fire staff's Incinerate: the intro's fragment moves on to the loop, which
        /// starts the cooldown); the loop's cooldown comes from its own list.
        #[test]
        fn a_transition_clip_moves_the_running_action_on_into_another_list() {
            const LOOP: &str = "Ability_Life_Staff_Smite_Loop";
            const LOOP_COOLDOWN_MS: u64 = 9_000;
            const TRANSITION_MS: u64 = 500;
            let mut first = smite_list();
            first.fragments[0].transitions = vec![FragmentTransition {
                to: TransitionTo::Action(LOOP.to_owned()),
                input: None,
                condition: None,
                start_ms: TRANSITION_MS,
                end_ms: Some(SMITE_FRAGMENT_MS),
                buffer_start_ms: None,
                locked_key: None,
            }];
            let second = AbilityList {
                weapon_classes: vec![LIFE_STAFF.tree().to_owned()],
                actions: vec![ListAction {
                    fragment: LOOP.to_owned(),
                    ..action(
                        LOOP,
                        AbilityUse {
                            cooldowns: cooldown_on_start(LOOP),
                            ..AbilityUse::default()
                        },
                    )
                }],
                fragments: vec![fragment_row(LOOP, SMITE_FRAGMENT_MS)],
                cooldowns_ms: BTreeMap::from([(LOOP.to_owned(), LOOP_COOLDOWN_MS)]),
                ..AbilityList::default()
            };
            let mut driven = staff(vec![first, second]);
            let pressed = driven.read(&[Q]);
            let pressed_ms = driven.now_ms();
            assert_eq!(pressed.cooldowns.len(), 1, "Smite's own");
            driven.read(&[]);
            assert!(
                driven.runs(SMITE) && driven.runs(SMITE_CAST),
                "the start and its follow-up"
            );
            let moved = driven.idle_until(pressed_ms + TRANSITION_MS + TICK_MS);
            assert!(driven.runs(LOOP), "the loop runs in the second list");
            let changes: Vec<(u32, u64)> = moved
                .iter()
                .flat_map(|(_, read)| &read.cooldowns)
                .map(|(_, cooldown)| (cooldown.ability, cooldown.end_us - cooldown.start_us))
                .collect();
            assert_eq!(
                changes,
                [(lowercase_crc32(LOOP), LOOP_COOLDOWN_MS * US_PER_MS)]
            );
        }

        /// The flail's chained abilities' shape: the Smite list with a second ability on R that
        /// only a transition of the start's fragment starts (the flail's `CanAttack_Flail_*`
        /// clips from 1.4 s of each other's fragment, buffered from 0.1 s); `buffer_start_ms` is
        /// its buffered clip's start.
        fn chained_list(buffer_start_ms: Option<u64>) -> AbilityList {
            let mut chained = smite_list();
            chained.fragments[0].transitions = vec![FragmentTransition {
                to: TransitionTo::Action(CHAINED.to_owned()),
                input: None,
                condition: Some(pressed(CHAINED)),
                start_ms: CHAIN_WINDOW_MS,
                end_ms: Some(SMITE_FRAGMENT_MS),
                buffer_start_ms,
                locked_key: None,
            }];
            chained.actions.push(ListAction {
                fragment: CHAINED.to_owned(),
                ..action(
                    CHAINED,
                    AbilityUse {
                        move_name: Some(CHAINED.to_owned()),
                        cooldowns: cooldown_on_start(CHAINED),
                        ..AbilityUse::default()
                    },
                )
            });
            chained
                .fragments
                .push(fragment_row(CHAINED, SMITE_FRAGMENT_MS));
            chained
                .cooldowns_ms
                .insert(CHAINED.to_owned(), CHAINED_COOLDOWN_MS);
            chained
        }

        /// The chained ability of [`chained_list`].
        const CHAINED: &str = "Ability_Flail_Slam";
        /// `Cooldowns_Player` `Ability_Flail_Slam`.
        const CHAINED_COOLDOWN_MS: u64 = 12_000;
        /// The start of the chain's transition window in the start's fragment.
        const CHAIN_WINDOW_MS: u64 = 500;
        /// The key index of R, which holds [`CHAINED`].
        const CHAINED_KEY: usize = 1;

        /// The tap of Q, then the tap of R in the first record from `press_ms` into Smite's
        /// fragment, and records up to just past the window's start: whether the chained
        /// ability runs, and how many of its cooldowns its key got.
        fn chained_run(list: AbilityList, press_ms: u64) -> (bool, usize) {
            let mut driven = Driven::new(
                Some(vec![list]),
                &[Armed::of(LIFE_STAFF, &[SMITE, CHAINED])],
            );
            driven.read(&[Q]);
            let fragment_ms = driven.now_ms();
            let mut cooldowns = Vec::new();
            let mut pressed = false;
            let mut started = false;
            while driven.now_ms() < fragment_ms + CHAIN_WINDOW_MS + TICK_MS {
                let elapsed = driven.now_ms() + TICK_MS - fragment_ms;
                let press = !pressed && elapsed >= press_ms;
                pressed |= press;
                let keys: &[ClientKey] = if press { &[R] } else { &[] };
                cooldowns.extend(driven.read(keys).cooldowns);
                started |= driven.runs(CHAINED);
            }
            let chained = cooldowns
                .iter()
                .filter(|(key, cooldown)| {
                    *key == CHAINED_KEY && cooldown.ability == lowercase_crc32(CHAINED)
                })
                .count();
            (started, chained)
        }

        #[test]
        fn a_press_in_a_transition_window_starts_the_chained_ability_and_its_cooldown() {
            const IN_WINDOW_MS: u64 = CHAIN_WINDOW_MS + 50;
            assert_eq!(chained_run(chained_list(None), IN_WINDOW_MS), (true, 1));
        }

        #[test]
        fn a_buffered_press_starts_the_chained_ability_when_its_window_opens() {
            const BUFFER_START_MS: u64 = 100;
            const PRESS_MS: u64 = 300;
            assert_eq!(
                chained_run(chained_list(Some(BUFFER_START_MS)), PRESS_MS),
                (true, 1),
                "kept by the buffer"
            );
            assert_eq!(
                chained_run(chained_list(None), PRESS_MS),
                (false, 0),
                "without a buffer, a press before the window is lost"
            );
            assert_eq!(
                chained_run(chained_list(Some(BUFFER_START_MS)), BUFFER_START_MS / 2),
                (false, 0),
                "before the buffer"
            );
        }

        /// The tap of Q runs Smite once: its perform and cooldown at the press; at the marker
        /// the follow-up's raycast places the spawn point and its plain cast casts the spell for
        /// its mana, one cast per run; a second tap in the cooldown starts nothing, and a tap
        /// after it starts Smite again. The raycast itself spawns no spell (client
        /// `CastSpellRaycast` enter `FUN_142aa3040`: `SpellRaycastState` Pending and a ray, no
        /// cast call), as Rain of Arrows' aim places and its shot casts.
        #[test]
        fn a_key_press_runs_the_ability_chain_once_with_its_cooldown_mana_and_cast() {
            const SECOND_PRESS_MS: u64 = 2_000;
            const THIRD_PRESS_MS: u64 = 5_000;
            let mut list = smite_list();
            let plain = AbilityCast {
                kind: CastKind::Plain,
                ..list.actions[1].casts[0].clone()
            };
            list.actions[1].casts.push(plain);
            let mut driven = staff(vec![list]);
            let smite = lowercase_crc32(SMITE);
            assert!(driven.read(&[]).events.is_empty(), "no press");
            let start = driven.read(&[Q]);
            let pressed_ms = driven.now_ms();
            assert_eq!(start.events, [AbilityEvent::Performed { ability: smite }]);
            let [(key, cooldown)] = start.cooldowns[..] else {
                panic!("one cooldown: {:?}", start.cooldowns);
            };
            assert_eq!((key, cooldown.ability), (0, smite));
            assert_eq!(cooldown.end_us - cooldown.start_us, COOLDOWN_MS * US_PER_MS);
            let before_marker = driven.idle_until(pressed_ms + CAST_MARKER_MS - TICK_MS);
            assert!(
                cast_spells(&events_of(&before_marker)).is_empty(),
                "before the marker"
            );
            let at_marker = driven.idle_until(pressed_ms + CAST_MARKER_MS + TICK_MS);
            assert!(
                driven.run().spell_placed(),
                "the raycast placed the spawn point"
            );
            assert_eq!(
                cast_spells(&events_of(&at_marker)),
                [(SMITE_COST_ROW.to_owned(), CastKind::Plain)]
            );
            let spent: f32 = std::iter::once(start.spent)
                .chain(
                    before_marker
                        .iter()
                        .chain(&at_marker)
                        .map(|(_, read)| read.spent),
                )
                .sum();
            assert!(
                (spent - COST).abs() < MANA_TOLERANCE,
                "spent {spent}, the spell's {COST}"
            );
            let rest = driven.idle_until(SECOND_PRESS_MS - TICK_MS);
            assert!(
                cast_spells(&events_of(&rest)).is_empty(),
                "one cast per run"
            );
            assert_eq!(
                performs(&events_of(&rest)),
                [(false, smite)],
                "the press's ability ended"
            );
            let second = driven.read(&[Q]);
            assert!(
                performs(&second.events).is_empty() && second.cooldowns.is_empty(),
                "a press in the cooldown starts nothing: {second:?}"
            );
            driven.idle_until(THIRD_PRESS_MS - TICK_MS);
            assert_eq!(
                performs(&driven.read(&[Q]).events),
                [(true, smite)],
                "after the cooldown it runs again"
            );
        }

        /// The start's test names the press only in its own record (`BackTicks` 0): a press
        /// whose record cannot start the ability (no mana) starts nothing in the next record,
        /// which holds the key. Live, before the runner: a press timed by its message fell
        /// between two ticks and no ability started.
        #[test]
        fn a_press_starts_its_ability_in_its_own_record_only() {
            let smite = lowercase_crc32(SMITE);
            let mut driven = staff(vec![smite_list()]);
            assert_eq!(
                performs(&driven.read(&[Q]).events),
                [(true, smite)],
                "the press record starts it"
            );
            let mut late = staff(vec![smite_list()]);
            late.set_mana(0.0);
            assert!(late.read(&[Q]).events.is_empty(), "no mana");
            late.set_mana(MANA_MAX);
            assert!(
                late.read(&[]).events.is_empty(),
                "the press is one record old"
            );
        }

        /// The client sends its newest records again in its next input messages: a record not
        /// newer than the last one read is an old copy ([`SimWorld::move_from_input`]), so its
        /// key presses once and the runner reads it once. The old test of the second
        /// interpreter: `a_repeated_frame_is_one_press_and_an_empty_slot_none` (its empty slot:
        /// `cage_runner::tests::a_press_of_an_empty_key_makes_no_move`).
        #[test]
        fn a_record_sent_again_presses_its_key_once() {
            let smite = lowercase_crc32(SMITE);
            let mut driven = staff(vec![smite_list()]);
            let pressed = ClientControls::new(InputDevice::Keys).with_keys(&[Q]);
            let record = driven.frame(&pressed, driven.frame_s);
            let first = driven.send(record.clone());
            assert_eq!(performs(&first.events), [(true, smite)], "the press");
            let read_ms = driven.state().now_ms();
            let again = driven.send(record);
            assert!(performs(&again.events).is_empty(), "no second press");
            assert_eq!(
                driven.state().now_ms(),
                read_ms,
                "the runner did not read the copy"
            );
        }

        /// The retail ability lists on the sim's own path: the installed tables of
        /// `local-data/content` (`player-cage`, `player-slayer`, `fragment-states`, the
        /// `player-abilities` input list), build 25810808.
        #[cfg(feature = "local-data")]
        mod retail {
            use std::collections::{BTreeMap, BTreeSet};

            use nw_content::player_abilities::PlayerAbilities;
            use nw_content::player_attacks::{AttackHit, AttackKind};
            use nw_messages::{ClientFacetMsg, FacetHeader, InputPosition};
            use nw_sim_core::cage_runner::STEP_MARK;

            use super::*;
            use crate::combat::test_support::{
                BLUNDERBUSS, BOW, FIRE_STAFF, FLAIL, HATCHET, ICE_GAUNTLET, LIFE_STAFF, MUSKET,
                SWORD, VOID_GAUNTLET, WAR_HAMMER, WEAPONS,
            };
            use crate::world::tests::runner_world;
            use crate::world::{OWN_STATE_LEAD_RETAIL, Placement};

            /// The installed lists ([`Driven::new`]).
            const RETAIL: Option<Vec<AbilityList>> = None;
            /// The client's frame time, s: retail clients send 30 records a second (Observed:
            /// the retail own rifle ledgers).
            const CLIENT_FRAME_S: f32 = 1.0 / 30.0;
            /// The third ability key, F.
            const F: ClientKey = ClientKey::Ability3;
            /// The left mouse button.
            const CLICK: ClientKey = ClientKey::Attack;
            /// The right mouse button (the block and aim key).
            const RIGHT_BUTTON: ClientKey = ClientKey::Block;
            /// The second weapon key, 2.
            const WEAPON_2: ClientKey = ClientKey::Weapon2;

            impl Driven {
                /// [`Driven::new`] with a test mob at [`MOB_X`], [`STRIKE_MOB_DISTANCE_M`] west
                /// of the player, who faces it.
                fn facing_mob(lists: Option<Vec<AbilityList>>, loadout: &[Armed]) -> Self {
                    Self::build(lists, loadout, true)
                }

                /// The records come from a game pad whose left stick stays at `stick`.
                const fn tilt(&mut self, stick: [f32; 2]) {
                    self.device = InputDevice::Pad;
                    self.stick = Some(stick);
                }

                /// Where the player's body is.
                fn place(&self) -> Position {
                    self.world
                        .world
                        .get::<Body>(self.entity)
                        .expect("body")
                        .motion
                        .position()
                }

                /// Sends one live record of `frame_ms` that holds the inputs `inputs` and no
                /// other.
                fn raw_step(&mut self, inputs: &[u32], frame_ms: u64) -> Read {
                    let rest = ClientControls::new(self.device);
                    let mut record = self.frame(&rest, frame_s_of(frame_ms));
                    record.slots.values.fill(0);
                    for input in inputs {
                        let value = usize::try_from(input / u64::BITS).expect("value");
                        *record.slots.values.get_mut(value).expect("slot") |=
                            1 << (input % u64::BITS);
                    }
                    self.controls = rest;
                    self.send(record)
                }

                /// The Mannequin tags the running actions hold.
                fn tags(&self) -> &[String] {
                    self.state().tags()
                }

                /// The Mannequin tag `tag` is on (any case).
                fn tag_on(&self, tag: &str) -> bool {
                    self.tags().iter().any(|own| own.eq_ignore_ascii_case(tag))
                }

                /// The player's gear has a weapon drawn.
                fn drawn(&self) -> bool {
                    self.player()
                        .gear
                        .as_ref()
                        .is_some_and(|gear| gear.drawn().is_some())
                }

                /// The player's drawn weapon goes away with no action of the runner's, so the
                /// next draw is the player's own.
                fn put_away(&mut self) {
                    let mut player = self
                        .world
                        .world
                        .get_mut::<Player>(self.entity)
                        .expect("player");
                    let gear = player.gear.as_mut().expect("gear");
                    assert!(gear.put_away(unix_ns(SERVER_TIME)), "sheathed");
                }

                /// The running actions that play a fragment, each with its fragment
                /// ([`CageRunner::running`]: `name:fragment[scopes]@start`), the name without
                /// the ability step mark ([`STEP_MARK`]).
                fn playing(&self) -> Vec<(String, String)> {
                    self.running()
                        .into_iter()
                        .filter_map(|running| {
                            let (name, rest) = running.split_once(':')?;
                            let name = name.strip_prefix(STEP_MARK).unwrap_or(name);
                            let (fragment, _) = rest.split_once('[')?;
                            (!fragment.is_empty()).then(|| (name.to_owned(), fragment.to_owned()))
                        })
                        .collect()
                }
            }

            const SACRED_GROUND: &str = "Ability_Lifestaff_SacredGround";
            const SACRED_GROUND_SPELL: &str = "Spell_LifeStaff_SacredGround";
            const SACRED_GROUND_UPGRADE: &str = "Upgrade_Lifestaff_SacredGround_Dmg";
            const SACRED_GROUND_UPGRADE_SPELL: &str = "Spell_LifeStaff_SacredGround_Upgrade";
            /// `Cooldowns_Player` `Ability_Lifestaff_SacredGround`: 20 s.
            const SACRED_GROUND_COOLDOWN_MS: u64 = 20_000;
            /// Longer than an ability's start fragment.
            const RUN_MS: u64 = 3_000;

            /// The runner of the sim's runner world ([`runner_world`]): the installed tables.
            fn retail_runner() -> Arc<CageRunner> {
                Arc::clone(&runner_world().cage_runner)
            }

            #[test]
            fn the_table_numbers_the_ability_keys_as_retail() {
                let table =
                    PlayerAbilities::load(&nw_content::layout::repo_layout()).expect("abilities");
                let names: Vec<&str> = nw_messages::ABILITY_KEYS
                    .iter()
                    .map(|number| table.inputs[*number as usize].as_str())
                    .collect();
                assert_eq!(names, ["ability1", "ability2", "ability3"]);
                let holds: Vec<&str> = nw_messages::ABILITY_HOLD_KEYS
                    .iter()
                    .map(|number| table.inputs[*number as usize].as_str())
                    .collect();
                assert_eq!(holds, ["ability1_hold", "ability2_hold", "ability3_hold"]);
            }

            /// A player's steps for one ability, by record: the tap of Q, a click about 0.5 s
            /// later (the spear's ready step throws on a click from 433 to 600 ms, and clears the
            /// press on its start: `ClearActiveAbilityMoveInput`), a click that fires an aimed
            /// ability about 0.8 s after Q, then Q again (a second press fires some aimed
            /// abilities) about 1.2 s after the first.
            const STEPS: [(u64, ClientKey); 4] = [(0, Q), (15, CLICK), (24, CLICK), (36, Q)];

            /// Mortar Shot, whose cooldown starts as its mode ends after a fired mortar
            /// (`Ability_Blunderbuss_MortarShot_Active`: `SetCooldownTimer` case
            /// `MortarChargeHasBeenFired`, `OnExit="Enable"`;
            /// `playeractions_ability_blunderbuss.actionlist`, build 25810808).
            const MORTAR_SHOT: &str = "Ability_Blunderbuss_MortarShot";

            /// [`MORTAR_SHOT`]'s steps: Q, a click that fires a mortar after its mode came on
            /// (1.6 s after Q, as the start's fragment ends), and Q again, which ends the mode.
            const MORTAR_STEPS: [(u64, ClientKey); 3] = [(0, Q), (60, CLICK), (75, Q)];

            /// The steps that use ability `ability`: the [`MORTAR_STEPS`] for [`MORTAR_SHOT`],
            /// else the [`STEPS`].
            fn steps_of(ability: &str) -> &'static [(u64, ClientKey)] {
                if ability == MORTAR_SHOT {
                    &MORTAR_STEPS
                } else {
                    &STEPS
                }
            }

            /// What some steps of one ability did.
            #[derive(Default)]
            struct Stepped {
                /// The events of every record, in order.
                events: Vec<AbilityEvent>,
                /// Whether the ledger aimed after each record ([`AbilityRun::aims`]).
                aims: Vec<bool>,
                /// The cooldowns started, with the key of their press.
                cooldowns: Vec<(usize, AbilityCooldown)>,
                /// The mana its casts and clips took: each record's drop, so the regen between
                /// records is left out.
                spent: f32,
                /// Each run of an action after a record ([`Driven::running`]:
                /// `name:fragment[scopes]@start`), once, in the order they came.
                ran: Vec<String>,
            }

            impl Stepped {
                /// The cooldown of `ability` started.
                fn cooldown(&self, ability: &str) -> bool {
                    let crc = lowercase_crc32(ability);
                    self.cooldowns
                        .iter()
                        .any(|(_, cooldown)| cooldown.ability == crc)
                }
            }

            /// The keys `steps` tap in record `record`.
            fn step_keys(steps: &[(u64, ClientKey)], record: u64) -> Vec<ClientKey> {
                steps
                    .iter()
                    .filter(|(at, _)| *at == record)
                    .map(|(_, key)| *key)
                    .collect()
            }

            /// The `steps` of the player `armed` over [`RUN_MS`].
            fn stepped(armed: Armed, steps: &[(u64, ClientKey)]) -> Stepped {
                let mut driven = Driven::new(RETAIL, &[armed]);
                let mut done = Stepped::default();
                for record in 0..=RUN_MS / TICK_MS {
                    let read = driven.read(&step_keys(steps, record));
                    done.spent += read.spent;
                    done.cooldowns.extend(read.cooldowns);
                    done.events.extend(read.events);
                    done.aims.push(driven.run().aims());
                    for running in driven.running() {
                        if !done.ran.contains(&running) {
                            done.ran.push(running);
                        }
                    }
                }
                done
            }

            /// The [`STEPS`] of ability `ability` on Q of a player of `weapon` who holds the
            /// ability (it spent the mastery point).
            fn weapon_steps(weapon: Weapon, ability: &str) -> Stepped {
                stepped(Armed::of(weapon, &[ability]), &STEPS)
            }

            /// The player of `weapon` who holds `ability` in
            /// [`every_weapon_ability_starts_from_its_key`]: the sword's player holds a kite
            /// shield too, as a sword and shield player does. The sword's shield abilities need a
            /// shield in the off hand: `Sword_ShieldBash`, `Sword_ShieldRush` and
            /// `Sword_LastStand` test `ItemInSlot ACTIVE_OFF_HAND_WEAPON`
            /// (`playeractions_ability_sword.actionlist`, build 25810808).
            fn armed_with_ability(weapon: Weapon, ability: &str) -> Armed {
                let armed = Armed::of(weapon, &[ability]);
                if weapon.item_class == SWORD.item_class {
                    armed.with_shield(KITE_SHIELD_CLASS)
                } else {
                    armed
                }
            }

            /// The abilities whose fire step the [`STEPS`] do not make: the ice pylon starts its
            /// cooldown when its placed pylon's ownership message comes
            /// (`IfOwnershipMessageReceived`; the server places no pylon).
            const HELD_AIM_OR_PLACED: [&str; 1] = ["IceMagic_IcePylon"];

            /// Every active ability of every weapon (an ability with a `Cooldowns_Player` row
            /// that a key action of the weapon's lists moves) but the [`HELD_AIM_OR_PLACED`]
            /// ones starts its cooldown from its steps ([`steps_of`]) of a player with full mana
            /// and no cooldown running ([`armed_with_ability`]).
            #[test]
            fn every_weapon_ability_starts_from_its_key() {
                let runner = retail_runner();
                let mut refused = Vec::new();
                let mut started = 0;
                for weapon in WEAPONS {
                    let classes = weapon.classes();
                    // The abilities a key of this weapon starts: the shared musket and
                    // blunderbuss list names Stopping Power's cooldown, whose key action is in
                    // the musket's own list.
                    let keyed: BTreeSet<&String> = runner
                        .lists_on(&classes)
                        .flat_map(|list| &list.actions)
                        .filter_map(|action| action.ability.as_ref()?.move_name.as_ref())
                        .collect();
                    let abilities: BTreeSet<&String> = runner
                        .lists_on(&classes)
                        .flat_map(|list| list.cooldowns_ms.keys())
                        .filter(|ability| keyed.contains(ability))
                        .collect();
                    assert!(!abilities.is_empty(), "{} has abilities", weapon.tree());
                    for ability in abilities {
                        let done = stepped(armed_with_ability(weapon, ability), steps_of(ability));
                        if done.cooldown(ability) {
                            started += 1;
                        } else if !HELD_AIM_OR_PLACED.contains(&ability.as_str()) {
                            refused.push(format!(
                                "{} {ability}: ran {:?}",
                                weapon.tree(),
                                done.ran
                            ));
                        }
                    }
                }
                assert!(
                    refused.is_empty(),
                    "{started} started; refused: {refused:#?}"
                );
            }

            /// Mortar Shot starts its cooldown as its mode ends only after a fired mortar: Q
            /// again with no shot ends the mode and starts none, a click in the mode and Q again
            /// start it ([`MORTAR_SHOT`]).
            #[test]
            fn a_mortar_shot_starts_its_cooldown_only_after_a_fired_mortar() {
                /// Q, and Q again after the mode came on, with no click.
                const NO_SHOT: [(u64, ClientKey); 2] = [(0, Q), (75, Q)];
                let armed = || Armed::of(BLUNDERBUSS, &[MORTAR_SHOT]);
                assert!(
                    !stepped(armed(), &NO_SHOT).cooldown(MORTAR_SHOT),
                    "no mortar fired, no cooldown"
                );
                assert!(
                    stepped(armed(), &MORTAR_STEPS).cooldown(MORTAR_SHOT),
                    "a fired mortar starts it"
                );
            }

            /// The bow's ability shots fire from their key and a click, as the client data says
            /// (`player_bow.adb` and `playeractions_ability_bow.actionlist`, build 25810808):
            /// Penetrating Shot readies (`Bow+PenetratingAim` entry), aims and shoots its
            /// `PenetratingShot` arrow of `Bow_Penetrating_Attack`; Splinter Shot shoots the
            /// `Spell_Ability_Bow_Explosive_Base` arrow of `Bow_ExplosionShot_Projectile` from
            /// its `Bow+LongBow` entry; Rain of Arrows readies (`Bow+HeavyAim`), aims, on the
            /// click places its spawn point where the aim ray meets the ground (the aim's
            /// `CastSpellRaycast`), and its shot (`Bow_RainOfArrows_Shoot`, which starts only on
            /// `SpellSpawnLocationState RaycastPassed`) casts `Spell_Bow_Spell_RainOfArrows` there
            /// once; Poison Shot readies (`Bow+SmokeAim`), aims and shoots
            /// `Spell_Ability_Bow_PoisonShot_Projectile`. Each starts its cooldown. Live
            /// 2026-11-19, before: Penetrating Shot and Rain of Arrows started no cooldown, and
            /// Splinter Shot fired no shot.
            #[test]
            fn the_bow_ability_shots_fire_from_their_key_and_click() {
                let penetrating = weapon_steps(BOW, "Ability_Bow_PenetratingShot");
                assert!(penetrating.cooldown("Ability_Bow_PenetratingShot"));
                assert_eq!(struck_rows(&penetrating.events), ["Bow_Penetrating_Attack"]);
                let splinter = weapon_steps(BOW, "Ability_Bow_SplinterShot");
                assert!(splinter.cooldown("Ability_Bow_SplinterShot"));
                assert_eq!(
                    struck_rows(&splinter.events),
                    ["Bow_ExplosionShot_Projectile"]
                );
                let rain = weapon_steps(BOW, "Ability_Bow_RainofArrows");
                assert!(rain.cooldown("Ability_Bow_RainofArrows"));
                assert_eq!(
                    cast_spells(&rain.events),
                    [("Spell_Bow_Spell_RainOfArrows".to_owned(), CastKind::Plain)]
                );
                let poison = weapon_steps(BOW, "Ability_Bow_PoisonShot");
                assert!(poison.cooldown("Ability_Bow_PoisonShot"));
                assert_eq!(
                    cast_spells(&poison.events),
                    [(
                        "Spell_Ability_Bow_PoisonShot_Projectile".to_owned(),
                        CastKind::Plain
                    )]
                );
            }

            /// Penetrating Shot and Rain of Arrows show the ability's aim view
            /// ([`AbilityRun::aims`]), Splinter Shot does not (client trace of the live run of
            /// 2026-11-19: the boom moved in for the first two only).
            #[test]
            fn the_bow_ability_aims_show_the_aim_view() {
                let aims = |ability| weapon_steps(BOW, ability).aims.contains(&true);
                assert!(aims("Ability_Bow_PenetratingShot"));
                assert!(aims("Ability_Bow_RainofArrows"));
                assert!(!aims("Ability_Bow_SplinterShot"));
            }

            /// The spells `events` cast.
            fn spells(events: &[AbilityEvent]) -> Vec<String> {
                cast_spells(events)
                    .into_iter()
                    .map(|(spell, _)| spell)
                    .collect()
            }

            /// The spells that the actions of chain `chain` cast in `events`: the actions whose
            /// names start with it (`Ability_Fire_Staff_Incinerate` for its `_Intro` and `_Loop`).
            fn chain_spells(events: &[AbilityEvent], chain: &str) -> Vec<String> {
                events
                    .iter()
                    .filter_map(|event| match event {
                        AbilityEvent::Cast { action, spell, .. } if action.starts_with(chain) => {
                            Some(spell.id.clone())
                        }
                        _ => None,
                    })
                    .collect()
            }

            /// Whether `spent` is `expected` within the regen of one record.
            fn about(spent: f32, expected: f32) -> bool {
                (spent - expected).abs() < MANA_TOLERANCE
            }

            /// The fire staff's abilities do what their fragments' clips say
            /// (`player_magicstaff_fire.adb`, build 25810808): Incinerate casts
            /// `Spell_Ability_FireStaff_Incinerate` from its loop's `CAGE-CastSpell` clip for its
            /// 22 mana (`FireStaff_Incinerate`; a click of the steps starts the staff's basic
            /// attack `Fire_Staff_Cast_Primary` after the chain, whose `Elemental_Fire_Projectile`
            /// costs no mana); Burn Out pays `FireStaff_Speed_Intro` (30) in
            /// its loop; Flame Thrower channels `FireStaff_FlameThrower` and pays 2.5 every 0.5 s
            /// from 0.667 s while it runs (the steps let the key go, so it pays at least once).
            /// Each starts its cooldown. Live 2026-12-01, before: each started its cooldown and
            /// cast nothing, and the mana stayed at 100.
            #[test]
            fn the_fire_staff_abilities_cast_their_clips_and_pay_their_mana() {
                /// `ManaCosts_Player`: `FireStaff_Incinerate` 22, `FireStaff_Speed_Intro` 30,
                /// `FireStaff_FlameThrower` 2.5.
                const INCINERATE_MANA: f32 = 22.0;
                const BURN_OUT_MANA: f32 = 30.0;
                const FLAME_PAY_MANA: f32 = 2.5;
                const INCINERATE: &str = "Ability_Firestaff_Incinerate";
                /// Incinerate's chain (`playeractions_ability_firemagic.actionlist`).
                const INCINERATE_CHAIN: &str = "Ability_Fire_Staff_Incinerate";
                const BURN_OUT: &str = "Ability_Firestaff_BurnOut";
                const FLAME_THROWER: &str = "Ability_Firestaff_FlameThrower";
                let incinerate = weapon_steps(FIRE_STAFF, INCINERATE);
                assert!(incinerate.cooldown(INCINERATE));
                assert_eq!(
                    chain_spells(&incinerate.events, INCINERATE_CHAIN),
                    ["Spell_Ability_FireStaff_Incinerate"],
                    "ran {:?}",
                    incinerate.ran
                );
                assert!(
                    about(incinerate.spent, INCINERATE_MANA),
                    "Incinerate spent {}",
                    incinerate.spent
                );
                let burn_out = weapon_steps(FIRE_STAFF, BURN_OUT);
                assert!(burn_out.cooldown(BURN_OUT));
                assert!(
                    about(burn_out.spent, BURN_OUT_MANA),
                    "Burn Out spent {}",
                    burn_out.spent
                );
                let flame = weapon_steps(FIRE_STAFF, FLAME_THROWER);
                assert!(flame.cooldown(FLAME_THROWER));
                assert_eq!(
                    cast_spells(&flame.events),
                    [("FireStaff_FlameThrower".to_owned(), CastKind::Channel)]
                );
                assert!(
                    flame.spent >= FLAME_PAY_MANA && flame.spent % FLAME_PAY_MANA < MANA_TOLERANCE,
                    "Flame Thrower spent {}",
                    flame.spent
                );
            }

            /// The ice gauntlet's abilities (`player_magicgauntlet_ice.adb`, build 25810808): Ice
            /// Shower casts its five segment spells from its fragment's clips for one spell's 25
            /// mana; Wind Chill pays `IceMagic_WindChill` (20) in its aim. Each starts its
            /// cooldown.
            #[test]
            fn the_ice_gauntlet_abilities_cast_their_clips_and_pay_their_mana() {
                /// `ManaCosts_Player`: the Ice Shower segments' cost, `IceMagic_WindChill`.
                const SHOWER_MANA: f32 = 25.0;
                const WIND_CHILL_MANA: f32 = 20.0;
                const SHOWER_SEGMENTS: usize = 5;
                const ICE_SHOWER: &str = "IceMagic_IceShower";
                const WIND_CHILL: &str = "IceMagic_WindChill";
                let shower = weapon_steps(ICE_GAUNTLET, ICE_SHOWER);
                assert!(shower.cooldown(ICE_SHOWER));
                let segments = spells(&shower.events);
                assert_eq!(segments.len(), SHOWER_SEGMENTS, "{segments:?}");
                assert!(
                    about(shower.spent, SHOWER_MANA),
                    "Ice Shower spent {}",
                    shower.spent
                );
                let wind_chill = weapon_steps(ICE_GAUNTLET, WIND_CHILL);
                assert!(wind_chill.cooldown(WIND_CHILL));
                assert!(
                    about(wind_chill.spent, WIND_CHILL_MANA),
                    "Wind Chill spent {}",
                    wind_chill.spent
                );
            }

            /// What taps of Q (ability `ability` of `weapon`) struck in a world: the player stands
            /// [`STRIKE_MOB_DISTANCE_M`] east of a mob and faces it; Q goes down in the record of
            /// each time of `presses_ms` (record n holds the time n x [`TICK_MS`] to the next).
            /// Before each record the swings due land, as each tick lands them first; the
            /// record goes through the runner and the ledger, and the tick starts and cuts the
            /// strikes, over `run_ms` ([`Struck`]).
            fn struck(weapon: Weapon, ability: &str, presses_ms: &[u64], run_ms: u64) -> Struck {
                let mut driven = Driven::facing_mob(RETAIL, &[Armed::of(weapon, &[ability])]);
                let mob = mob_entity(0);
                let mut struck = Struck::default();
                let mut record = 0;
                while driven.now_ms() < run_ms {
                    let at = driven.now_ms() + TICK_MS;
                    // The test rows hold no ability damage row: the world refuses a landed hit
                    // as no weapon's after the sweep touched the mob, the only target.
                    for result in driven.world.player_swings_due(NOW + at) {
                        let touched = matches!(
                            result,
                            Ok(AttackOutcome::Hit { target, .. }) if target == mob
                        ) || matches!(result, Err(AttackRefusal::NotWeaponAttack));
                        if touched {
                            struck.hits.push(at);
                        } else {
                            struck.others.push((at, result));
                        }
                    }
                    let pressed = presses_ms.iter().any(|press| press / TICK_MS == record);
                    let keys: &[ClientKey] = if pressed { &[Q] } else { &[] };
                    for event in driven.read(keys).events {
                        if matches!(event, AbilityEvent::StrikeCut(_)) {
                            struck.cuts.push(at);
                        }
                    }
                    record += 1;
                }
                struck
            }

            /// What [`struck`] gave, each time ms after the first record.
            #[derive(Debug, Default)]
            struct Struck {
                /// The times of the hits on the mob.
                hits: Vec<u64>,
                /// The times of the strike's cuts.
                cuts: Vec<u64>,
                /// Every other landing of a swing, with its time.
                others: Vec<(u64, Result<AttackOutcome, AttackRefusal>)>,
            }

            /// Whether every gap between two neighbouring `hits` is `step_ms` within one record.
            fn every(hits: &[u64], step_ms: u64) -> bool {
                hits.windows(2)
                    .all(|pair| (pair[1] - pair[0]).abs_diff(step_ms) <= TICK_MS)
            }

            /// Flame Thrower hits each 0.5 s while it channels and not after it ends. Observed
            /// (capture `20261003-132318-223`, press at 254.015 s): direct hits every 0.5 s from
            /// 0.667 s, seven from 254.7 to 257.7 s, none after the channel. The data: 49 damage
            /// clips of the weapon's attach database every 0.5 s from 0.667 s, one key each
            /// (`atk1` to `atk49`). Here a second press at 3.5 s ends the channel (the fragment's
            /// outro transition on the ability's key): its strike is cut at once, while its clips
            /// go on to 24.8 s.
            #[test]
            fn flame_thrower_hits_each_half_second_while_it_channels_and_not_after() {
                const FLAME_THROWER: &str = "Ability_Firestaff_FlameThrower";
                /// The second press that ends the channel; a run long past it.
                const STOP_MS: u64 = 3_500;
                const BURN_RUN_MS: u64 = 8_000;
                /// `CAGE-Damage` clips: the first at 0.667 s, then every 0.5 s.
                const FIRST_HIT_MS: u64 = 667;
                const HIT_STEP_MS: u64 = 500;
                let Struck { hits, cuts, others } =
                    struck(FIRE_STAFF, FLAME_THROWER, &[0, STOP_MS], BURN_RUN_MS);
                let [cut_ms] = cuts[..] else {
                    panic!("one cut: {cuts:?}");
                };
                assert!(
                    (STOP_MS..STOP_MS + HIT_STEP_MS).contains(&cut_ms),
                    "the second press ends it: cut at {cut_ms}"
                );
                let expected = (cut_ms - FIRST_HIT_MS) / HIT_STEP_MS + 1;
                assert_eq!(
                    u64::try_from(hits.len()).expect("count"),
                    expected,
                    "hits at {hits:?}; other landings {others:?}"
                );
                assert!(
                    hits[0].abs_diff(FIRST_HIT_MS) <= 2 * TICK_MS,
                    "first hit {hits:?}"
                );
                assert!(every(&hits, HIT_STEP_MS), "each 0.5 s: {hits:?}");
                assert!(
                    hits.iter().all(|hit| *hit <= cut_ms),
                    "none after the cut at {cut_ms}: {hits:?}"
                );
            }

            /// Wind Chill hits eleven times 0.2 s apart and not after its aim ends. Observed
            /// (capture `20261010-110909-222`, presses at 214.6 s and 485.7 s): eleven hits 0.2 s
            /// apart, flags `0x0001`. The data: the aim fragment's damage clips at 0.067 s, then
            /// every 0.2 s to 2.0 s, a 4 m and a far capsule of one key each step (`Atk1` to
            /// `Atk11`, the last at `[2000, 2000]` ms); the aim moves on to its outro at 2.0 s,
            /// which cuts the strike (`playeractions_ability_icemagic.actionlist`, build
            /// 25810808). The strike's windows count from the aim fragment's start
            /// ([`hit_start_ms`]), so `Atk11` opens in the record whose frame ends the outro's
            /// 2.0 s; the cut of that record stops the sweep at its own time, after `Atk11` opened
            /// (`SimWorld::cut_ability_strike`).
            #[test]
            fn wind_chill_hits_eleven_times_two_tenths_apart_and_not_after() {
                const WIND_CHILL: &str = "IceMagic_WindChill";
                const CHILL_RUN_MS: u64 = 5_000;
                const HITS: usize = 11;
                const HIT_STEP_MS: u64 = 200;
                let Struck { hits, cuts, others } =
                    struck(ICE_GAUNTLET, WIND_CHILL, &[0], CHILL_RUN_MS);
                let [cut_ms] = cuts[..] else {
                    panic!("one cut: {cuts:?}");
                };
                assert_eq!(
                    hits.len(),
                    HITS,
                    "hits at {hits:?}, cut at {cut_ms}; other landings {others:?}"
                );
                // The first step opens 67 ms into the aim, the second at 200 ms.
                assert!(every(&hits[1..], HIT_STEP_MS), "each 0.2 s: {hits:?}");
                assert!(
                    hits.iter().all(|hit| *hit <= cut_ms),
                    "none after the cut at {cut_ms}: {hits:?}"
                );
            }

            /// The ice gauntlet's Ice Storm: the key aims, and the aim's targeting cast spawns
            /// nothing; the key again places the storm (`CastSpellRaycast`), and
            /// `IceMagic_IceStorm_Cast` starts the cooldown and casts it once for its 25 mana.
            /// Live 2026-12-01, before: each aim spawned the storm and took its mana, no cooldown
            /// started, and the second press was refused.
            #[test]
            fn ice_storm_aims_then_places_once_with_its_cooldown() {
                const STORM: &str = "IceMagic_Spell_IceStorm";
                /// `ManaCosts_Player` `IceMagic_IceStorm`.
                const STORM_MANA: f32 = 25.0;
                const ICE_STORM: &str = "IceMagic_IceStorm";
                let storm = weapon_steps(ICE_GAUNTLET, ICE_STORM);
                assert_eq!(spells(&storm.events), [STORM], "events {:?}", storm.events);
                assert!(storm.cooldown(ICE_STORM));
                assert!(
                    about(storm.spent, STORM_MANA),
                    "Ice Storm spent {}",
                    storm.spent
                );
            }

            /// The void gauntlet's Null Chamber casts `VoidGauntlet_NullChamber_AoE` from its
            /// fragment's clip (`player_magicgauntlet_void.adb`, build 25810808), and Scream pays
            /// `VoidGauntlet_Scream` (25) in its fragment.
            #[test]
            fn the_void_gauntlet_abilities_cast_their_clips_and_pay_their_mana() {
                const SCREAM_MANA: f32 = 25.0;
                const NULL_CHAMBER: &str = "Ability_VoidGauntlet_NullChamber";
                const SCREAM: &str = "Ability_VoidGauntlet_Scream";
                let chamber = weapon_steps(VOID_GAUNTLET, NULL_CHAMBER);
                assert!(chamber.cooldown(NULL_CHAMBER));
                let cast = spells(&chamber.events);
                assert!(
                    cast.contains(&"VoidGauntlet_NullChamber_AoE".to_owned()),
                    "{cast:?}"
                );
                let scream = weapon_steps(VOID_GAUNTLET, SCREAM);
                assert!(scream.cooldown(SCREAM));
                assert!(
                    about(scream.spent, SCREAM_MANA),
                    "Scream spent {}",
                    scream.spent
                );
            }

            /// The flail's abilities strike their fragments' hits (`player_flail.adb`: the
            /// `CAGE-Damage` clips of `Ability_Flail_Trip`, `Ability_Flail_Blast`,
            /// `Ability_Flail_Burst` and its follow-up, `Ability_Flail_DefensiveStrike`, and
            /// `Ability_Flail_Slam`, whose fragment holds its standard sphere while Slam is
            /// active).
            #[test]
            fn the_flail_abilities_strike_their_damage_rows() {
                let struck = |ability: &str| {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(FLAIL, &[ability])]);
                    let mut rows = struck_rows(&driven.read(&[Q]).events);
                    for (_, read) in driven.idle_until(RUN_MS) {
                        rows.extend(struck_rows(&read.events));
                    }
                    rows
                };
                assert_eq!(struck("Ability_Flail_Trip"), ["1h_Flail_Ability_Trip"]);
                assert_eq!(struck("Ability_Flail_Blast"), ["1H_Flail_Ability_Blast"]);
                // Burst goes on to its follow-up by a transition clip that needs no second
                // press.
                assert_eq!(
                    struck("Ability_Flail_Burst"),
                    ["1h_Flail_Ability_Burst", "1H_Flail_Ability_Burst_FollowUp"]
                );
                assert_eq!(
                    struck("Ability_Flail_DefensiveStrike"),
                    ["1H_Flail_Ability_DefensiveStrike"]
                );
                assert_eq!(struck("Ability_Flail_Slam"), ["1H_Flail_Ability_Slam"]);
            }

            /// A loaded musket player with `ability` on Q.
            fn musket(ability: &str) -> Driven {
                Driven::new(RETAIL, &[Armed::of(MUSKET, &[ability])])
            }

            /// Shooter's Stance's tap of Q, then a click 0.7 s later, in its aim (which starts
            /// at 333 ms).
            const STANCE: &str = "Ability_Musket_ShootersStance";
            const STANCE_STEPS: [(u64, ClientKey); 2] = [(0, Q), (21, CLICK)];

            /// `playeractions_ability_musket.actionlist`: Shooter's Stance readies, aims, and a
            /// click in the aim shoots and starts its cooldown; then the musket reloads, and the
            /// reload's end takes off `ReloadRequired`.
            #[test]
            fn shooters_stance_aims_and_a_click_shoots_and_starts_its_cooldown() {
                /// `Cooldowns_Player` `Ability_Musket_ShootersStance`: 18 s.
                const STANCE_COOLDOWN_MS: u64 = 18_000;
                const RELOAD_TAG: &str = "ReloadRequired";
                let mut driven = musket(STANCE);
                let mut actions: Vec<String> = Vec::new();
                let mut cooldowns = Vec::new();
                for record in 0..=RUN_MS / TICK_MS {
                    cooldowns.extend(driven.read(&step_keys(&STANCE_STEPS, record)).cooldowns);
                    for (name, _) in driven.playing() {
                        if !actions.contains(&name) {
                            actions.push(name);
                        }
                    }
                }
                for action in [
                    "Musket_ShootersStance_Ready",
                    "Musket_ShootersStance_Aim_SubState",
                    "Musket_ShootersStance_Shoot",
                    "Firearm_Reload_SubState",
                ] {
                    assert!(
                        actions.iter().any(|own| own == action),
                        "{action} in {actions:?}"
                    );
                }
                let [(key, cooldown)] = cooldowns[..] else {
                    panic!("one cooldown: {cooldowns:?}");
                };
                assert_eq!((key, cooldown.ability), (0, lowercase_crc32(STANCE)));
                assert_eq!(
                    cooldown.end_us - cooldown.start_us,
                    STANCE_COOLDOWN_MS * US_PER_MS
                );
                assert!(
                    !driven.tag_on(RELOAD_TAG),
                    "the reload's end takes off {RELOAD_TAG}: {:?}",
                    driven.tags()
                );
            }

            /// `live-20261205g` `c=1910..1911`: Musket Powder Burn plays
            /// `Ability_Musket_LoadChargeShot_UB`, 167 ms long (`OffhandTransition` scope; the
            /// table mined its length as 0 before 2026-12-06): it does not end in the record after
            /// the press, and its load arms `GenericTagC`.
            #[test]
            fn musket_powder_burn_upperbody_holds_load_window_instead_of_ending_on_tick_one() {
                const POWDER_BURN: &str = "Ability_Musket_PowderBurn";
                const ARMED_TAG: &str = "GenericTagC";
                let mut driven = musket(POWDER_BURN);
                let crc = lowercase_crc32(POWDER_BURN);
                let pressed = driven.read(&[Q]);
                assert!(
                    performs(&pressed.events).contains(&(true, crc)),
                    "Powder Burn starts on its press: {:?}",
                    pressed.events
                );
                let next = driven.read(&[]);
                assert!(
                    !performs(&next.events).contains(&(false, crc)),
                    "Powder Burn does not end in the record after its press: {:?}",
                    driven.running()
                );
                let mut armed = false;
                for _ in 0..=RUN_MS / TICK_MS {
                    driven.read(&[]);
                    armed |= driven.tag_on(ARMED_TAG);
                }
                assert!(armed, "Powder Burn arms {ARMED_TAG}");
            }

            /// Live 2026-12-09 14:24:18 UTC (`c=13909..13931`): after Powder Burn armed
            /// `GenericTagC`, the next hip fire shot hit with `MusketAttack_Hipfire`; the player
            /// saw "nothing happen". `player_rifle.adb` (build 25810808) gives the
            /// `[2H_Ranged, GenericTagC]` entry of `Firearm_Shoot_HipFire` the
            /// `Musket_Damage_PowderBurn` row (retail shot entities: ranged attack 299, 858 seen).
            #[test]
            fn a_shot_after_powder_burn_hits_with_the_powder_burn_row() {
                const POWDER_BURN: &str = "Ability_Musket_PowderBurn";
                const ARMED_TAG: &str = "GenericTagC";
                const POWDER_BURN_ROW: &str = "Musket_Damage_PowderBurn";
                const LOAD_ACTIONS: [&str; 2] =
                    ["Musket_PowderBurn", "Musket_PowderBurn_Upperbody"];
                let mut driven = musket(POWDER_BURN);
                driven.read(&[Q]);
                driven.keys_up();
                for _ in 0..=RUN_MS / TICK_MS {
                    if driven.tag_on(ARMED_TAG)
                        && !LOAD_ACTIONS.iter().any(|action| driven.runs(action))
                    {
                        break;
                    }
                    driven.read(&[]);
                }
                assert!(driven.tag_on(ARMED_TAG), "Powder Burn arms {ARMED_TAG}");
                let mut rows: Vec<String> = Vec::new();
                rows.extend(
                    driven
                        .read(&[CLICK])
                        .attacks
                        .into_iter()
                        .map(|attack| attack.damage_row),
                );
                for _ in 0..=RUN_MS / TICK_MS {
                    rows.extend(
                        driven
                            .read(&[])
                            .attacks
                            .into_iter()
                            .map(|attack| attack.damage_row),
                    );
                }
                assert_eq!(
                    rows.first().map(String::as_str),
                    Some(POWDER_BURN_ROW),
                    "{rows:?}"
                );
            }

            /// `playeractions_ability_voidgauntlet.actionlist`: the void blade's start installs
            /// `VoidGauntlet_Blade_Active`, which sets `TEMP_WeaponMaster` while the blade is out
            /// (the client plays the `..._TEMP_WeaponMaster` moves then). Live 2026-12-03
            /// 18:45:53 UTC: the client played them and ours sent the plain moves, and the client
            /// took them over. A swap to the flail of the second weapon key takes the tag off with
            /// the blade (the key draws the flail after the record's lists ran: the record after
            /// it runs the flail's).
            #[test]
            fn the_void_blade_sets_its_weapon_master_tag_while_it_is_out() {
                const BLADE: &str = "Ability_VoidGauntlet_VoidBlade";
                const BLADE_ACTIVE: &str = "VoidGauntlet_Blade_Active";
                const BLADE_TAG: &str = "TEMP_WeaponMaster";
                /// A second after the press: the blade is out.
                const OUT_MS: u64 = 1_000;
                let mut driven = Driven::new(
                    RETAIL,
                    &[Armed::of(VOID_GAUNTLET, &[BLADE]), Armed::of(FLAIL, &[])],
                );
                driven.read(&[Q]);
                let mut active = false;
                while driven.now_ms() < OUT_MS {
                    driven.read(&[]);
                    active |= driven.runs(BLADE_ACTIVE);
                }
                assert!(active, "{:?}", driven.running());
                assert!(driven.tag_on(BLADE_TAG), "{:?}", driven.tags());
                driven.read(&[WEAPON_2]);
                driven.read(&[]);
                assert!(
                    !driven.tag_on(BLADE_TAG),
                    "the tag goes with the blade: {:?} with {:?}",
                    driven.tags(),
                    driven.running()
                );
            }

            /// `VoidGauntlet_Blade_Active` ends only when `VoidGauntlet` or `TEMP_WeaponMaster`
            /// goes, and `VoidGauntlet_Blade_Stop` starts at a second press, at a sheathe, or
            /// when the blade is not out and no attack plays. The blade stays out through light
            /// and heavy attacks and a still stand, and the second press puts it away.
            #[test]
            fn the_void_blade_stays_out_through_attacks_until_its_second_press() {
                const BLADE: &str = "Ability_VoidGauntlet_VoidBlade";
                const BLADE_ACTIVE: &str = "VoidGauntlet_Blade_Active";
                const BLADE_STOP: &str = "VoidGauntlet_Blade_Stop";
                /// A second after the press: the blade is out.
                const OUT_MS: u64 = 1_000;
                /// The records of a light attack, and of a still stand after one.
                const LIGHT_RECORDS: usize = 30;
                /// The records the attack key stays down for a heavy attack.
                const HEAVY_HOLD_RECORDS: usize = 30;
                /// The ability's cooldown (10 s) and more: a press after it is a second press.
                const STAND_MS: u64 = 12_000;
                let mut driven = Driven::new(RETAIL, &[Armed::of(VOID_GAUNTLET, &[BLADE])]);
                driven.read(&[Q]);
                driven.idle_until(OUT_MS);
                assert!(driven.runs(BLADE_ACTIVE), "out: {:?}", driven.running());
                for _ in 0..2 {
                    driven.read(&[CLICK]);
                    for _ in 0..LIGHT_RECORDS {
                        driven.read(&[]);
                        assert!(driven.runs(BLADE_ACTIVE), "light: {:?}", driven.running());
                    }
                }
                driven.keys_up();
                driven.hold(CLICK);
                for _ in 0..HEAVY_HOLD_RECORDS {
                    driven.read(&[]);
                }
                driven.let_go(CLICK);
                for _ in 0..LIGHT_RECORDS {
                    driven.read(&[]);
                    assert!(driven.runs(BLADE_ACTIVE), "heavy: {:?}", driven.running());
                }
                let stand_ms = driven.now_ms() + STAND_MS;
                driven.idle_until(stand_ms);
                assert!(driven.runs(BLADE_ACTIVE), "stand: {:?}", driven.running());
                driven.read(&[Q]);
                let mut stopped = driven.runs(BLADE_STOP);
                for _ in 0..LIGHT_RECORDS {
                    driven.read(&[]);
                    stopped |= driven.runs(BLADE_STOP);
                }
                assert!(stopped, "second press: {:?}", driven.running());
                assert!(!driven.runs(BLADE_ACTIVE), "{:?}", driven.running());
            }

            /// With the void blade out, each light attack swings the blade at the mob in front:
            /// the action lists play `VoidGauntlet_Blade_Attack_Light_C1` to `_C3` in place of
            /// the gauntlet's bolt (a Discord report: only the blade's first hit did damage).
            #[test]
            fn each_void_blade_light_attack_swings_at_the_mob() {
                const BLADE: &str = "Ability_VoidGauntlet_VoidBlade";
                const BLADE_ACTIVE: &str = "VoidGauntlet_Blade_Active";
                /// A second after the press: the blade is out.
                const OUT_MS: u64 = 1_000;
                /// A tap and the records until the next one.
                const TAP_RECORDS: usize = 20;
                const TAPS: usize = 3;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven =
                        Driven::facing_mob(RETAIL, &[Armed::of(VOID_GAUNTLET, &[BLADE])]);
                    driven.device = device;
                    let mob = mob_entity(0);
                    driven.read(&[Q]);
                    driven.idle_until(OUT_MS);
                    assert!(
                        driven.runs(BLADE_ACTIVE),
                        "{device:?} out: {:?}",
                        driven.running()
                    );
                    let (mut swings, mut touches, mut played) = (Vec::new(), 0, Vec::new());
                    for _ in 0..TAPS {
                        for record in 0..TAP_RECORDS {
                            let at = driven.now_ms() + TICK_MS;
                            for result in driven.world.player_swings_due(NOW + at) {
                                // The test rows hold no blade damage row: a landed hit is
                                // refused as no weapon's after it touched the mob, the only
                                // target.
                                if matches!(result, Ok(AttackOutcome::Hit { target, .. }) if target == mob)
                                    || matches!(result, Err(AttackRefusal::NotWeaponAttack))
                                {
                                    touches += 1;
                                }
                            }
                            let keys: &[ClientKey] = if record == 0 { &[CLICK] } else { &[] };
                            swings.extend(driven.read(keys).swings);
                            played.extend(
                                driven
                                    .running()
                                    .into_iter()
                                    .filter(|action| action.contains("Blade_Attack")),
                            );
                        }
                    }
                    played.dedup();
                    assert_eq!(
                        swings.len(),
                        TAPS,
                        "{device:?}: {swings:?}, played {played:?}"
                    );
                    assert_eq!(touches, TAPS, "{device:?}: {swings:?}, played {played:?}");
                }
            }

            /// With the void blade out, a held attack key swings the blade's heavy attack at the
            /// mob in front (`VoidGauntlet_Blade_Attack_Heavy`), on keys and on a game pad.
            #[test]
            fn a_void_blade_heavy_attack_swings_at_the_mob() {
                const BLADE: &str = "Ability_VoidGauntlet_VoidBlade";
                const BLADE_ACTIVE: &str = "VoidGauntlet_Blade_Active";
                const BLADE_HEAVY: &str = "VoidGauntlet_Blade_Attack_Heavy";
                /// A second after the press: the blade is out.
                const OUT_MS: u64 = 1_000;
                /// The records the attack key stays down, and the records after its release.
                const HEAVY_HOLD_RECORDS: usize = 30;
                const AFTER_RECORDS: usize = 30;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven =
                        Driven::facing_mob(RETAIL, &[Armed::of(VOID_GAUNTLET, &[BLADE])]);
                    driven.device = device;
                    let mob = mob_entity(0);
                    driven.read(&[Q]);
                    driven.idle_until(OUT_MS);
                    assert!(
                        driven.runs(BLADE_ACTIVE),
                        "{device:?} out: {:?}",
                        driven.running()
                    );
                    driven.keys_up();
                    driven.hold(CLICK);
                    let (mut swings, mut touches, mut heavy) = (Vec::new(), 0, false);
                    for record in 0..HEAVY_HOLD_RECORDS + AFTER_RECORDS {
                        if record == HEAVY_HOLD_RECORDS {
                            driven.let_go(CLICK);
                        }
                        let at = driven.now_ms() + TICK_MS;
                        for result in driven.world.player_swings_due(NOW + at) {
                            // The test rows hold no blade damage row: a landed hit is refused as
                            // no weapon's after it touched the mob, the only target.
                            if matches!(result, Ok(AttackOutcome::Hit { target, .. }) if target == mob)
                                || matches!(result, Err(AttackRefusal::NotWeaponAttack))
                            {
                                touches += 1;
                            }
                        }
                        swings.extend(driven.read(&[]).swings);
                        heavy |= driven.runs(BLADE_HEAVY);
                    }
                    assert!(heavy, "{device:?}: the heavy plays");
                    assert!(!swings.is_empty(), "{device:?}: the heavy swings");
                    assert_eq!(touches, swings.len(), "{device:?}: {swings:?}");
                }
            }

            /// Flame Thrower's loop sets `ForceStrafeNav` from its start
            /// (`playeractions_ability_firemagic` `Ability_Fire_Staff_FlameThrower`): while it
            /// runs, its player moves in the strafe.
            #[test]
            fn flame_thrower_holds_the_moves_in_the_strafe_while_it_burns() {
                const FLAME_THROWER: &str = "Ability_Firestaff_FlameThrower";
                /// A second after the press: the loop burns.
                const BURN_MS: u64 = 1_000;
                let mut driven = Driven::new(RETAIL, &[Armed::of(FIRE_STAFF, &[FLAME_THROWER])]);
                driven.read(&[]);
                assert!(!driven.run().strafes(), "no strafe before the press");
                driven.read(&[Q]);
                driven.idle_until(BURN_MS);
                assert!(driven.run().strafes(), "the burning loop holds the strafe");
            }

            /// The first hit that `events` strike.
            fn first_strike(events: Vec<AbilityEvent>) -> Option<BasicAttack> {
                events.into_iter().find_map(|event| match event {
                    AbilityEvent::Strike { attack, .. } => Some(*attack),
                    _ => None,
                })
            }

            /// `player_axe.adb`: Rending Throw throws the hatchet by its fragment's
            /// `CAGE-RangedAttack` clip (`QuickThrow`, `Hatchet_Damage_RendingThrow`, 0.2 s), a
            /// projectile of the weapon's `BaseHatchetAmmo`. Live 2026-12-03 18:47:57 UTC: ours
            /// started the cooldown and threw nothing (the build found no ammo for `AmmoType`
            /// `Thrown`).
            #[test]
            fn rending_throw_throws_the_hatchet_as_a_projectile() {
                const THROW: &str = "Ability_Hatchet_RendingThrow";
                const THROW_ROW: &str = "Hatchet_Damage_RendingThrow";
                const THROW_RUN_MS: u64 = 660;
                let mut driven = Driven::new(RETAIL, &[Armed::of(HATCHET, &[THROW])]);
                let mut events = driven.read(&[Q]).events;
                for (_, read) in driven.idle_until(THROW_RUN_MS) {
                    events.extend(read.events);
                }
                let thrown = first_strike(events).expect("a strike");
                assert_eq!(thrown.damage_row, THROW_ROW);
                assert!(
                    matches!(thrown.hit, AttackHit::Projectile { .. }),
                    "{:?}",
                    thrown.hit
                );
            }

            /// The hatchet's aimed throw (`playeractions_ability_hatchet.actionlist`): the right
            /// button held starts `Hatchet_AimThrow_SubState` (`Throw_ReadyWeapon_UpperBody`) when
            /// the player holds `Passive_Hatchet_ThrowingAxe_AimedThrow`; a click from 467 ms into
            /// the ready moves it on to `Hatchet_AimThrow_FullBody` (`player_axe.adb`:
            /// `Throw_Primary_Upperbody`'s `CAGE-RangedAttack`, `Hatchet_Damage_AimedThrow`), a
            /// projectile of the weapon's `BaseHatchetAmmo`. Without the point the button starts
            /// no aim and the click throws nothing (the client blocks).
            #[test]
            fn the_aimed_throw_throws_the_hatchet_with_its_point_and_not_without() {
                const AIMED_THROW: &str = "Passive_Hatchet_ThrowingAxe_AimedThrow";
                const THROW_ROW: &str = "Hatchet_Damage_AimedThrow";
                const AIM_RECORDS: u64 = 60;
                let throws = |held: &[&str]| {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(HATCHET, &[]).holding(held)]);
                    driven.hold(RIGHT_BUTTON);
                    let mut events = Vec::new();
                    for record in 0..=AIM_RECORDS {
                        let keys: &[ClientKey] = if record == CLICK_RECORD {
                            &[CLICK]
                        } else {
                            &[]
                        };
                        events.extend(driven.read(keys).events);
                    }
                    first_strike(events)
                };
                let thrown = throws(&[AIMED_THROW]).expect("the aimed throw");
                assert_eq!(thrown.damage_row, THROW_ROW);
                assert!(
                    matches!(thrown.hit, AttackHit::Projectile { .. }),
                    "{:?}",
                    thrown.hit
                );
                assert!(throws(&[]).is_none(), "no point, no throw");
            }

            /// Live 2026-12-12 02:47:53 UTC (records 21237, 21260 and 21278): a player stood on
            /// a road after a sprint, with the road boost on, and opened the inventory. The client
            /// started its inventory turn (`Inventory_UpperBody_Turn`, 2773) on the key's record;
            /// ours started no inventory action, and the client took our state and closed the
            /// screen. The road boost ran at each of those keys, not at the good open (record
            /// 21355), but it does not hold the inventory back: the place did (the standing
            /// capsule did not fit there, `IfCanResizeCharacterController`). The inventory starts
            /// on its key's record while the road boost runs, with keyboard and controller.
            #[test]
            fn the_inventory_opens_on_a_road_with_keyboard_and_controller() {
                const ROAD_BOOST: &str = "Traversal_Road_Sprint_Speed_Boost";
                const INVENTORY: &str = "Inventory_UI";
                const INVENTORY_TURN: &str = "Inventory_UpperBody";
                /// The record of the key (live record 21237).
                const TOGGLE: &str = "toggleInventoryWindow";
                /// The record after the key (live record 21238): the screen is open.
                const SCREEN_OPEN: [&str; 2] = ["PlayerActionMapDisabled", "Player_LoadoutOpen"];
                /// The inputs that are on in every live record of a standing player.
                const STANDING: [&str; 3] = [
                    "Stop_Committed_Interaction",
                    "Test_AlwaysTrue",
                    "Stop_Gathering",
                ];
                /// Past the road boost's sprint time on a road (`Sprint_TravelMode` 3 s).
                const SPRINT_RECORDS: usize = 110;
                /// The records the player stands before the key (live: the boost ran 0.1 to
                /// 0.4 s before each key).
                const STAND_RECORDS: usize = 6;
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                let table =
                    PlayerAbilities::load(&nw_content::layout::repo_layout()).expect("abilities");
                let numbers = |names: &[&str]| -> Vec<u32> {
                    names
                        .iter()
                        .chain(STANDING.iter())
                        .map(|name| {
                            table
                                .input_number(name)
                                .unwrap_or_else(|| panic!("no input {name}"))
                        })
                        .collect()
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                    let feet = driven
                        .world
                        .world
                        .get::<Body>(driven.entity)
                        .expect("body")
                        .motion
                        .position();
                    driven.world.ground = Arc::new(nw_sim_core::test_support::FlatRoad(feet.z));
                    driven.device = device;
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt(FORWARD_STICK),
                    }
                    for _ in 0..SPRINT_RECORDS {
                        driven.read(&[]);
                    }
                    driven.let_go(ClientKey::Forward);
                    driven.stick = None;
                    for _ in 0..STAND_RECORDS {
                        driven.raw_step(&numbers(&[]), TICK_MS);
                    }
                    assert!(
                        driven.runs(ROAD_BOOST),
                        "{device:?}: {:?}",
                        driven.running()
                    );
                    driven.raw_step(&numbers(&[TOGGLE]), TICK_MS);
                    assert!(driven.runs(INVENTORY), "{device:?}: {:?}", driven.running());
                    assert!(
                        driven.runs(INVENTORY_TURN),
                        "{device:?}: {:?}",
                        driven.running()
                    );
                    driven.raw_step(&numbers(&SCREEN_OPEN), TICK_MS);
                    assert!(driven.runs(INVENTORY), "{device:?}: {:?}", driven.running());
                }
            }

            /// The road boost's speed comes with the runner's `Traversal_Road_Sprint_Speed_Boost`,
            /// 3 s of `Sprint_TravelMode` after the sprint that follows a roll. Live (local bot on
            /// the retail bow window `Playthrough_Part_06`, 2026-12-16): ours ran at the road
            /// speed (0.209 m a record) from d654, 16 records before the runner's boost held
            /// (d670); the body counted its sprint time across the roll. Retail: 0.18 m a record
            /// until d670, the road speed from d671. With a drawn bow and a sword, with keyboard
            /// and controller.
            #[test]
            fn the_road_speed_after_a_roll_waits_for_the_runner_s_boost_with_keyboard_and_controller()
             {
                const ROAD_BOOST: &str = "Traversal_Road_Sprint_Speed_Boost";
                const DODGE: &str = "Dodge";
                const DODGE_ROLL: &str = "Dodge:Dodge_Roll_Fast[";
                /// Records of sprint before the roll: less than the boost's 3 s.
                const SPRINT_RECORDS: usize = 30;
                /// Records after the roll, past the boost's 3 s of sprint after it.
                const AFTER_ROLL_RECORDS: usize = 120;
                /// The plain sprint speed, m/s, with room for the client frame's rounding: the
                /// checks start once the roll's own speed has come down to it.
                const SPRINT_MAX_MPS: f32 = nw_sim_core::character::SPRINT_SPEED_MPS + 0.05;
                /// The road speed, m/s (`SprintSpeedMod` 0.15), with the same room.
                const ROAD_MIN_MPS: f32 = nw_sim_core::character::SPRINT_SPEED_MPS
                    * (1.0 + nw_sim_core::character::ROAD_SPRINT_SPEED_MOD)
                    - 0.05;
                /// Records the speed may take to reach the road speed once the boost runs.
                const BOOST_RAMP_RECORDS: usize = 4;
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                for weapon in [BOW, SWORD] {
                    for device in [InputDevice::Keys, InputDevice::Pad] {
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        driven.frame_s = CLIENT_FRAME_S;
                        driven.device = device;
                        let feet = driven.place();
                        driven.world.ground = Arc::new(nw_sim_core::test_support::FlatRoad(feet.z));
                        driven
                            .world
                            .world
                            .get_mut::<Player>(driven.entity)
                            .expect("player")
                            .tracked
                            .set_equip_load(nw_sim_core::equip_load::EquipLoad::Fast);
                        match device {
                            InputDevice::Keys => driven.hold(ClientKey::Forward),
                            _ => driven.tilt(FORWARD_STICK),
                        }
                        for _ in 0..SPRINT_RECORDS {
                            driven.read(&[]);
                        }
                        driven.read(&[ClientKey::Dodge]);
                        assert!(
                            driven
                                .running()
                                .iter()
                                .any(|own| own.starts_with(DODGE_ROLL)),
                            "{device:?}: {:?}",
                            driven.running()
                        );
                        let mut last = driven.place();
                        let mut boost_records = None;
                        let mut settled = false;
                        for record in 0..AFTER_ROLL_RECORDS {
                            driven.read(&[]);
                            let now = driven.place();
                            let speed = (now.x - last.x).hypot(now.y - last.y) / CLIENT_FRAME_S;
                            last = now;
                            settled |= !driven.runs(DODGE) && speed <= SPRINT_MAX_MPS;
                            if !settled {
                                continue;
                            }
                            if driven.runs(ROAD_BOOST) {
                                boost_records.get_or_insert(record);
                            }
                            match boost_records {
                                None if speed > ROAD_MIN_MPS => panic!(
                                    "{device:?} {}: the road speed {speed} at record {record} \
                                     after the roll, before the runner's boost",
                                    weapon.item_class
                                ),
                                Some(first) if record >= first + BOOST_RAMP_RECORDS => {
                                    assert!(
                                        speed > ROAD_MIN_MPS,
                                        "{device:?} {}: {speed} at record {record}",
                                        weapon.item_class
                                    );
                                }
                                _ => {}
                            }
                        }
                        assert!(
                            boost_records.is_some(),
                            "{device:?} {}: no boost",
                            weapon.item_class
                        );
                    }
                }
            }

            /// The body stands while the runner plays `Idle` on its base layer, keys held or not
            /// ([`nw_sim_core::character::Character::set_base_idle`]). With no move block the
            /// runner leaves `Idle` in the record the move key first comes in, with the move
            /// action of the key, so that rule never stands a body for a record: walk, run (a
            /// drawn bow sprints), the sprint start of a sheathed body and a move during a bow
            /// draw, with keyboard and controller (the walk with the keyboard's walk key only).
            #[test]
            fn a_move_key_leaves_idle_in_its_first_record_with_keyboard_and_controller() {
                const IDLE: &str = "Idle";
                const NAV_START: &str = "Nav_Start";
                const SPRINT_START: &str = "Sprint_Start";
                /// Records at rest before the key: the runner settles in `Idle`.
                const SETTLE_RECORDS: usize = 30;
                /// Records of a held left button before the move key: the bow draws.
                const DRAW_RECORDS: usize = 6;
                /// Records with the move key that are checked.
                const MOVE_RECORDS: usize = 4;
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                #[derive(Clone, Copy, Debug)]
                enum Start {
                    Walk,
                    Run,
                    Sprint,
                    DuringDraw,
                }
                let cases = [
                    (InputDevice::Keys, Start::Walk, NAV_START),
                    (InputDevice::Keys, Start::Run, SPRINT_START),
                    (InputDevice::Keys, Start::Sprint, SPRINT_START),
                    (InputDevice::Keys, Start::DuringDraw, NAV_START),
                    (InputDevice::Pad, Start::Run, SPRINT_START),
                    (InputDevice::Pad, Start::Sprint, SPRINT_START),
                    (InputDevice::Pad, Start::DuringDraw, NAV_START),
                ];
                for (device, start, action) in cases {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                    if matches!(start, Start::Sprint) {
                        driven.put_away();
                    }
                    for _ in 0..SETTLE_RECORDS {
                        driven.read(&[]);
                    }
                    if matches!(start, Start::DuringDraw) {
                        driven.hold(CLICK);
                        for _ in 0..DRAW_RECORDS {
                            driven.read(&[]);
                        }
                    }
                    assert!(
                        driven.runs(IDLE),
                        "{device:?} {start:?}: before the key: {:?}",
                        driven.running()
                    );
                    let before = driven.place();
                    match (device, start) {
                        (InputDevice::Keys, Start::Walk) => {
                            driven.hold(ClientKey::Walk);
                            driven.hold(ClientKey::Forward);
                        }
                        (InputDevice::Keys, _) => driven.hold(ClientKey::Forward),
                        _ => driven.tilt(FORWARD_STICK),
                    }
                    for record in 0..MOVE_RECORDS {
                        driven.read(&[]);
                        assert!(
                            !driven.runs(IDLE) && driven.runs(action),
                            "{device:?} {start:?}: record {record} with the key runs {action}, \
                             not Idle: {:?}",
                            driven.running()
                        );
                    }
                    assert!(
                        before.horizontal_distance(driven.place()) > 0.0,
                        "{device:?} {start:?}: the key moves the body"
                    );
                }
            }

            /// Live 2026-12-12 19:44:43 UTC (records 49307 to 49324): a player ran forward and
            /// opened the inventory for 0.46 s with the forward key held. Ours stood the body in
            /// each record of the open screen, for the running inventory's
            /// `AnimationDrivenMotion` entry on the upper-body clip's layer
            /// ([`nw_sim_core::cage_runner::CageRunner::body_motion`]), while the client ran on
            /// (local live 2026-12-10 15:26:29 UTC), and the client was pulled back after the
            /// close. The body runs on at its pace through the open screen, with keyboard and
            /// controller.
            #[test]
            fn an_open_inventory_keeps_a_running_body_at_its_pace_with_keyboard_and_controller() {
                const INVENTORY_TURN: &str = "Inventory_UpperBody";
                /// The inventory key's record, then the records of the open screen.
                const KEY: [&str; 1] = ["toggleInventoryWindow"];
                const OPEN: [&str; 2] = ["PlayerActionMapDisabled", "Player_LoadoutOpen"];
                /// Past the run's start to its full pace.
                const RUN_RECORDS: usize = 60;
                /// The screen is open 0.46 s (live: 14 records).
                const OPEN_RECORDS: usize = 14;
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                /// How much slower than its pace the body may step, as a share of it.
                const PACE_SHARE: f32 = 0.1;
                let table =
                    PlayerAbilities::load(&nw_content::layout::repo_layout()).expect("abilities");
                let numbers = |names: &[&str]| -> Vec<u32> {
                    names
                        .iter()
                        .map(|name| {
                            table
                                .input_number(name)
                                .unwrap_or_else(|| panic!("no input {name}"))
                        })
                        .collect()
                };
                let feet = |driven: &Driven| {
                    driven
                        .world
                        .world
                        .get::<Body>(driven.entity)
                        .expect("body")
                        .motion
                        .position()
                };
                let ground_m = |from: Position, to: Position| (to.x - from.x).hypot(to.y - from.y);
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                    driven.device = device;
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt(FORWARD_STICK),
                    }
                    for _ in 0..RUN_RECORDS {
                        driven.read(&[]);
                    }
                    let before = feet(&driven);
                    driven.read(&[]);
                    let pace_m = ground_m(before, feet(&driven));
                    assert!(pace_m > 0.0, "{device:?}: it runs");
                    let mut steps = Vec::new();
                    for inputs in std::iter::once(&KEY[..]).chain([&OPEN[..]; OPEN_RECORDS]) {
                        let from = feet(&driven);
                        driven.read_with(&numbers(inputs));
                        steps.push(ground_m(from, feet(&driven)));
                    }
                    assert!(
                        driven.runs(INVENTORY_TURN),
                        "{device:?}: {:?}",
                        driven.running()
                    );
                    assert!(
                        steps
                            .iter()
                            .all(|step| *step >= pace_m * (1.0 - PACE_SHARE)),
                        "{device:?}: it runs on at its pace {pace_m}: {steps:?}"
                    );
                }
            }

            /// Live 2026-12-08 10:42:09 UTC (a hatchet, records 827 and 828): with the forward key
            /// held the client ended its sprint (`Sprint_1H_Melee`, 1566) in the record after the
            /// aim started and played the aim strafe (3176); ours sprinted on and took the client
            /// over 65 times. A sprinting player who holds the right button stops sprinting as the
            /// aim starts and goes on in the aim strafe, with keyboard and controller.
            #[test]
            fn a_sprint_ends_as_the_hatchet_aim_starts_with_keyboard_and_controller() {
                const AIMED_THROW: &str = "Passive_Hatchet_ThrowingAxe_AimedThrow";
                const SPRINT: &str = "Sprint";
                const AIM: &str = "Hatchet_AimThrow_SubState";
                const SPRINT_RECORDS: usize = 90;
                /// The aim starts in the first record of the button and ends the sprint in the
                /// next (the client's records 827 and 828).
                const AIM_RECORDS: usize = 2;
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven =
                        Driven::new(RETAIL, &[Armed::of(HATCHET, &[]).holding(&[AIMED_THROW])]);
                    driven.device = device;
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt(FORWARD_STICK),
                    }
                    for _ in 0..SPRINT_RECORDS {
                        driven.read(&[]);
                    }
                    assert!(driven.runs(SPRINT), "{device:?}: {:?}", driven.running());
                    driven.hold(RIGHT_BUTTON);
                    for _ in 0..AIM_RECORDS {
                        driven.read(&[]);
                    }
                    assert!(driven.runs(AIM), "{device:?}: {:?}", driven.running());
                    assert!(!driven.runs(SPRINT), "{device:?}: {:?}", driven.running());
                }
            }

            /// A dodge out of a sprint with the forward way held goes back to `Sprint` in the
            /// record after the roll's `CanTransition` mark, which starts at 500 ms: a whole 15
            /// client frames. Observed (live 2026-12-08 10:43:56 to 10:48:15 UTC, 9 light and
            /// medium dodges of `Dodge_Roll`, sequences 4840 and 4888; live 19:42 to 21:22 UTC,
            /// 40 of 41 dodges of 8 sequences into `Sprint` or `Strafe`): each time the client
            /// started the move 15 records after the dodge's record; ours, 14. The mark is read
            /// with the clips of the record before ([`nw_sim_core::cage_runner`] marker timing),
            /// in the client's own frame time.
            #[test]
            fn a_sprint_after_a_dodge_starts_fifteen_records_after_it_with_keyboard_and_controller()
            {
                const SPRINT_RECORDS: usize = 30;
                /// The live records from the dodge's to the sprint's.
                const DODGE_RECORDS: usize = 15;
                const DODGE_ROLL: &str = "Dodge:Dodge_Roll[";
                const SPRINT: &str = "Sprint";
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt(FORWARD_STICK),
                    }
                    for _ in 0..SPRINT_RECORDS {
                        driven.read(&[]);
                    }
                    driven.read(&[ClientKey::Dodge]);
                    let rolls = |driven: &Driven| {
                        driven
                            .running()
                            .iter()
                            .any(|own| own.starts_with(DODGE_ROLL))
                    };
                    assert!(rolls(&driven), "{device:?}: {:?}", driven.running());
                    let mut records = 0;
                    while !driven.runs(SPRINT) && records <= DODGE_RECORDS {
                        driven.read(&[]);
                        records += 1;
                    }
                    assert_eq!(records, DODGE_RECORDS, "{device:?}: {:?}", driven.running());
                }
            }

            /// A dodge with no move key held ends at the roll's `CanTransition` mark (500 ms, 15
            /// client frames) and the body stands in `Idle`, with keyboard and controller
            /// ([`nw_sim_core::cage_runner`] roll actions). Observed (1,252 retail ledgers):
            /// 16,655 of 21,552 rolls ended at 15 records. Live 2026-12-18 02:35:48 UTC: ours
            /// played the back roll on until a key press and the client was taken over.
            #[test]
            fn a_dodge_with_no_key_ends_at_its_transition_mark_with_keyboard_and_controller() {
                const STAND_RECORDS: usize = 30;
                /// The records from the dodge's to the first with no roll (500 ms of frames).
                const DODGE_RECORDS: usize = 15;
                const DODGE: &str = "Dodge";
                const IDLE: &str = "Idle";
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    for _ in 0..STAND_RECORDS {
                        driven.read(&[]);
                    }
                    driven.read(&[ClientKey::Dodge]);
                    assert!(driven.runs(DODGE), "{device:?}: {:?}", driven.running());
                    let mut records = 0;
                    while driven.runs(DODGE) && records <= DODGE_RECORDS {
                        driven.read(&[]);
                        records += 1;
                    }
                    assert_eq!(records, DODGE_RECORDS, "{device:?}: {:?}", driven.running());
                    assert!(driven.runs(IDLE), "{device:?}: {:?}", driven.running());
                }
            }

            /// A forward dodge roll at a mob stops at its capsule, as the client's
            /// (`AICharacterCollider_*` filters block the player's), and does not go past it.
            #[test]
            fn a_dodge_roll_into_a_mob_stops_at_its_capsule() {
                const ROLL_RECORDS: usize = 30;
                /// How far the push-out may leave the capsules overlapped, m.
                const OVERLAP_SLACK_M: f32 = 0.05;
                const DODGE_ROLL: &str = "Dodge:Dodge_Roll[";
                let mut driven = Driven::facing_mob(RETAIL, &[Armed::of(SWORD, &[])]);
                let mob = crate::mobs::mob_entity(0);
                let mob_at = driven.world.mobs.get(mob).expect("the mob").position;
                let touching = driven.world.mobs.capsule(mob).radius_m
                    + nw_sim_core::character::PLAYER_RADIUS_M;
                driven.hold(ClientKey::Forward);
                driven.read(&[ClientKey::Dodge]);
                assert!(
                    driven
                        .running()
                        .iter()
                        .any(|own| own.starts_with(DODGE_ROLL)),
                    "{:?}",
                    driven.running()
                );
                let place = |driven: &Driven| {
                    driven
                        .world
                        .world
                        .get::<Body>(driven.entity)
                        .expect("body")
                        .motion
                        .position()
                };
                let mut closest = f32::INFINITY;
                for _ in 0..ROLL_RECORDS {
                    driven.read(&[]);
                    closest = closest.min(place(&driven).horizontal_distance(mob_at));
                }
                assert!(
                    closest > touching - OVERLAP_SLACK_M,
                    "closest {closest} m, touching {touching} m"
                );
                assert!(place(&driven).x > mob_at.x, "not past the mob");
            }

            /// The roll of each equip load (`ActionConditionEquipLoadCategory`,
            /// `playeractions_dodge.actionlist`, build 25810808, Observed): its fragment and the
            /// `MotionMultiplier` of its translation entry (`FastRoll_Translation`,
            /// `Roll_Translation`, `SlowRoll_Translation`).
            const ROLLS: [(nw_sim_core::equip_load::EquipLoad, &str, f32); 3] = [
                (
                    nw_sim_core::equip_load::EquipLoad::Fast,
                    "Dodge_Roll_Fast",
                    1.15,
                ),
                (
                    nw_sim_core::equip_load::EquipLoad::Normal,
                    "Dodge_Roll",
                    1.28,
                ),
                (
                    nw_sim_core::equip_load::EquipLoad::Slow,
                    "Dodge_Roll_Slow",
                    1.43,
                ),
            ];
            /// The end of the `Dodge_Roll*_Translation` markers that hold the translation
            /// entries, ms (Observed, every standing roll fragment).
            const TRANSLATION_END_MS: f32 = 567.0;
            /// The `CanTransition` mark of every standing roll fragment, ms (Observed).
            const CAN_TRANSITION_MS: f32 = 500.0;
            /// The record time of a client at 30 frames a second, ms.
            const CLIENT_FRAME_MS: f32 = CLIENT_FRAME_S * 1_000.0;
            /// How far the body may be from the roll's root distance, m: the records end on the
            /// client's frames, not on the marks.
            const ROLL_SLACK_M: f32 = 0.03;

            /// The record of a client at 30 frames a second that ends at `at_ms` after the start
            /// of the first (the press record is record 1).
            fn record_at(at_ms: f32) -> usize {
                // A record count of a few seconds.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let record = (at_ms / CLIENT_FRAME_MS).round() as usize;
                record
            }

            /// Rolls a sword player of equip load `load` with the dodge key, with `held` held
            /// (none: no input), and gives the horizontal distance from the place before the press
            /// after each record while the `Dodge` action runs and after the record it ends in,
            /// and the root of the played roll fragment `fragment`.
            fn roll_records(
                load: nw_sim_core::equip_load::EquipLoad,
                fragment: &str,
                held: Option<ClientKey>,
            ) -> (Vec<f32>, nw_content::player_attacks::AttackMotion) {
                const MOST_RECORDS: usize = 60;
                let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                driven.frame_s = CLIENT_FRAME_S;
                driven
                    .world
                    .world
                    .get_mut::<Player>(driven.entity)
                    .expect("player")
                    .tracked
                    .set_equip_load(load);
                if let Some(key) = held {
                    driven.hold(key);
                }
                let place = |driven: &Driven| {
                    driven
                        .world
                        .world
                        .get::<Body>(driven.entity)
                        .expect("body")
                        .motion
                        .position()
                };
                let start = place(&driven);
                driven.read(&[ClientKey::Dodge]);
                let played = format!("Dodge:{fragment}[");
                assert!(
                    driven.running().iter().any(|own| own.starts_with(&played)),
                    "{load:?}: {:?}",
                    driven.running()
                );
                let tags: Vec<String> = driven
                    .state()
                    .tags()
                    .iter()
                    .map(|tag| tag.to_ascii_lowercase())
                    .collect();
                let root = driven
                    .runner()
                    .cage()
                    .fragment_roots
                    .iter()
                    .filter(|root| root.fragment.eq_ignore_ascii_case(fragment))
                    .filter(|root| {
                        root.tags
                            .iter()
                            .all(|tag| tags.contains(&tag.to_ascii_lowercase()))
                    })
                    .max_by_key(|root| root.tags.len())
                    .expect("the roll's root")
                    .motion
                    .clone();
                let mut distances = vec![place(&driven).horizontal_distance(start)];
                while driven.runs("Dodge") && distances.len() < MOST_RECORDS {
                    driven.read(&[]);
                    distances.push(place(&driven).horizontal_distance(start));
                }
                (distances, root)
            }

            /// The distance of a roll of root `root` and translation multiplier `multiplier` at
            /// `at_ms`, up to the end of the translation marks: the root times the multiplier.
            fn translated_distance(
                root: &nw_content::player_attacks::AttackMotion,
                multiplier: f32,
                at_ms: f32,
            ) -> f32 {
                let [right, forward] = root.offset_at(at_ms.min(TRANSLATION_END_MS));
                right.hypot(forward) * multiplier
            }

            /// A roll with no input goes back (the `Set Nav Direction` default, `BackNav`) its
            /// clip's root times the equip load's translation multiplier while the
            /// `Dodge_Roll*_Translation` marks hold, 0 to 567 ms
            /// (`playeractions_dodge.actionlist`, build 25810808): 0.5 s into the roll.
            #[test]
            fn each_equip_load_s_roll_goes_its_root_times_its_multiplier() {
                for (load, fragment, multiplier) in ROLLS {
                    let (distances, root) = roll_records(load, fragment, None);
                    let record = record_at(CAN_TRANSITION_MS);
                    let wanted = translated_distance(&root, multiplier, CAN_TRANSITION_MS);
                    let went = distances[record - 1];
                    assert!(
                        (went - wanted).abs() < ROLL_SLACK_M,
                        "{load:?} at 0.5 s: {went} against {wanted}: {distances:?}"
                    );
                }
            }

            /// A move key held through a roll ends it at the `CanTransition` mark, 500 ms, for
            /// every equip load (the grid's `Dodge` to `Nav`/`Sprint` on `CanTransition`;
            /// `playeractions_dodge.actionlist`, build 25810808).
            #[test]
            fn a_move_key_ends_each_equip_load_s_roll_at_500_ms() {
                for (load, fragment, _) in ROLLS {
                    let (distances, _) = roll_records(load, fragment, Some(ClientKey::Forward));
                    assert_eq!(
                        distances.len(),
                        record_at(CAN_TRANSITION_MS) + 1,
                        "{load:?}: {distances:?}"
                    );
                }
            }

            /// A running jump plays a `JumpV2` sequence in the jump state 13, forward, back and
            /// diagonal, with keyboard and controller. Live 2026-12-08 11:41 UTC (records 3065 to
            /// 3079, strafe lock on): the client played `JumpV2_2H_Melee_ForwardNav` (807) in 13;
            /// ours played `Jump_Diagonal` with no first layer and took the client over.
            #[test]
            fn a_running_jump_plays_the_retail_jump_with_keyboard_and_controller() {
                const RUN_RECORDS: usize = 30;
                /// The records after the jump key in which the jump must play.
                const JUMP_RECORDS: usize = 3;
                const JUMP_STATE: u8 = 13;
                const JUMP_ACTIONS: [&str; 2] = ["Jump", "Jump_Diagonal"];
                let ways: [(&[ClientKey], [f32; 2]); 3] = [
                    (&[ClientKey::Forward], [0.0, 1.0]),
                    (&[ClientKey::Back], [0.0, -1.0]),
                    (&[ClientKey::Forward, ClientKey::Left], [-0.7, 0.7]),
                ];
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (keys, stick) in ways {
                        let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                        driven.device = device;
                        if device == InputDevice::Keys {
                            for key in keys {
                                driven.hold(*key);
                            }
                        } else {
                            driven.stick = Some(stick);
                        }
                        for _ in 0..RUN_RECORDS {
                            driven.read(&[]);
                        }
                        driven.read(&[ClientKey::Jump]);
                        let mut seen = Vec::new();
                        let mut jumped = false;
                        for _ in 0..JUMP_RECORDS {
                            let base = driven
                                .player()
                                .slayer
                                .cage_plays()
                                .iter()
                                .find(|play| play.layer == 0)
                                .map(|play| (play.state, play.sequence, play.fragment.clone()));
                            let jumping = JUMP_ACTIONS.iter().any(|action| driven.runs(action));
                            jumped |= jumping
                                && base.as_ref().is_some_and(|(state, sequence, _)| {
                                    *state == JUMP_STATE && sequence.is_some()
                                });
                            seen.push((driven.running(), base));
                            driven.read(&[]);
                        }
                        assert!(jumped, "{device:?} {keys:?}: {seen:?}");
                    }
                }
            }

            /// A jump pressed in a run lifts the body off a flat floor only when the lists start a
            /// jump ([`crate::world::JUMP_ACTIONS`]): with stamina it rises; out of stamina the
            /// lists start none and the body stays on its floor, with keyboard and controller. Live
            /// 2026-12-18 02:29:19 UTC (patched client trace, records 1331 to 1358): a jump
            /// pressed in an exhausted sprint started no `Jump` in the client or in ours, and ours
            /// lifted the body by the key alone, up to 0.46 m over the client's place.
            #[test]
            fn a_jump_press_lifts_the_body_only_when_the_lists_start_a_jump_with_keyboard_and_controller()
             {
                const RUN_RECORDS: usize = 30;
                /// The records after the jump key that a jump rises in.
                const AIR_RECORDS: usize = 20;
                /// The most dodges a full stamina bar takes to run out.
                const MOST_DODGES: usize = 10;
                /// The records a roll takes to end.
                const ROLL_RECORDS: usize = 30;
                /// A rise the jump reaches and a body on its floor does not, m.
                const JUMP_RISE_M: f32 = 0.3;
                const EXHAUSTED_TAG: &str = "Exhausted";
                let exhausted = |driven: &Driven| {
                    driven
                        .player()
                        .slayer
                        .cage_tags()
                        .iter()
                        .any(|tag| tag.eq_ignore_ascii_case(EXHAUSTED_TAG))
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for spent in [false, true] {
                        let what = format!("{device:?}, out of stamina {spent}");
                        let mut driven = Driven::new(RETAIL, &[]);
                        driven.device = device;
                        driven.world.ground =
                            Arc::new(nw_sim_core::test_support::FlatGround(driven.place().z));
                        if spent {
                            for _ in 0..MOST_DODGES {
                                if exhausted(&driven) {
                                    break;
                                }
                                driven.read(&[ClientKey::Dodge]);
                                for _ in 0..ROLL_RECORDS {
                                    driven.read(&[]);
                                }
                            }
                            assert!(exhausted(&driven), "{what}: the dodges spent the stamina");
                        }
                        if device == InputDevice::Keys {
                            driven.hold(ClientKey::Forward);
                        } else {
                            driven.stick = Some([0.0, 1.0]);
                        }
                        for _ in 0..RUN_RECORDS {
                            driven.read(&[]);
                        }
                        assert_eq!(exhausted(&driven), spent, "{what}");
                        let floor = driven.place().z;
                        driven.read(&[ClientKey::Jump]);
                        let mut jumped = false;
                        let mut rise = 0.0_f32;
                        for _ in 0..AIR_RECORDS {
                            jumped |= crate::world::JUMP_ACTIONS
                                .iter()
                                .any(|action| driven.runs(action));
                            rise = rise.max(driven.place().z - floor);
                            driven.read(&[]);
                        }
                        assert_eq!(jumped, !spent, "{what}: {:?}", driven.running());
                        assert_eq!(rise > JUMP_RISE_M, jumped, "{what}: rose {rise} m");
                    }
                }
            }

            /// A running jump lands with the jump's sprint landing, `Land_SprintV2`, on its own row
            /// (retail's 4 records live) and runs on, with keyboard and controller. Observed (retail own key ledgers, 1,183):
            /// after `JumpV2` the sprint landing played `Land_SprintV2` in 3,903 starts and
            /// `Land_Sprint` in none, 4 records in 3,737 of 4,064. Live 2026-12-14 (PC, keys and
            /// mouse): ours sent `Land_Sprint` and the client was taken back at each landing.
            #[test]
            fn a_running_jump_lands_with_the_jump_s_sprint_landing_with_keyboard_and_controller() {
                const RUN_RECORDS: usize = 30;
                /// The most records the jump may take to land in the test world.
                const AIR_RECORDS: usize = 60;
                /// The landing's records in this test world: one more than the live server, whose
                /// body leaves the air a record later (live 2026-12-14: on the `Land_Sprint` row
                /// this world counted 4 and the live server held 3). On the `Land_SprintV2` row:
                /// 5 here, retail's 4 live.
                const LAND_RECORDS: usize = 5;
                const LAND_STATE: u8 = 11;
                const SPRINT_STATE: u8 = 25;
                /// `Land_SprintV2_1H_Melee_ForwardNav` (`combat/player-slayer.json`).
                const JUMP_LANDING: u32 = 4068;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[]);
                    driven.device = device;
                    if device == InputDevice::Keys {
                        driven.hold(ClientKey::Forward);
                    } else {
                        driven.stick = Some([0.0, 1.0]);
                    }
                    for _ in 0..RUN_RECORDS {
                        driven.read(&[]);
                    }
                    driven.read(&[ClientKey::Jump]);
                    let body = |driven: &Driven| {
                        driven
                            .player()
                            .slayer
                            .cage_plays()
                            .iter()
                            .find(|play| play.layer == 0)
                            .map(|play| (play.state, play.sequence))
                    };
                    let mut seen = Vec::new();
                    for _ in 0..AIR_RECORDS {
                        seen.push(body(&driven));
                        if seen
                            .last()
                            .copied()
                            .flatten()
                            .is_some_and(|(state, _)| state == LAND_STATE)
                        {
                            break;
                        }
                        driven.read(&[]);
                    }
                    for _ in 0..LAND_RECORDS {
                        driven.read(&[]);
                        seen.push(body(&driven));
                    }
                    let landing: Vec<_> = seen
                        .iter()
                        .flatten()
                        .filter(|(state, _)| *state == LAND_STATE)
                        .collect();
                    assert_eq!(
                        landing,
                        vec![&(LAND_STATE, Some(JUMP_LANDING)); LAND_RECORDS],
                        "{device:?}: {seen:?}"
                    );
                    assert_eq!(
                        seen.last().copied().flatten().map(|(state, _)| state),
                        Some(SPRINT_STATE),
                        "{device:?}: {seen:?}"
                    );
                }
            }

            /// A floor `RAIL_TOP_M` over the start from `RAIL_AHEAD_M` along `way` from `from`
            /// on: the rail top a running jump comes down on before the client's `AllowLand`.
            struct RailAhead {
                from: Position,
                way: [f32; 2],
            }

            /// How high the rail top stands over the floor the jump starts from, m (live
            /// 2026-12-14: 116.17 m over the stair's 114.97 m).
            const RAIL_TOP_M: f32 = 1.2;
            /// How far ahead of the jump key's place the rail top starts, m: the body comes
            /// over it in the rise, before the client's `AllowLand`.
            const RAIL_AHEAD_M: f32 = 1.8;

            impl Ground for RailAhead {
                fn height_at(&self, x: f32, y: f32) -> Option<f32> {
                    let along = (x - self.from.x) * self.way[0] + (y - self.from.y) * self.way[1];
                    Some(if along >= RAIL_AHEAD_M {
                        self.from.z + RAIL_TOP_M
                    } else {
                        self.from.z
                    })
                }
            }

            /// A running jump onto a floor it meets before the client's `AllowLand` (500 ms)
            /// lands there with the sprint landing of its keys by then and runs on, straight and
            /// diagonal, with keyboard and controller. Observed, live 2026-12-14 (PC, keys and
            /// mouse, build `6a655ca0`, records 1581 to 1614, the patched client trace): the
            /// forward and left keys jumped onto a rail top 1.2 m up; the client landed in
            /// `Land_Sprint_Diagonal_ForwardNav` at 500 ms (record 1596); ours held the jump to
            /// 800 ms with the body still on the rail, then played `Land_Normal`, and took the
            /// client back into the jump 5 times. A landing on a floor the body already stands on
            /// runs on by the keys, as retail ran on through the sprint landings (4 to 5 m/s).
            #[test]
            fn a_running_jump_onto_a_higher_floor_lands_at_the_client_s_allow_land_with_keyboard_and_controller()
             {
                const RUN_RECORDS: usize = 30;
                /// The records from the jump key to the client's `AllowLand`, 500 ms, and one
                /// for the test world's frame time.
                const LAND_BY_RECORDS: usize = 16;
                const LAND_STATE: u8 = 11;
                /// The records after the landing in which the body must run on.
                const RUN_ON_RECORDS: usize = 5;
                /// The least the body goes in them, m: a run on (5.5 m/s gives 0.9 m), not a
                /// body that stands still.
                const RUN_ON_MIN_M: f32 = 0.5;
                const CLOSE_M: f32 = 0.01;
                let ways: [(&[ClientKey], [f32; 2], &str); 2] = [
                    (&[ClientKey::Forward], [0.0, 1.0], "Land_Sprint"),
                    (
                        &[ClientKey::Forward, ClientKey::Left],
                        [-0.7, 0.7],
                        "Land_Sprint_Diagonal",
                    ),
                ];
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (keys, stick, landing) in ways {
                        let mut driven = Driven::new(RETAIL, &[]);
                        driven.device = device;
                        if device == InputDevice::Keys {
                            for key in keys {
                                driven.hold(*key);
                            }
                        } else {
                            driven.stick = Some(stick);
                        }
                        for _ in 0..RUN_RECORDS {
                            driven.read(&[]);
                        }
                        let from = driven.place();
                        driven.read(&[]);
                        let to = driven.place();
                        let run = from.horizontal_distance(to);
                        driven.world.ground = Arc::new(RailAhead {
                            from: to,
                            way: [(to.x - from.x) / run, (to.y - from.y) / run],
                        });
                        driven.read(&[ClientKey::Jump]);
                        let body = |driven: &Driven| {
                            driven
                                .player()
                                .slayer
                                .cage_plays()
                                .iter()
                                .find(|play| play.layer == 0)
                                .map(|play| play.state)
                        };
                        let mut seen = Vec::new();
                        for _ in 0..LAND_BY_RECORDS {
                            driven.read(&[]);
                            seen.push((body(&driven), driven.place()));
                            if body(&driven) == Some(LAND_STATE) {
                                break;
                            }
                        }
                        let case = format!("{device:?} {keys:?}");
                        assert_eq!(body(&driven), Some(LAND_STATE), "{case}: {seen:?}");
                        assert!(driven.runs(landing), "{case}: {seen:?}");
                        let landed = driven.place();
                        assert!(
                            (landed.z - to.z - RAIL_TOP_M).abs() < CLOSE_M,
                            "{case}: on the rail top: {landed:?}"
                        );
                        for _ in 0..RUN_ON_RECORDS {
                            driven.read(&[]);
                            seen.push((body(&driven), driven.place()));
                        }
                        let went = landed.horizontal_distance(driven.place());
                        assert!(went > RUN_ON_MIN_M, "{case}: ran on {went} m: {seen:?}");
                    }
                }
            }

            /// One live input record of the 2026-12-14 rail jump (`sim-3.log`, records 1570 to
            /// 1616, keys and mouse): the record flags (bit 0), the view's yaw and pitch (bit 6),
            /// the client's camera point (bit 7) and the slot values, as the client sent them.
            type LiveRecord = (u64, [f32; 2], [f32; 3], [u64; 10]);

            /// The live records of the rail jump, from record 1570 on the stair top before the
            /// railing to 1616 after the landing: the forward key, the left key too from 1583,
            /// the jump key from 1581 ([`RAIL_JUMP_KEY_RECORD`]).
            #[rustfmt::skip]
            const RAIL_JUMP_RECORDS: [LiveRecord; 47] = [
                (33_817_840, [-2.4732785, 0.39302385], [7387.5654, 3728.2637, 119.59715], [8_796_093_038_720, 8_796_093_022_208, 0, 0, 0, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-2.4818869, 0.39302382], [7387.748, 3728.137, 119.59715], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 0, 0, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-2.4931712, 0.39208335], [7387.956, 3728.0286, 119.59715], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 0, 0, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-2.4996333, 0.39116037], [7388.1304, 3727.892, 119.59715], [8_796_093_038_592, 0, 0, 0, 0, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-2.4996333, 0.39116037], [7388.263, 3727.7268, 119.59715], [8_796_093_038_592, 0, 0, 0, 0, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-2.4996333, 0.39116037], [7388.395, 3727.5588, 119.59715], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 0, 0, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-2.4987338, 0.39205995], [7388.523, 3727.3865, 119.61394], [8_796_093_038_720, 8_796_093_022_208, 0, 0, 0, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-2.4978526, 0.39205992], [7388.642, 3727.2205, 119.61394], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 0, 0, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-2.493345, 0.39386296], [7388.7437, 3727.0325, 119.63072], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 0, 0, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-2.4711764, 0.4027304], [7388.7583, 3726.7478, 119.71466], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 0, 0, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-2.3644357, 0.41518348], [7388.356, 3726.0083, 119.798584], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 0, 0, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-2.099471, 0.4310285], [7387.4526, 3724.2427, 119.91608], [18_023_198_897_488_000, 8_796_093_022_208, 72_066_390_130_950_144, 9_223_372_036_854_775_808, 0, 4_294_967_296, 36_028_870_035_505_280, 306_807_724_748_849_152, 144_137_179_382_153_216, 512]),
                (33_817_840, [-1.872961, 0.4566879], [7387.1123, 3722.537, 120.11749], [18_023_194_602_520_704, 9_070_970_929_664, 8_796_093_022_208, 0, 0, 4_294_967_296, 36_028_801_448_148_992, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.8444818, 0.45914304], [7387.153, 3722.2642, 120.13428], [18_023_194_602_520_576, 563_229_126_296_064, 0, 72_057_594_046_316_544, 4_294_967_296, 4_294_967_296, 4_429_185_024, 288_793_343_419_219_968, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8444818, 0.45914304], [7387.318, 3722.1133, 120.13428], [18_023_194_602_520_704, 9_070_970_929_664, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 4_294_967_296, 36_028_801_448_148_992, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.8192822, 0.45809302], [7387.45, 3721.797, 120.13428], [18_023_194_602_520_704, 9_070_970_929_664, 0, 72_057_594_046_316_544, 4_294_967_296, 4_294_967_296, 36_028_801_448_148_992, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8091798, 0.4580929], [7387.5264, 3721.6592, 120.16785], [18_023_194_602_520_576, 274_877_907_456, 0, 72_057_594_046_316_544, 4_294_967_296, 4_294_967_296, 4_429_185_024, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (263_408, [-1.8091798, 0.4580929], [7387.713, 3721.5642, 120.25177], [18_023_194_602_520_704, 9_070_970_929_664, 0, 72_057_594_046_316_544, 4_294_967_296, 4_294_967_296, 36_028_801_448_148_992, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (263_408, [-1.8081828, 0.45809302], [7387.9062, 3721.498, 120.33569], [18_023_194_602_520_576, 274_877_907_456, 0, 72_057_594_046_316_544, 4_294_967_296, 4_294_967_296, 4_429_185_024, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (263_408, [-1.8081828, 0.45809302], [7388.0493, 3721.414, 120.40283], [18_023_194_602_520_576, 274_877_907_456, 0, 72_057_594_046_316_544, 4_294_967_296, 4_294_967_296, 4_429_185_024, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (263_408, [-1.8081828, 0.45809302], [7388.091, 3721.349, 120.4364], [18_023_194_602_520_576, 274_877_907_456, 0, 72_057_594_046_316_544, 4_294_967_296, 4_294_967_296, 4_429_185_024, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (263_408, [-1.8081828, 0.45809302], [7388.1636, 3721.2227, 120.520325], [18_023_194_602_520_576, 274_877_907_456, 0, 72_057_594_046_316_544, 4_294_967_296, 4_294_967_296, 4_429_185_024, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (263_408, [-1.8081828, 0.45809302], [7388.234, 3721.096, 120.58746], [8_800_388_005_888, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45809302], [7388.292, 3721.0479, 120.62103], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45809302], [7388.422, 3720.956, 120.704956], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45809302], [7388.5903, 3720.8953, 120.788895], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45809302], [7388.8164, 3720.8662, 120.85603], [8_796_093_038_592, 0, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.8081828, 0.45758712], [7388.921, 3720.891, 120.87282], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45758712], [7389.094, 3720.9539, 120.90639], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45758712], [7389.199, 3720.728, 120.93996], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45758712], [7389.2725, 3720.7852, 120.973526], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45758712], [7389.251, 3720.6296, 120.99031], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45758712], [7389.227, 3720.611, 121.007095], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8081828, 0.45758712], [7389.2847, 3720.656, 121.02388], [8_796_093_038_720, 8_796_093_022_208, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.8072268, 0.45758706], [7389.274, 3720.6423, 121.040665], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.8052487, 0.45857614], [7389.3486, 3720.685, 121.05745], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.7952437, 0.46007693], [7389.237, 3720.532, 121.09102], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.7829912, 0.46196198], [7389.3164, 3720.5122, 121.1078], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.7543786, 0.4676844], [7389.359, 3720.3438, 121.15816], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.719299, 0.47337294], [7389.3867, 3720.115, 121.20851], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.6941375, 0.47917935], [7389.409, 3719.9414, 121.258865], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.6711459, 0.48588523], [7389.4526, 3719.7957, 121.30922], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.665814, 0.48685485], [7389.2456, 3719.6006, 121.34279], [8_796_093_038_720, 8_796_093_022_208, 8_796_093_022_208, 72_057_594_046_316_544, 4_294_967_296, 0, 36_028_801_313_931_264, 288_793_326_239_350_784, 144_115_189_149_597_696, 512]),
                (33_817_840, [-1.6646638, 0.48800462], [7389.3574, 3719.693, 121.37636], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.6646638, 0.48800462], [7389.2593, 3719.5828, 121.37636], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (263_408, [-1.6646638, 0.48800462], [7389.3267, 3719.6387, 121.39314], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
                (33_817_840, [-1.6646638, 0.48800462], [7389.4062, 3719.714, 121.39314], [8_796_093_038_592, 0, 0, 72_057_594_046_316_544, 4_294_967_296, 0, 4_294_967_296, 288_793_326_239_350_784, 144_115_189_149_597_696, 0]),
            ];
            /// The live record number of [`RAIL_JUMP_RECORDS`]' first record.
            const RAIL_JUMP_FIRST_RECORD: usize = 1570;
            /// The record that held the jump key down first.
            const RAIL_JUMP_KEY_RECORD: usize = 1581;
            /// The record by which the client landed: its own layer-0 state went to the landing
            /// state 11 (`Land_Sprint_Diagonal_ForwardNav`) at 504 ms after its jump state 13,
            /// in the frame of record 1596 (client trace, client utc 1797302934546 and
            /// 1797302935050).
            const RAIL_JUMP_CLIENT_LANDED_RECORD: usize = 1596;
            /// Where the server's body stood at record 1570, the start of the replay (the live
            /// sim's own log: the start condition only, no expected value).
            const RAIL_JUMP_START: Position = Position {
                x: 7392.834,
                y: 3722.4995,
                z: 114.967_95,
            };
            /// The records of the first live record's keys and view the body runs on flat ground
            /// before it goes on at [`RAIL_JUMP_START`] with its speed: live, it ran on the
            /// stair top in a sprint.
            const RAIL_JUMP_WARM_UP_RECORDS: usize = 30;

            impl Driven {
                /// Sends the live record `live`, with the camera point `camera`.
                fn send_live(
                    &mut self,
                    (flags, view, _, values): LiveRecord,
                    camera: InputPosition,
                ) {
                    let mut record = InputRecord::frame(
                        self.counter,
                        CLIENT_FRAME_S,
                        view,
                        camera,
                        &self.controls,
                        &self.controls,
                    );
                    record.bit_0 = Some(flags);
                    record.slots.values = values.to_vec();
                    self.send(record);
                }

                /// The layer-0 state the player's body plays.
                fn body_state(&self) -> Option<u8> {
                    self.player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == 0)
                        .map(|play| play.state)
                }
            }

            /// The live rail jump of 2026-12-14, replayed record by record on the real open
            /// world with the retail own state numbers: the body lands by the record in which
            /// the client landed (Observed, client trace: its landing state 11 at 504 ms after
            /// the jump key, record 1596), with the sprint landing of the forward and left keys,
            /// and never goes back into the jump state 13 after it. Live, build `6a655ca0`: the
            /// server held the jump to 800 ms and sent state 13 back 5 times (records 1597 to
            /// 1614) while the body stood still on the railing.
            #[test]
            fn the_live_rail_jump_lands_when_the_client_landed_and_never_jumps_again() {
                const JUMP_STATE: u8 = 13;
                const LAND_STATE: u8 = 11;
                const LANDING: &str = "Land_Sprint_Diagonal";
                let (ground, _) = nw_sim_core::test_support::installed_player_ground(
                    nw_world::dungeon_scripts::OPEN_WORLD_LEVEL,
                );
                let mut driven = Driven::new(RETAIL, &[]);
                driven.world.settings.own_state_lead = OWN_STATE_LEAD_RETAIL;
                driven
                    .world
                    .set_table(&crate::world::tests::table(&["sim-a"]))
                    .expect("the whole level is this sim's");
                let first = RAIL_JUMP_RECORDS[0];
                let [yaw, pitch] = first.1;
                for _ in 0..RAIL_JUMP_WARM_UP_RECORDS {
                    let camera = crate::world::tests::camera_record(
                        driven.counter,
                        driven.place(),
                        LookDir { yaw, pitch },
                        [0.0; 2],
                        &driven.controls,
                        &driven.controls,
                    )
                    .bit_7
                    .expect("a camera");
                    driven.send_live(first, camera);
                }
                let carried = driven.player().tracked.carried();
                driven.world.ground = Arc::new(ground);
                let now = NOW + driven.now_ms();
                driven.world.place_player(
                    driven.entity,
                    RAIL_JUMP_START,
                    None,
                    Placement::Stand,
                    now,
                );
                driven
                    .world
                    .world
                    .get_mut::<Player>(driven.entity)
                    .expect("player")
                    .tracked
                    .go_on_as(carried, RAIL_JUMP_START);
                let mut landed = None;
                let mut seen = Vec::new();
                for (index, live) in RAIL_JUMP_RECORDS.into_iter().enumerate() {
                    let number = RAIL_JUMP_FIRST_RECORD + index;
                    let [x, y, z] = live.2;
                    driven.send_live(live, InputPosition::from_metres(x, y, z).expect("finite"));
                    let state = driven.body_state();
                    seen.push((number, state, driven.place()));
                    if number < RAIL_JUMP_KEY_RECORD {
                        continue;
                    }
                    match landed {
                        None if state == Some(LAND_STATE) => {
                            assert!(driven.runs(LANDING), "{number}: {seen:?}");
                            landed = Some(number);
                        }
                        Some(_) => assert_ne!(state, Some(JUMP_STATE), "{number}: {seen:?}"),
                        None => {}
                    }
                }
                let landed = landed.unwrap_or_else(|| panic!("no landing: {seen:?}"));
                assert!(
                    landed <= RAIL_JUMP_CLIENT_LANDED_RECORD,
                    "landed at record {landed}, the client at {RAIL_JUMP_CLIENT_LANDED_RECORD}: \
                     {seen:?}"
                );
            }

            /// A side sprint reversed after a short stop plays the sprint 180 turn of its side,
            /// in the record after the first record from the new side's key whose `Nav_Stop` time
            /// is at or past its row's `PreventNav` end ([`CageRunner`] `note_sprint_stop`). The
            /// body brakes until then and takes the turn clip's slide in the 180's first record.
            /// Retail run `rapid-movement-and-weapons` (2026-12-16, 30 Hz records): 100 of 101
            /// side sprint 180s started so, after one `Strafe` record; the slide speed (6.9 to
            /// 7.4 m/s) came in the 180's first record. Live 2026-12-08 10:41:54 UTC (records 371
            /// to 382): ours played `Nav_Stop` to 378 and `Sprint_Start` at 379, with no 180.
            #[test]
            fn a_side_sprint_reversed_after_a_short_stop_plays_the_180_turn_with_keyboard_and_controller()
             {
                /// A second of side sprint: the test player stands 10 m from the world's edge on
                /// its left, which a longer sprint left reaches.
                const SPRINT_RECORDS: usize = 30;
                /// The records with no key between the two sides (live records 371 to 374).
                const STOP_RECORDS: usize = 4;
                /// The fewest records with no key before a sheathed turn (live 62897).
                const SHEATHED_MIN_STOP_RECORDS: usize = 1;
                /// The most records from the new side's key to its turn.
                const TURN_RECORDS: usize = 6;
                /// The `PreventNav` end of the sprint `Nav_Stop` rows of a sword and of no weapon
                /// out (`player-cage.json`), ms.
                const PREVENT_NAV_MS: usize = 100;
                const SPRINT_START: &str = "Sprint_Start";
                /// `LockedStrafeMovement_Alternate`, the strafe lock a game pad's tests read: bit
                /// 17 of the list's settings (`player-cage.json` `player_settings`).
                const PAD_STRAFE_LOCK_BIT: u32 = 17;
                const RIGHT_STICK: [f32; 2] = [1.0, 0.0];
                const LEFT_STICK: [f32; 2] = [-1.0, 0.0];
                let sides = [
                    (
                        ClientKey::Right,
                        RIGHT_STICK,
                        ClientKey::Left,
                        LEFT_STICK,
                        "Sprint_RightToLeft_180",
                    ),
                    (
                        ClientKey::Left,
                        LEFT_STICK,
                        ClientKey::Right,
                        RIGHT_STICK,
                        "Sprint_LeftToRight_180",
                    ),
                ];
                // A sheathed pad's stick runs where it points (`stick_strafes` off): it turns
                // round, with no side sprint and no turn clip.
                let cases = |device: InputDevice| {
                    let sheathed = (device == InputDevice::Keys)
                        .then_some(SHEATHED_MIN_STOP_RECORDS..=STOP_RECORDS)
                        .into_iter()
                        .flatten()
                        .map(|stops| (false, stops));
                    std::iter::once((true, STOP_RECORDS)).chain(sheathed)
                };
                let place = |driven: &Driven| {
                    driven
                        .world
                        .world
                        .get::<Body>(driven.entity)
                        .expect("body")
                        .motion
                        .position()
                };
                for (device, (drawn, stop_records)) in [InputDevice::Keys, InputDevice::Pad]
                    .into_iter()
                    .flat_map(|device| cases(device).map(move |case| (device, case)))
                {
                    for (from_key, from_stick, to_key, to_stick, turn) in sides {
                        let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                        if !drawn {
                            driven.put_away();
                        }
                        driven
                            .world
                            .world
                            .get_mut::<Player>(driven.entity)
                            .expect("player")
                            .slayer
                            .set_settings(
                                nw_sim_core::cage_runner::UNCHANGED_CLIENT_SETTINGS
                                    | 1 << PAD_STRAFE_LOCK_BIT,
                            );
                        driven.device = device;
                        let side = |driven: &mut Driven, key: Option<ClientKey>, stick| {
                            if let Some(held) = driven.controls.keys.first().copied() {
                                driven.let_go(held);
                            }
                            match (device, key) {
                                (InputDevice::Keys, Some(key)) => driven.hold(key),
                                (InputDevice::Keys, None) => {}
                                _ => driven.stick = key.map(|_| stick),
                            }
                        };
                        side(&mut driven, Some(from_key), from_stick);
                        let mut sprinted = place(&driven);
                        let mut sprint_step_m = 0.0;
                        for _ in 0..SPRINT_RECORDS {
                            sprinted = place(&driven);
                            driven.read(&[]);
                            sprint_step_m = sprinted.horizontal_distance(place(&driven));
                        }
                        let last_sprint = place(&driven);
                        let old_way = [last_sprint.x - sprinted.x, last_sprint.y - sprinted.y];
                        assert!(
                            driven.runs(SPRINT_START) || driven.runs("Sprint"),
                            "{device:?} {turn}: {:?}",
                            driven.running()
                        );
                        side(&mut driven, None, from_stick);
                        for _ in 0..stop_records {
                            driven.read(&[]);
                        }
                        side(&mut driven, Some(to_key), to_stick);
                        // The `Nav_Stop` time at the start of the n-th record from the key.
                        let stop_ms = |records: usize| {
                            (stop_records + records) * usize::try_from(TICK_MS).expect("a frame")
                        };
                        let gives_way = (0..TURN_RECORDS)
                            .find(|records| stop_ms(*records) >= PREVENT_NAV_MS)
                            .expect("the stop gives way");
                        let case = format!("{device:?} {turn} drawn {drawn}, {stop_records} stops");
                        let mut plays = Vec::new();
                        let mut old_way_steps = Vec::new();
                        for _ in 0..=gives_way + 1 {
                            let before = place(&driven);
                            driven.read(&[]);
                            plays.push(driven.running());
                            let now = place(&driven);
                            old_way_steps.push(
                                ((now.x - before.x) * old_way[0] + (now.y - before.y) * old_way[1])
                                    / sprint_step_m,
                            );
                            let turned = plays.len() > gives_way + 1;
                            assert_eq!(
                                driven.runs(turn),
                                turned,
                                "{case}: old-way steps {old_way_steps:?} of the sprint's, {plays:?}"
                            );
                        }
                        assert!(!driven.runs(SPRINT_START), "{case}: {plays:?}");
                        // The records before the turn brake below the sprint; its first takes
                        // the slide's first record, which moves the body on along the old way
                        // more than the brake before it.
                        let (slide, brakes) = old_way_steps.split_last().expect("records");
                        let last_brake = brakes.last().expect("the key's record");
                        assert!(
                            brakes.iter().all(|step| *step < 1.0) && slide > last_brake,
                            "{case}: old-way steps {old_way_steps:?} of the sprint's"
                        );
                    }
                }
            }

            /// A sprint `Nav_Stop` that holds a move key pressed again brakes the body at the
            /// ground deceleration, 20 m/s² ([`nw_sim_core::character::DECELERATION_MPS2`]), with
            /// no weapon out, a sword (key entry `Decel` 12) and a bow (`Decel` 40). Retail run
            /// `rapid-movement-and-weapons` (2026-12-16): the stop records after a new key braked
            /// at 18 to 20 m/s² with every weapon; ours braked at the entry's 40 m/s².
            #[test]
            fn a_sprint_stop_that_holds_a_key_brakes_at_the_ground_deceleration_with_keyboard_and_controller()
             {
                const SPRINT_RECORDS: usize = 30;
                const STOP_RECORDS: usize = 1;
                /// The records with the key again, all still in the stop: no move action starts
                /// before the stop's `PreventNav` end.
                const HELD_RECORDS: usize = 3;
                const BRAKE_TOLERANCE_MPS2: f32 = 2.0;
                /// `LockedStrafeMovement_Alternate`, the strafe lock a game pad's tests read: bit
                /// 17 of the list's settings (`player-cage.json` `player_settings`).
                const PAD_STRAFE_LOCK_BIT: u32 = 17;
                const RIGHT_STICK: [f32; 2] = [1.0, 0.0];
                let frame_s = f32::from(u16::try_from(TICK_MS).expect("a frame")) / MS_PER_S;
                let weapons = [
                    (crate::combat::test_support::SWORD, false),
                    (crate::combat::test_support::SWORD, true),
                    (crate::combat::test_support::BOW, true),
                ];
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (weapon, drawn) in weapons {
                        // A sheathed pad's stick runs where it points: no side sprint.
                        if device == InputDevice::Pad && !drawn {
                            continue;
                        }
                        let case = format!("{device:?} {} drawn {drawn}", weapon.item_class);
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        if !drawn {
                            driven.put_away();
                        }
                        driven
                            .world
                            .world
                            .get_mut::<Player>(driven.entity)
                            .expect("player")
                            .slayer
                            .set_settings(
                                nw_sim_core::cage_runner::UNCHANGED_CLIENT_SETTINGS
                                    | 1 << PAD_STRAFE_LOCK_BIT,
                            );
                        driven.device = device;
                        match device {
                            InputDevice::Keys => driven.hold(ClientKey::Right),
                            _ => driven.stick = Some(RIGHT_STICK),
                        }
                        for _ in 0..SPRINT_RECORDS {
                            driven.read(&[]);
                        }
                        match device {
                            InputDevice::Keys => driven.let_go(ClientKey::Right),
                            _ => driven.stick = None,
                        }
                        for _ in 0..STOP_RECORDS {
                            driven.read(&[]);
                        }
                        match device {
                            InputDevice::Keys => driven.hold(ClientKey::Right),
                            _ => driven.stick = Some(RIGHT_STICK),
                        }
                        let mut speeds_mps = Vec::new();
                        for _ in 0..HELD_RECORDS {
                            let before = driven.place();
                            driven.read(&[]);
                            assert!(driven.runs("Nav_Stop"), "{case}: {:?}", driven.running());
                            speeds_mps.push(before.horizontal_distance(driven.place()) / frame_s);
                        }
                        for pair in speeds_mps.windows(2) {
                            let brake_mps2 = (pair[0] - pair[1]) / frame_s;
                            assert!(
                                (brake_mps2 - nw_sim_core::character::DECELERATION_MPS2).abs()
                                    < BRAKE_TOLERANCE_MPS2,
                                "{case}: speeds {speeds_mps:?} m/s brake {brake_mps2} m/s²"
                            );
                        }
                    }
                }
            }

            /// A sheathed pad's sprint with the stick pulled all the way back plays
            /// `Sprint_180_Turn`, whose clip turns the body round
            /// ([`nw_sim_core::cage_runner::TURNING_CLIP_FRAGMENTS`]) while the velocity it kept
            /// carries the body on along its old way, braking. Observed (VM 2026-12-13, build
            /// a2fc103f, a pad player's records 2447 to 2484): the client played
            /// `Sprint_180_Turn`; ours steered the body by the stick, turned its velocity 223
            /// degrees in one record and pulled the client back.
            #[test]
            fn a_pad_sprint_pulled_back_turns_by_the_clip_and_slides_on_its_old_way() {
                const SPRINT_RECORDS: usize = 30;
                /// The most records from the pull to the turn's start.
                const START_RECORDS: usize = 3;
                /// The first records of the turn, in which the kept velocity still carries the
                /// body on along its old way (5.5 m/s braked at 10 m/s²: 0.27 s, half of it).
                const SLIDE_RECORDS: usize = 8;
                const TURN: &str = "Sprint_180_Turn";
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                const BACK_STICK: [f32; 2] = [0.0, -1.0];
                let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                driven.put_away();
                driven.tilt(FORWARD_STICK);
                let mut before = driven.place();
                for _ in 0..SPRINT_RECORDS {
                    before = driven.place();
                    driven.read(&[]);
                }
                let sprinted = driven.place();
                let old_way = [sprinted.x - before.x, sprinted.y - before.y];
                driven.tilt(BACK_STICK);
                let mut plays = Vec::new();
                let mut steps = Vec::new();
                for _ in 0..START_RECORDS {
                    let from = driven.place();
                    driven.read(&[]);
                    plays.push(driven.running());
                    let now = driven.place();
                    steps.push([now.x - from.x, now.y - from.y]);
                    if driven.runs(TURN) {
                        break;
                    }
                }
                assert!(driven.runs(TURN), "{plays:?}");
                for _ in 0..SLIDE_RECORDS {
                    let from = driven.place();
                    driven.read(&[]);
                    plays.push(driven.running());
                    let now = driven.place();
                    steps.push([now.x - from.x, now.y - from.y]);
                }
                let along_old_way: Vec<f32> = steps
                    .iter()
                    .map(|step| step[0] * old_way[0] + step[1] * old_way[1])
                    .collect();
                assert!(
                    along_old_way.iter().all(|along| *along > 0.0),
                    "the body slides on along its old way: {along_old_way:?}, {plays:?}"
                );
            }

            /// A pad's `Sprint_180_Turn` runs the new way to its end once its clip has turned
            /// the body round. Observed (retail, two traced pad runs of 2026-12-14, five turns):
            /// the body slid on its old way for 6 records, ran the new way from record 7 and
            /// held its sprint speed from record 12 to the turn's end at record 25.
            #[test]
            fn a_pad_sprint_turn_runs_the_new_way_after_the_clip_turned() {
                const SPRINT_RECORDS: usize = 30;
                /// The most records from the pull to the turn's start.
                const START_RECORDS: usize = 3;
                /// Retail: the record of the turn from which the body holds its speed.
                const RUNNING_FROM: usize = 12;
                /// Retail: the turn's records.
                const TURN_RECORDS: usize = 25;
                const TURN: &str = "Sprint_180_Turn";
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                const BACK_STICK: [f32; 2] = [0.0, -1.0];
                let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                driven.put_away();
                driven.tilt(FORWARD_STICK);
                let mut before = driven.place();
                for _ in 0..SPRINT_RECORDS {
                    before = driven.place();
                    driven.read(&[]);
                }
                let sprinted = driven.place();
                let old_way = [sprinted.x - before.x, sprinted.y - before.y];
                driven.tilt(BACK_STICK);
                let mut plays = Vec::new();
                for _ in 0..START_RECORDS {
                    driven.read(&[]);
                    plays.push(driven.running());
                    if driven.runs(TURN) {
                        break;
                    }
                }
                assert!(driven.runs(TURN), "{plays:?}");
                let mut along_old_way = Vec::new();
                for _ in 1..TURN_RECORDS {
                    let from = driven.place();
                    driven.read(&[]);
                    plays.push(driven.running());
                    let now = driven.place();
                    along_old_way
                        .push((now.x - from.x) * old_way[0] + (now.y - from.y) * old_way[1]);
                }
                assert!(
                    along_old_way[RUNNING_FROM - 1..]
                        .iter()
                        .all(|along| *along < 0.0),
                    "the body runs the new way: {along_old_way:?}, {plays:?}"
                );
            }

            /// A pad's sprint flicked back through the center plays retail's order: `Nav_Stop` on
            /// the center record, then `Sprint_180_Turn` once the stick is back, and no `Nav_Stop`
            /// while the turn runs. The client's layer-0 chooser (`FUN_141e7c1f0`) takes the first
            /// state in script order whose condition holds and whose switch gate passes; the
            /// sprint state (25) comes before the nav state (26), so no nav sequence starts while
            /// a sprint action holds. Observed (retail, a capture app recording with a client
            /// trace, 2026-12-14, records 9819 to 9840): the stick passed the center at 9819
            /// (`move_character_end`), `Nav_Stop_Stand_Sprint` played 9819 to 9820, `Strafe` 9821,
            /// then `Sprint_Start` and `Sprint_180_Turn` at 9822 with the stick 140 degrees behind
            /// the body; the turn ran to 9840 (a fall ended it) and the chooser never tested the
            /// nav state in it.
            #[test]
            fn a_pad_sprint_flicked_back_through_the_center_stops_then_turns() {
                const SPRINT_RECORDS: usize = 30;
                /// Retail: 9822 - 9819, from the center record to the turn's start.
                const START_RECORDS: usize = 3;
                /// Retail: 9840 - 9822 + 1, the turn's records before the fall.
                const TURN_RECORDS: usize = 19;
                /// The 180's `PreventNav`: 333 ms.
                const PREVENT_NAV_RECORDS: usize = 10;
                const TURN: &str = "Sprint_180_Turn";
                const STOP: &str = "Nav_Stop";
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                const CENTER_STICK: [f32; 2] = [0.0, 0.0];
                const BACK_STICK: [f32; 2] = [0.0, -1.0];
                let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                driven.put_away();
                driven.tilt(FORWARD_STICK);
                for _ in 0..SPRINT_RECORDS {
                    driven.read(&[]);
                }
                driven.tilt(CENTER_STICK);
                driven.read(&[]);
                let mut plays = vec![driven.running()];
                assert!(driven.runs(STOP), "{plays:?}");
                driven.tilt(BACK_STICK);
                for _ in 0..START_RECORDS {
                    driven.read(&[]);
                    plays.push(driven.running());
                    if driven.runs(TURN) {
                        break;
                    }
                }
                assert!(driven.runs(TURN), "{plays:?}");
                for record in 1..TURN_RECORDS {
                    driven.read(&[]);
                    plays.push(driven.running());
                    assert!(
                        !driven.runs(STOP) && (record >= PREVENT_NAV_RECORDS || driven.runs(TURN)),
                        "record {}: {plays:?}",
                        plays.len()
                    );
                }
            }

            /// A pad's stick rolled from ahead through the side to the back over two records
            /// still plays `Sprint_180_Turn`: the runner reads the stick against the server
            /// body's own facing, which turns at its facing entry's rate, not against the facing
            /// other players see, which takes the stick's way at once. Observed (VM 2026-12-14,
            /// build e6d07e79, a pad player's 2,415 records with a tilted stick): the runner's
            /// body turn was the stick's way of the record before, so no character-relative stick
            /// test saw the stick behind the body, and `Sprint_180_Turn` ran in no record.
            #[test]
            fn a_pad_sprint_stick_rolled_back_through_the_side_turns_by_the_clip() {
                const SPRINT_RECORDS: usize = 30;
                /// The most records from the back stick to the turn's start.
                const START_RECORDS: usize = 3;
                const TURN: &str = "Sprint_180_Turn";
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                const SIDE_STICK: [f32; 2] = [1.0, 0.0];
                const BACK_STICK: [f32; 2] = [0.0, -1.0];
                let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                driven.put_away();
                driven.tilt(FORWARD_STICK);
                for _ in 0..SPRINT_RECORDS {
                    driven.read(&[]);
                }
                driven.tilt(SIDE_STICK);
                driven.read(&[]);
                let mut plays = vec![driven.running()];
                driven.tilt(BACK_STICK);
                for _ in 0..START_RECORDS {
                    driven.read(&[]);
                    plays.push(driven.running());
                    if driven.runs(TURN) {
                        break;
                    }
                }
                assert!(driven.runs(TURN), "{plays:?}");
            }

            /// The record of the click after an aimed ability's key or the start of an aim: about
            /// 0.6 s later (retail `general-other-01`: Sacred Ground's key at 78.857 s, the click
            /// at 79.458 s, the spell at 79.792 s; the hatchet's aimed throw takes a click from
            /// 467 ms into its ready).
            const CLICK_RECORD: u64 = 18;
            /// The tap of Q of an aimed ability, then the click that casts it [`CLICK_RECORD`]
            /// records later.
            const PRESS_THEN_CLICK: [(u64, ClientKey); 2] = [(0, Q), (CLICK_RECORD, CLICK)];

            /// Sacred Ground's key and click ([`PRESS_THEN_CLICK`]) for a life staff player who
            /// holds the points `held` too.
            fn sacred_ground(held: &[&str]) -> Stepped {
                let armed = Armed::of(LIFE_STAFF, &[SACRED_GROUND]).holding(held);
                stepped(armed, &PRESS_THEN_CLICK)
            }

            /// Live 2026-11-10: a player with the upgrade got two areas for one press, the plain
            /// spell of the aim and the upgrade of the raycast.
            #[test]
            fn a_sacred_ground_press_with_the_upgrade_casts_the_upgrade_only() {
                let upgraded = sacred_ground(&[SACRED_GROUND_UPGRADE]);
                assert_eq!(spells(&upgraded.events), [SACRED_GROUND_UPGRADE_SPELL]);
            }

            /// Live 2026-11-14: a swap to the flail in the middle of Sacred Ground's aim left the
            /// staff's actions running with their `Aim` tag; the flail's Trip did not start.
            /// Retail swaps through the actions of `playeractions_sheathe.actionlist` (build
            /// 25810808): the second weapon key sends `Use_MainHandSlot_2` (with
            /// `quickslot-weapon2`), which starts `Unsheathe_MainHand_2_UB` (grid alias `Sheathe`;
            /// its input reads 20 back ticks). Sacred Ground's `Ability_Life_Staff_HealingWave`
            /// has the grid alias `Aim`, and the player grid's cell from `Aim` to `Sheathe` is
            /// `OnCondition` `Aggressive` while `CanTransition_UpperBody` or `CanCancel_UpperBody`
            /// holds (buffer `CanBuffer_UpperBody`): the swap action takes the upper body from
            /// 433 ms of the aim's fragment (`CanCancel_UpperBody`) and stops the aim.
            #[test]
            fn a_weapon_swap_ends_the_old_weapons_actions_and_the_new_ones_start() {
                const AIM_RECORDS: u64 = 10;
                const TRIP_RECORDS: u64 = 4;
                const TRIP: &str = "Ability_Flail_Trip";
                const AIM_TAG: &str = "Aim";
                /// The swap action of the second weapon key.
                const SWAP_ACTION: &str = "Unsheathe_MainHand_2_UB";
                /// The back ticks of the swap action's `Use_MainHandSlot_2` input: the records
                /// in which the key press may start it.
                const SWAP_INPUT_BACK_TICKS: u64 = 20;
                let runner = retail_runner();
                let mut driven = Driven::new(
                    RETAIL,
                    &[
                        Armed::of(LIFE_STAFF, &[SACRED_GROUND]),
                        Armed::of(FLAIL, &[TRIP]),
                    ],
                );
                driven.read(&[Q]);
                for _ in 1..AIM_RECORDS {
                    driven.read(&[]);
                }
                let flail = FLAIL.classes();
                let staff_classes = LIFE_STAFF.classes();
                let staff_actions = |driven: &Driven| {
                    runner
                        .lists_on(&staff_classes)
                        .filter(|list| {
                            !list.weapon_classes.is_empty()
                                && !list.weapon_classes.iter().any(|class| {
                                    flail.iter().any(|own| own.eq_ignore_ascii_case(class))
                                })
                        })
                        .flat_map(|list| &list.actions)
                        .filter(|action| driven.runs(&action.name))
                        .map(|action| action.name.clone())
                        .collect::<Vec<_>>()
                };
                assert!(!staff_actions(&driven).is_empty(), "Sacred Ground aims");
                // Each record after the key: the swap action runs, the staff's actions that
                // run, and the main-hand option drawn.
                let swap_record = |driven: &Driven| {
                    (
                        driven.runs(SWAP_ACTION),
                        staff_actions(driven),
                        driven.player().gear.as_ref().and_then(Gear::drawn),
                    )
                };
                let mut swap = driven.read(&[WEAPON_2]).events;
                let mut records = vec![swap_record(&driven)];
                for _ in 1..SWAP_INPUT_BACK_TICKS {
                    swap.extend(driven.read(&[]).events);
                    records.push(swap_record(&driven));
                }
                assert!(
                    records.iter().any(|(swapping, _, _)| *swapping),
                    "the swap action starts: {records:#?}"
                );
                assert!(
                    staff_actions(&driven).is_empty(),
                    "the staff's actions end with the swap: {records:#?}"
                );
                assert!(!driven.tag_on(AIM_TAG), "{:?}", driven.tags());
                // The aim performed nothing, so the swap ends no perform: in
                // `playeractions_ability_lifemagic.actionlist` (build 25810808) the aim
                // `Ability_Life_Staff_HealingWave` holds no `PerformActiveAbility`; only
                // `Ability_Life_Staff_HealingWave_Loop` and
                // `Ability_Life_Staff_HealingWave_SelfLoop` perform
                // `Ability_Lifestaff_SacredGround`, after the click or the self cast.
                assert!(performs(&swap).is_empty(), "{swap:?}");
                let mut started = performs(&driven.read(&[Q]).events);
                for _ in 1..TRIP_RECORDS {
                    started.extend(performs(&driven.read(&[]).events));
                }
                assert!(
                    started.contains(&(true, lowercase_crc32(TRIP))),
                    "the Trip starts after the swap: {started:?}"
                );
            }

            /// Live 2026-11-10: Sacred Ground cast once, then no press cast again (its aim action
            /// ran on after the cast), and a click later than the 0.67 s of the ready fragment
            /// cast nothing (the aim loop it goes on with was not in the table).
            #[test]
            fn sacred_ground_casts_after_a_long_aim_and_again_after_its_cooldown() {
                /// The click of the first press: 2 s after the key, in the aim loop.
                const LONG_AIM_RECORD: u64 = 60;
                /// The second key, after the 20 s cooldown, and its click 0.6 s later.
                const SECOND_KEY_RECORD: u64 = 700;
                const SECOND_CLICK_RECORD: u64 = SECOND_KEY_RECORD + CLICK_RECORD;
                const LAST_RECORD: u64 = SECOND_CLICK_RECORD + CLICK_RECORD;
                let mut driven = Driven::new(RETAIL, &[Armed::of(LIFE_STAFF, &[SACRED_GROUND])]);
                let mut cast_records = Vec::new();
                for record in 0..=LAST_RECORD {
                    let keys: &[ClientKey] = match record {
                        0 | SECOND_KEY_RECORD => &[Q],
                        LONG_AIM_RECORD | SECOND_CLICK_RECORD => &[CLICK],
                        _ => &[],
                    };
                    for spell in spells(&driven.read(keys).events) {
                        assert_eq!(spell, SACRED_GROUND_SPELL);
                        cast_records.push(record);
                    }
                }
                assert_eq!(
                    cast_records.len(),
                    2,
                    "one cast per press: {cast_records:?}"
                );
                assert!(
                    cast_records[0] >= LONG_AIM_RECORD,
                    "the first at its late click"
                );
                assert!(
                    cast_records[1] >= SECOND_CLICK_RECORD,
                    "the second at its click"
                );
            }

            /// Sacred Ground's key and click cast `Spell_LifeStaff_SacredGround` once, start its
            /// 20 s cooldown on the key of the press and take its mana.
            #[test]
            fn a_sacred_ground_press_casts_its_spell_once_with_its_cooldown_and_mana() {
                let ground = sacred_ground(&[]);
                assert_eq!(
                    spells(&ground.events),
                    [SACRED_GROUND_SPELL],
                    "one cast, no upgrade"
                );
                let [(key, cooldown)] = ground.cooldowns[..] else {
                    panic!("one cooldown: {:?}", ground.cooldowns);
                };
                assert_eq!(key, 0);
                assert_eq!(cooldown.ability, lowercase_crc32(SACRED_GROUND));
                assert_eq!(
                    cooldown.end_us - cooldown.start_us,
                    SACRED_GROUND_COOLDOWN_MS * US_PER_MS
                );
                assert!(ground.spent > 0.0, "the cast spent mana");
            }

            /// The player's input messages of the live bow test (VM, 2026-11-19), in sections,
            /// with rebuilt input names ([`Names::Rebuilt`]).
            const LIVE_BOW_KEYS: &str = include_str!("testdata/bow-live-keys-2026-11-19.txt");
            /// The player's input messages of the live bow test of 2026-11-21 (VM), in sections,
            /// with rebuilt input names.
            const LIVE_BOW_KEYS_NOV_21: &str =
                include_str!("testdata/bow-live-keys-2026-11-21.txt");
            /// The player's input records of the live bow test of 2026-12-01 (VM), every input
            /// bit ([`Names::Every`]).
            const LIVE_BOW_KEYS_DEC_01: &str =
                include_str!("testdata/bow-live-keys-2026-12-01.txt");
            /// The abilities on the keys Q, R and F in the live tests (their `ability keys` lines:
            /// `mapped=[Some(3511089424), Some(1088631440), Some(813723660)]`).
            const LIVE_MAPPED: [&str; 3] = [PENETRATING_SHOT, SPLINTER_SHOT, RAIN_OF_ARROWS];
            const PENETRATING_SHOT: &str = "Ability_Bow_PenetratingShot";
            const SPLINTER_SHOT: &str = "Ability_Bow_SplinterShot";
            const RAIN_OF_ARROWS: &str = "Ability_Bow_RainofArrows";
            const RAIN_SPELL: &str = "Spell_Bow_Spell_RainOfArrows";
            const RAIN_SHOT_FRAGMENT: &str = "Bow_Shoot_RainOfArrows";
            /// The rain's shot action: its cast and its cooldown share one branch, the
            /// [`RAIN_CAST_MARKER`] with `HeavyAim` (`playeractions_ability_bow.actionlist`, build
            /// 25810808).
            const RAIN_SHOT_ACTION: &str = "Bow_RainOfArrows_Shoot";
            /// The marker of the rain's shot fragment in which `Bow_RainOfArrows_Shoot` casts the
            /// rain (its `CastSpell` tests the marker and `HeavyAim`;
            /// `playeractions_ability_bow.actionlist`, build 25810808).
            const RAIN_CAST_MARKER: &str = "Bow_Spell_RainOfArrows";
            const PENETRATING_ROW: &str = "Bow_Penetrating_Attack";
            const SPLINTER_ROW: &str = "Bow_ExplosionShot_Projectile";
            /// The passive the live player held: its action ran all the time and cast its spell
            /// in each chain (live log: `ability spell cast ...
            /// Passive_Bow_Skirmish_HasteWhenFoesNear` 13 ms after each press).
            const HASTE_PASSIVE: &str = "Passive_Bow_Skirmish_HasteWhenFoesNear";
            /// Records read after a section's last message, ms.
            const TAIL_MS: u64 = 3_000;

            /// How a live keys file names the inputs of a record.
            #[derive(Debug, Clone, Copy, PartialEq, Eq)]
            enum Names {
                /// Every input of the record.
                Every,
                /// The rebuilt names of the 2026-11-19 file's rules, each a phase of a key:
                /// `ability1` to `ability3` the press of Q, R or F; `block_depressed` (with the
                /// other block names) the right button held; `attack_shoot` the click's press and
                /// `aim_shoot_release` its release.
                Rebuilt,
            }

            /// The rebuilt name of each ability key's press ([`Names::Rebuilt`]): the key taps
            /// as a live tap of it does (its press, its holds, its release), Inferred (the log
            /// held the press only).
            const REBUILT_PRESSES: [(&str, ClientKey); 3] =
                [("ability1", Q), ("ability2", R), ("ability3", F)];
            /// The rebuilt name of a record that holds the right button.
            const REBUILT_BLOCK_HELD: &str = "block_depressed";
            /// The rebuilt name of a click's press: the button is down from its record.
            const REBUILT_CLICK_PRESS: &str = "attack_shoot";
            /// The rebuilt name of a click's release: the button is up in its record.
            const REBUILT_CLICK_RELEASE: &str = "aim_shoot_release";

            /// What the live records of a section did, each with the time (ms after the
            /// section's first message) of the record that gave it.
            struct LiveRun {
                /// The time of each record read.
                times: Vec<u64>,
                events: Vec<(u64, AbilityEvent)>,
                /// The started cooldowns: when, and the ability's CRC-32.
                cooldowns: Vec<(u64, u32)>,
                /// The length of the rain's shot fragment ([`RAIN_SHOT_FRAGMENT`]), ms.
                rain_shot_ms: u64,
                /// When the shot casts the rain, ms after the shot starts: the start of its
                /// fragment's [`RAIN_CAST_MARKER`].
                rain_cast_ms: u64,
                /// The time of each record in which a raycast placed the spawn point of the newest
                /// ability use ([`AbilityRun::spell_placed`] came on).
                places: Vec<u64>,
                /// The running actions that play a fragment, with it, after each record that
                /// changed them.
                plays: Vec<(u64, Vec<(String, String)>)>,
            }

            impl LiveRun {
                fn strikes_of(&self, row: &str) -> Vec<u64> {
                    self.events
                        .iter()
                        .filter_map(|(at, event)| match event {
                            AbilityEvent::Strike { attack, .. } if attack.damage_row == row => {
                                Some(*at)
                            }
                            _ => None,
                        })
                        .collect()
                }

                fn casts_of(&self, spell: &str) -> Vec<(u64, CastKind)> {
                    self.events
                        .iter()
                        .filter_map(|(at, event)| match event {
                            AbilityEvent::Cast {
                                spell: own, kind, ..
                            } if own.id == spell => Some((*at, *kind)),
                            _ => None,
                        })
                        .collect()
                }

                fn cooldowns_of(&self, ability: &str) -> Vec<u64> {
                    let crc = lowercase_crc32(ability);
                    self.cooldowns
                        .iter()
                        .filter(|(_, own)| *own == crc)
                        .map(|(at, _)| *at)
                        .collect()
                }

                /// The times `ability` was performed (`true`) or ended (`false`).
                fn performs_of(&self, ability: &str, performed: bool) -> Vec<u64> {
                    let wanted = (performed, lowercase_crc32(ability));
                    self.events
                        .iter()
                        .filter(|(_, event)| performs(std::slice::from_ref(event)) == [wanted])
                        .map(|(at, _)| *at)
                        .collect()
                }

                /// The first time action `action` played.
                fn started(&self, action: &str) -> u64 {
                    self.plays
                        .iter()
                        .find(|(_, plays)| plays.iter().any(|(own, _)| own == action))
                        .map(|(at, _)| *at)
                        .unwrap_or_else(|| panic!("{action}: {:?}", self.plays))
                }

                /// The place of the first record read at or after `at_ms`.
                fn record_from(&self, at_ms: u64) -> Option<usize> {
                    self.times.iter().position(|time| *time >= at_ms)
                }

                /// The place of the first record in which a fragment that started in the record
                /// at `start_ms` has played `fragment_ms`: its time counts from the start of its
                /// start record's frame, the time of the record before ([`fragment_start_ms`]
                /// for live frames of any length).
                fn record_reaching(&self, start_ms: u64, fragment_ms: u64) -> Option<usize> {
                    let start = self.record_from(start_ms)?;
                    let frame_start_ms =
                        start.checked_sub(1).map_or(0, |before| self.times[before]);
                    self.record_from(frame_start_ms + fragment_ms)
                }

                /// The time of the record in which an action's fragment that started in the record
                /// at `start_ms` and lasts `fragment_ms` is done: the record after the first one
                /// that reaches its end ([`LiveRun::record_reaching`]), as the runner reads an
                /// action's fragment time at the start of the record (`FragmentEnd::Passed`).
                fn fragment_done_at(&self, start_ms: u64, fragment_ms: u64) -> Option<u64> {
                    self.record_reaching(start_ms, fragment_ms)
                        .and_then(|record| self.times.get(record + 1).copied())
                }

                /// The times the rain's shot action ([`RAIN_SHOT_ACTION`]) started to play.
                fn rain_shots(&self) -> Vec<u64> {
                    self.plays
                        .iter()
                        .filter(|(_, plays)| plays.iter().any(|(own, _)| own == RAIN_SHOT_ACTION))
                        .map(|(at, _)| *at)
                        .collect()
                }

                /// The casts of the rain that the shots make: for each start of the rain's shot
                /// ([`LiveRun::rain_shots`]), one plain cast in the record that reaches the
                /// shot's [`RAIN_CAST_MARKER`]. The cast is an activity of the action, and the
                /// activities read the clips of their own record (`CageRunner::activities_of`).
                fn rain_casts_of_the_shots(&self) -> Vec<(u64, CastKind)> {
                    self.rain_shots()
                        .into_iter()
                        .filter_map(|shot| self.record_reaching(shot, self.rain_cast_ms))
                        .filter_map(|record| self.times.get(record).copied())
                        .map(|at| (at, CastKind::Plain))
                        .collect()
                }

                /// The rain's casts and its cooldowns: both start in the record of each shot's
                /// [`RAIN_CAST_MARKER`] ([`RAIN_SHOT_ACTION`]).
                fn assert_rain_casts_and_cooldowns_at_the_marker(&self) {
                    let casts = self.rain_casts_of_the_shots();
                    assert_eq!(
                        self.casts_of(RAIN_SPELL),
                        casts,
                        "each shot casts its rain at its marker"
                    );
                    assert_eq!(
                        self.cooldowns_of(RAIN_OF_ARROWS),
                        casts.iter().map(|(at, _)| *at).collect::<Vec<_>>(),
                        "each shot starts the cooldown with its cast"
                    );
                }
            }

            /// Reads the records of section `name` of the live keys file `keys`, whose records
            /// name their inputs as `names` says, for the live player (a bow, the
            /// [`LIVE_MAPPED`] abilities on its keys and the [`HASTE_PASSIVE`]), oldest first;
            /// the records of one message share its time since the message before. Then empty
            /// records for [`TAIL_MS`].
            fn live_run(keys: &str, names: Names, name: &str) -> LiveRun {
                let header = format!("@ {name} ");
                let messages: Vec<(u64, Vec<Vec<&str>>)> = keys
                    .lines()
                    .skip_while(|line| !line.starts_with(&header))
                    .skip(1)
                    .take_while(|line| !line.starts_with('@'))
                    .filter(|line| !line.starts_with('#'))
                    .map(|line| {
                        let mut fields = line.split(' ');
                        let at_ms = fields.next().and_then(|ms| ms.parse().ok()).expect("time");
                        let mut records: Vec<Vec<&str>> = fields
                            .map(|record| {
                                let (_, inputs) = record.split_once(':').expect("counter:inputs");
                                inputs
                                    .split(',')
                                    .filter(|input| !input.is_empty())
                                    .collect()
                            })
                            .collect();
                        // The file lists a message's records newest first.
                        records.reverse();
                        (at_ms, records)
                    })
                    .collect();
                assert!(!messages.is_empty(), "section {name}");
                let mut driven = Driven::new(
                    RETAIL,
                    &[Armed::of(BOW, &LIVE_MAPPED).holding(&[HASTE_PASSIVE])],
                );
                let numbers: HashMap<String, u32> = (0..)
                    .zip(driven.world.combat.data.ability_inputs_on(|_| true))
                    .map(|(number, input)| (input, number))
                    .collect();
                let (rain_shot_ms, rain_cast_ms) = {
                    let classes = BOW.classes();
                    let shot = driven
                        .runner()
                        .lists_on(&classes)
                        .find_map(|list| list.fragment(RAIN_SHOT_FRAGMENT))
                        .expect("the rain shot");
                    let cast = shot
                        .markers
                        .iter()
                        .find(|marker| marker.name == RAIN_CAST_MARKER)
                        .expect("the rain's cast marker");
                    (shot.length_ms, cast.start_ms)
                };
                let mut done = LiveRun {
                    times: Vec::new(),
                    events: Vec::new(),
                    cooldowns: Vec::new(),
                    rain_shot_ms,
                    rain_cast_ms,
                    places: Vec::new(),
                    plays: Vec::new(),
                };
                let mut placed = false;
                let mut take = |driven: &Driven, read: Read| {
                    let at = driven.now_ms();
                    done.times.push(at);
                    let now_placed = driven.run().spell_placed();
                    if now_placed && !placed {
                        done.places.push(at);
                    }
                    placed = now_placed;
                    done.events
                        .extend(read.events.into_iter().map(|event| (at, event)));
                    done.cooldowns.extend(
                        read.cooldowns
                            .into_iter()
                            .map(|(_, cooldown)| (at, cooldown.ability)),
                    );
                    let plays = driven.playing();
                    if done.plays.last().is_none_or(|(_, last)| *last != plays) {
                        done.plays.push((at, plays));
                    }
                };
                let mut before_ms = 0;
                let mut click_down = false;
                for (at_ms, records) in &messages {
                    let gap_ms = at_ms - before_ms;
                    let count = u64::try_from(records.len()).expect("records");
                    for (place, inputs) in (0..).zip(records) {
                        let frame_ms = gap_ms * (place + 1) / count - gap_ms * place / count;
                        let read = match names {
                            Names::Every => {
                                let on: Vec<u32> = inputs
                                    .iter()
                                    .map(|input| {
                                        *numbers
                                            .get(*input)
                                            .unwrap_or_else(|| panic!("no input {input}"))
                                    })
                                    .collect();
                                driven.raw_step(&on, frame_ms)
                            }
                            Names::Rebuilt => {
                                let taps: Vec<ClientKey> = REBUILT_PRESSES
                                    .iter()
                                    .filter(|(press, _)| inputs.contains(press))
                                    .map(|(_, key)| *key)
                                    .collect();
                                click_down = (click_down || inputs.contains(&REBUILT_CLICK_PRESS))
                                    && !inputs.contains(&REBUILT_CLICK_RELEASE);
                                let held: Vec<ClientKey> = [
                                    inputs.contains(&REBUILT_BLOCK_HELD).then_some(RIGHT_BUTTON),
                                    click_down.then_some(CLICK),
                                ]
                                .into_iter()
                                .flatten()
                                .collect();
                                driven.step(&taps, &held, frame_s_of(frame_ms))
                            }
                        };
                        take(&driven, read);
                    }
                    before_ms = *at_ms;
                }
                while driven.now_ms() < before_ms + TAIL_MS {
                    let read = driven.read(&[]);
                    take(&driven, read);
                }
                done
            }

            /// Live 2026-12-01 16:55:36 (VM, every input bit of the records, ms after
            /// 16:55:36.022): F at 2,469 readies Rain of Arrows, its aim plays when the ready
            /// fragment's own time reaches its transition, the click at 3,540 places the rain's
            /// spawn point by the aim's raycast, the shot plays in the next record and casts the
            /// rain at its [`RAIN_CAST_MARKER`] with the cooldown (the list starts both on that
            /// marker), and the ability ends with the shot's fragment.
            #[test]
            fn the_live_rain_of_arrows_of_december_plays_ready_aim_shot_and_end() {
                const PRESS_MS: u64 = 2_469;
                const CLICK_MS: u64 = 3_540;
                /// The ready fragment's transition to the aim (`Bow_ReadyWeapon_UpperBody`
                /// `[Bow, HeavyAim]`, 400 ms; `playeractions_ability_bow.actionlist`, build
                /// 25810808). The fragment's time counts the ready record's own frame, so the aim
                /// plays in the record that reaches 400 ms of it: at most 400 ms after the ready
                /// record, not later. Retail, the own player of the `Reekwater_Invasion` ledger
                /// (2026-09-17 19:00:26 to 19:14:26 UTC, 25 uses): the aim loop's own state
                /// (`18=34`) came p10 280, p50 347, p90 376 ms after the start's (`18=1453`).
                const AIM_AFTER_MS: u64 = 400;
                /// Within this of a record's time: the live records are about 30 ms apart.
                const RECORDS_MS: u64 = 2 * TICK_MS;
                let live = live_run(LIVE_BOW_KEYS_DEC_01, Names::Every, "f-dec01");
                let ready = live.started("Bow_RainOfArrows_Ready");
                let aim = live.started("Bow_RainOfArrows_AimSubState");
                let shot = live.started(RAIN_SHOT_ACTION);
                assert!(
                    (PRESS_MS..PRESS_MS + RECORDS_MS).contains(&ready),
                    "{ready}"
                );
                assert!(
                    (ready + AIM_AFTER_MS - RECORDS_MS..=ready + AIM_AFTER_MS).contains(&aim),
                    "the aim at {aim}, the ready at {ready}"
                );
                let [placed_ms] = live.places[..] else {
                    panic!("one place: {:?}", live.places);
                };
                assert!(
                    (CLICK_MS..CLICK_MS + RECORDS_MS).contains(&placed_ms),
                    "{placed_ms}"
                );
                let placed = live.record_from(placed_ms).expect("the place's record");
                assert_eq!(
                    shot,
                    live.times[placed + 1],
                    "the shot in the record after the place"
                );
                assert_eq!(live.rain_shots(), [shot]);
                live.assert_rain_casts_and_cooldowns_at_the_marker();
                let shot_end = live.fragment_done_at(shot, live.rain_shot_ms);
                assert_eq!(
                    live.performs_of(RAIN_OF_ARROWS, false),
                    Vec::from_iter(shot_end),
                    "the ability ends with its shot, not before: {:?}",
                    live.plays
                );
            }

            /// Live 2026-11-19 20:35:01 to 20:35:15, the player's own messages (ms after
            /// 20:35:01.004): Q at 1,100 readied Penetrating Shot, R at 3,270 shot Splinter Shot
            /// from its aim; Q at 6,660 and the click at 7,200 must shoot Penetrating Shot with its
            /// cooldown, and F at 9,810 must aim Rain of Arrows until the click at 10,640 places
            /// it, its shot playing the ability to its end. Live, before: Splinter Shot left the
            /// aim's `PenetratingAim` tag on (the aim's `ClearMannequinTagGroup Aiming` and the
            /// tag group were not in the table), so every later Q was refused and the click shot
            /// a plain `BowAttack1`; the passive's spell counted as Rain of Arrows' placed spell,
            /// so its shot fired 400 ms after F with no click, and the shot's start ended the
            /// ability.
            #[test]
            fn the_live_bow_keys_shoot_penetrating_shot_after_splinter_shot_and_place_the_rain() {
                const SECOND_Q_MS: u64 = 6_660;
                const Q_CLICK_MS: u64 = 7_200;
                const F_CLICK_MS: u64 = 10_640;
                /// A click is read in its own record, and a transition takes a record or two
                /// more.
                const CLICK_RECORDS_MS: u64 = 3 * TICK_MS;
                let live = live_run(LIVE_BOW_KEYS, Names::Rebuilt, "q-r-q-f");
                assert_eq!(live.strikes_of(SPLINTER_ROW).len(), 1, "{:?}", live.events);
                assert_eq!(live.cooldowns_of(SPLINTER_SHOT).len(), 1);
                let penetrating = live.strikes_of(PENETRATING_ROW);
                assert_eq!(penetrating.len(), 1, "{:?}", live.events);
                assert!(
                    (Q_CLICK_MS..=Q_CLICK_MS + CLICK_RECORDS_MS).contains(&penetrating[0]),
                    "shot at the click: {penetrating:?}"
                );
                let cooldowns = live.cooldowns_of(PENETRATING_SHOT);
                assert_eq!(cooldowns, penetrating, "its cooldown starts with the shot");
                assert!(cooldowns[0] > SECOND_Q_MS);
                let [placed_ms] = live.places[..] else {
                    panic!("one place: {:?}", live.places);
                };
                assert!(
                    (F_CLICK_MS..=F_CLICK_MS + CLICK_RECORDS_MS).contains(&placed_ms),
                    "placed at the click: {placed_ms}"
                );
                let rain_shots = live.rain_shots();
                assert_eq!(rain_shots.len(), 1);
                assert!(rain_shots[0] > placed_ms, "the shot starts after the place");
                live.assert_rain_casts_and_cooldowns_at_the_marker();
                let ends = live.performs_of(RAIN_OF_ARROWS, false);
                assert_eq!(ends.len(), 1, "{ends:?}");
                let shot_end = live
                    .fragment_done_at(rain_shots[0], live.rain_shot_ms)
                    .expect("the shot's end");
                assert!(
                    ends[0] >= shot_end,
                    "the ability plays to the shot's end at {shot_end}: {ends:?}"
                );
            }

            /// Live 2026-11-19 20:36:50 to 20:37:15 (ms after 20:36:50.044): F at 959 and again
            /// at 1,229, then F at 22,690 and again at 23,190; each pair places one Rain of Arrows
            /// by a raycast within 15 records of its second press, as the aim starts or in it
            /// (`Bow_RainOfArrows_AimSubState`'s `CastSpellRaycast`: `HeavyAim` and the key again
            /// within `BackTicks="15"`, or a click; live: 20:36:51.417, 143 ms after the second
            /// press). Live, before: the second pair's shot fired at 23,137 from the passive's
            /// spell, before the second press.
            #[test]
            fn each_live_rain_of_arrows_press_pair_places_one_rain_at_its_second_press() {
                const SECOND_PRESSES_MS: [u64; 2] = [1_229, 23_190];
                /// The aim's raycast test counts a press for 15 records (`BackTicks="15"`).
                const PRESS_RECORDS: usize = 15;
                let live = live_run(LIVE_BOW_KEYS, Names::Rebuilt, "f-twice");
                assert_eq!(
                    live.places.len(),
                    SECOND_PRESSES_MS.len(),
                    "{:?}",
                    live.places
                );
                for (placed_ms, press_ms) in live.places.iter().zip(SECOND_PRESSES_MS) {
                    let press = live.record_from(press_ms).expect("the press");
                    let placed = live.record_from(*placed_ms).expect("the place");
                    assert!(
                        (press..=press + PRESS_RECORDS).contains(&placed),
                        "placed at {placed_ms}, the press at {press_ms}"
                    );
                }
                assert_eq!(live.rain_shots().len(), SECOND_PRESSES_MS.len());
                live.assert_rain_casts_and_cooldowns_at_the_marker();
            }

            /// Live 2026-11-21 03:13:00.900 to 03:13:12 (ms after 03:13:00.900): F at 361 aimed
            /// Rain of Arrows; the click at 4,401 (`attack_shoot`, on in the record of the press
            /// only, from the left mouse button and from a pad's right trigger alike:
            /// `defaultprofile.xml` binds the action to `mouse1` and `az_triggerr_btn`) places the
            /// rain. Live, before: the next message came 29 ms after the click and before the next
            /// tick, its inputs took the click's place, and the clicks at 4,401 and 7,400 placed
            /// nothing; read record by record, the click's own record places it.
            #[test]
            fn a_click_in_the_rain_aim_places_the_rain_in_the_click_s_own_record() {
                const FIRST_CLICK_MS: u64 = 4_401;
                let live = live_run(LIVE_BOW_KEYS_NOV_21, Names::Rebuilt, "f-clicks");
                let [placed_ms] = live.places[..] else {
                    panic!("one place: {:?}", live.places);
                };
                assert!(
                    (FIRST_CLICK_MS..=FIRST_CLICK_MS + TICK_MS).contains(&placed_ms),
                    "placed at the first click's record: {placed_ms}"
                );
                assert_eq!(live.rain_shots().len(), 1, "one shot");
                live.assert_rain_casts_and_cooldowns_at_the_marker();
            }

            /// The live Penetrating Shot of 2026-11-19 (section `q-r-q-f`: Q at 1,100 and 6,660,
            /// the click at 7,200) performs its ability once, as its shot starts at the click,
            /// and plays on past the shot: its end comes after the shot, not at it. The data:
            /// `Bow_Penetrating_Shoot` holds the list's only `PerformActiveAbility` of
            /// `Ability_Bow_PenetratingShot`, with its `SetCooldownTimer`
            /// (`playeractions_ability_bow.actionlist`, build 25810808); the aim of the first Q
            /// went to Splinter Shot with no shot. Live 2026-11-21 03:12:51.174, before: the shot
            /// ended the ability and started it again in one tick, and the own state closed the
            /// aim with no shot.
            #[test]
            fn the_live_penetrating_shot_fires_its_ability_at_the_click_and_plays_on() {
                let live = live_run(LIVE_BOW_KEYS, Names::Rebuilt, "q-r-q-f");
                let [shot_ms] = live.strikes_of(PENETRATING_ROW)[..] else {
                    panic!("one shot: {:?}", live.events);
                };
                assert_eq!(
                    live.performs_of(PENETRATING_SHOT, true),
                    [shot_ms],
                    "its shot performs it"
                );
                let ends = live.performs_of(PENETRATING_SHOT, false);
                assert!(ends.iter().all(|at| *at != shot_ms), "{ends:?}");
                assert!(ends.iter().any(|at| *at > shot_ms), "{ends:?}");
            }

            /// Live 2026-12-04 (`live-20261204e` 18:42:25 and 18:42:53 UTC): Hatchet R (Social
            /// Distancing) uses `IfAnalogInput` to pick between `Hatchet_DistancingThrow`
            /// (`FullBody` backflip) when standing still or moving back, and
            /// `Hatchet_DistancingThrowUpperbody` (`UpperBody` throw, `ForceWalk` 0..733 ms) when
            /// moving forward or sideways (a move key held, or a game pad's left stick).
            #[test]
            fn hatchet_social_distancing_plays_upper_body_when_moving_forward_or_sideways() {
                const SOCIAL_DISTANCING: &str = "Ability_Hatchet_SocialDistancing";
                const FULL_BODY_THROW: &str = "Hatchet_DistancingThrow";
                const UPPER_BODY_THROW: &str = "Hatchet_DistancingThrowUpperbody";
                const THROW_ROW: &str = "Hatchet_Damage_SocialDistancing";
                const THROW_RECORDS: u64 = 12;
                /// A stick pushed all the way along one axis (right, forward).
                const STICK_BACK: [f32; 2] = [0.0, -1.0];
                const STICK_FORWARD: [f32; 2] = [0.0, 1.0];
                const STICK_LEFT: [f32; 2] = [-1.0, 0.0];
                const STICK_RIGHT: [f32; 2] = [1.0, 0.0];
                /// A case: its label, the move key held, the left stick's tilt, and whether the
                /// upper-body throw plays.
                type Case = (&'static str, Option<ClientKey>, Option<[f32; 2]>, bool);
                let cases: [Case; 9] = [
                    ("standing", None, None, false),
                    ("back key", Some(ClientKey::Back), None, false),
                    ("forward key", Some(ClientKey::Forward), None, true),
                    ("left key", Some(ClientKey::Left), None, true),
                    ("right key", Some(ClientKey::Right), None, true),
                    ("stick back", None, Some(STICK_BACK), false),
                    ("stick forward", None, Some(STICK_FORWARD), true),
                    ("stick left", None, Some(STICK_LEFT), true),
                    ("stick right", None, Some(STICK_RIGHT), true),
                ];
                for (label, move_key, stick, want_upper) in cases {
                    let mut driven =
                        Driven::new(RETAIL, &[Armed::of(HATCHET, &[SOCIAL_DISTANCING])]);
                    if let Some(stick) = stick {
                        driven.tilt(stick);
                    }
                    if let Some(key) = move_key {
                        driven.hold(key);
                    }
                    driven.read(&[]);
                    let mut thrown = Vec::new();
                    let (mut upper, mut full, mut force_walk) = (false, false, false);
                    for record in 0..=THROW_RECORDS {
                        let keys: &[ClientKey] = if record == 0 { &[Q] } else { &[] };
                        thrown.extend(struck_rows(&driven.read(keys).events));
                        upper |= driven.runs(UPPER_BODY_THROW);
                        full |= driven.runs(FULL_BODY_THROW);
                        force_walk |= driven.run().force_walks();
                    }
                    assert_eq!(
                        (upper, full),
                        (want_upper, !want_upper),
                        "{label}: {:?}",
                        driven.running()
                    );
                    assert!(
                        thrown.iter().any(|row| row == THROW_ROW),
                        "{label}: throws the Social Distancing hatchet: {thrown:?}"
                    );
                    if want_upper {
                        assert!(force_walk, "{label}: the upper-body throw sets ForceWalk");
                    }
                }
            }

            /// A held war hammer charge moves the body by its clip's root before the charged
            /// attack (`Attack_Start_Charge`, `AnimationDrivenMotion`; the clip goes 0.80 m in
            /// its first 0.53 s). The server body stood still in the charge, the client's went the
            /// clip's way, and the next correction pulled the client back. With keyboard and
            /// controller.
            #[test]
            fn a_held_war_hammer_charge_goes_its_clip_s_way_with_keyboard_and_controller() {
                /// 500 ms: before the charged attack at 667 ms.
                const HELD_RECORDS: usize = 15;
                /// The most the body's way may differ from the clip's: about one record's step.
                const WAY_TOLERANCE_M: f32 = 0.1;
                /// The way the test needs at least, m: the clip moves.
                const LEAST_WAY_M: f32 = 0.5;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(WAR_HAMMER, &[])]);
                    let charge = driven_charge_motion(&driven, WAR_HAMMER);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    let place = |driven: &Driven| {
                        driven
                            .world
                            .world
                            .get::<Body>(driven.entity)
                            .expect("body")
                            .motion
                            .position()
                    };
                    let from = place(&driven);
                    driven.hold(CLICK);
                    for _ in 0..HELD_RECORDS {
                        driven.read(&[]);
                    }
                    #[allow(clippy::cast_precision_loss, reason = "a few records")]
                    let held_ms = HELD_RECORDS as f32 * CLIENT_FRAME_S * 1_000.0;
                    let clip_way = charge.offset_at(held_ms)[1];
                    let way = place(&driven).horizontal_distance(from);
                    assert!(
                        clip_way > LEAST_WAY_M && (way - clip_way).abs() < WAY_TOLERANCE_M,
                        "{device:?}: the body went {way} m, the clip {clip_way} m"
                    );
                }
            }

            /// The charge motion of `weapon`'s stance in the attack table of `driven`'s world.
            fn driven_charge_motion(
                driven: &Driven,
                weapon: crate::combat::test_support::Weapon,
            ) -> nw_content::player_attacks::AttackMotion {
                driven
                    .world
                    .combat
                    .data
                    .stance(nw_content::player_attacks::stance_key(
                        &weapon.tags.join(","),
                    ))
                    .and_then(|stance| stance.charge_motion.clone())
                    .expect("the stance's charge motion")
            }

            /// Live 2026-12-08 (replay `test-20261208c`, counters 5268 to 5322): with Berserk on,
            /// a hatchet heavy held with forward down slid the body 0.183 m a record through
            /// `Attack_Start_Charge` and `Attack_Heavy_Charged`. Berserk's cooldown action
            /// (`Hatchet_Berserk_Cooldown`, no fragment) counted as an ability that owned the
            /// attack key, so the server dropped the attack keys and the charge did not hold the
            /// body. The charge holds it while Berserk lasts, with keyboard and controller.
            #[test]
            fn a_hatchet_heavy_charge_holds_the_body_while_berserk_lasts_with_keyboard_and_controller()
             {
                const BERSERK: &str = "Ability_Hatchet_Berserk";
                const BERSERK_ACTION: &str = "Hatchet_Berserk";
                const COOLDOWN_ACTION: &str = "Hatchet_Berserk_Cooldown";
                const CHARGE: &str = "Attack_Start_Charge";
                /// The most records Berserk's own move may play.
                const BERSERK_RECORDS: usize = 120;
                const WALK_RECORDS: usize = 20;
                const CHARGE_RECORDS: usize = 30;
                /// The charge brings a run to a stop in this many records.
                const STOP_RECORDS: usize = 12;
                /// The most a held body moves in a record.
                const HELD_STEP_M: f32 = 0.02;
                const FORWARD_STICK: [f32; 2] = [0.0, 1.0];
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(HATCHET, &[BERSERK])]);
                    driven.device = device;
                    driven.read(&[Q]);
                    let mut records = 0;
                    while records < BERSERK_RECORDS
                        && (driven.runs(BERSERK_ACTION) || !driven.runs(COOLDOWN_ACTION))
                    {
                        driven.read(&[]);
                        records += 1;
                    }
                    assert!(
                        driven.runs(COOLDOWN_ACTION) && !driven.runs(BERSERK_ACTION),
                        "{device:?}: Berserk's move ended and its cooldown runs: {:?}",
                        driven.running()
                    );
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        InputDevice::Pad => driven.tilt(FORWARD_STICK),
                    }
                    for _ in 0..WALK_RECORDS {
                        driven.read(&[]);
                    }
                    let place = |driven: &Driven| {
                        driven
                            .world
                            .world
                            .get::<Body>(driven.entity)
                            .expect("body")
                            .motion
                            .position()
                    };
                    driven.hold(ClientKey::Attack);
                    let mut last = place(&driven);
                    let mut charge_steps = Vec::new();
                    for _ in 0..CHARGE_RECORDS {
                        driven.read(&[]);
                        let now = place(&driven);
                        if driven
                            .playing()
                            .iter()
                            .any(|(_, fragment)| fragment.eq_ignore_ascii_case(CHARGE))
                        {
                            charge_steps.push(now.horizontal_distance(last));
                        }
                        last = now;
                    }
                    assert!(
                        charge_steps.len() > STOP_RECORDS,
                        "{device:?}: the charge plays: {charge_steps:?}"
                    );
                    assert!(
                        charge_steps[STOP_RECORDS..]
                            .iter()
                            .all(|step| *step <= HELD_STEP_M),
                        "{device:?}: the charge holds the body: {charge_steps:?}"
                    );
                    assert!(
                        driven.runs(COOLDOWN_ACTION),
                        "{device:?}: Berserk lasts through the charge"
                    );
                }
            }

            /// Live 2026-12-08 (client trace, presses 3396 and 3462 with the hatchet, 3187 with the
            /// great sword): the client's upper body goes to rest 12 records after a hatchet's
            /// sheathe press and 24 after a great sword's: 0.2 s before the end of the row
            /// (`Sheathe_UpperBody` `From_1H_Melee` 600 ms, `From_Greatsword` 1,000 ms), for the
            /// `IfFragmentDone` of `Sheathe_MainHand_1_UB` names no `ExitOffsetSeconds`. The
            /// server's sheathe ran 5 to 6 records longer, and its states took the client back
            /// into the sheathe until a move key started a new state. The sheathe ends as the
            /// client's, with keyboard and controller.
            #[test]
            fn a_sheathe_ends_two_tenths_before_its_row_ends_with_keyboard_and_controller() {
                use crate::combat::test_support::GREAT_SWORD;
                const SHEATHE: &str = "Sheathe_MainHand_1_UB";
                /// The client's records from the press to the rest: hatchet and great sword.
                const HATCHET_RECORDS: usize = 12;
                const GREAT_SWORD_RECORDS: usize = 24;
                /// More records than any sheathe plays.
                const MOST_RECORDS: usize = 60;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (weapon, records) in [
                        (HATCHET, HATCHET_RECORDS),
                        (GREAT_SWORD, GREAT_SWORD_RECORDS),
                    ] {
                        let tags = weapon.tags;
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        driven.device = device;
                        driven.frame_s = CLIENT_FRAME_S;
                        driven.read(&[ClientKey::Sheathe]);
                        assert!(
                            driven.runs(SHEATHE),
                            "{device:?} {tags:?}: the sheathe starts"
                        );
                        let played = (1..=MOST_RECORDS).find(|_| {
                            driven.read(&[]);
                            !driven.runs(SHEATHE)
                        });
                        assert_eq!(
                            played,
                            Some(records),
                            "{device:?} {tags:?}: the sheathe ends as the client's"
                        );
                    }
                }
            }

            /// A great sword attack key held from its press charges, swings the charged heavy, and
            /// goes on to the next charge as retail does. Observed (retail own ledgers,
            /// `seqmine-2026-11-17/attackseq3`): `Attack_Start_Charge` to `Attack_Heavy_Charged`
            /// 19 records after its start (2,464 of 2,524); the heavy to `Attack_Start_Charge_C2`
            /// 22 (2,031 of 2,120); `Attack_Start_Charge_C2` to `Attack_Heavy_Charged_C2` 19
            /// (1,783 of 1,824); that heavy to `Attack_Start_Charge_C3` 16 (1,323 of 1,443). Live
            /// 2026-12-09 22:12 UTC (patched client trace, records 9286 to 9545): the client's own
            /// steps had these counts, ours went on to each charge 2 records early, and the client
            /// took the server's states (the rollbacks in the held heavies).
            #[test]
            fn a_held_great_sword_key_chains_its_charges_and_heavies_in_retail_records_with_keyboard_and_controller()
             {
                use crate::combat::test_support::GREAT_SWORD;
                const CHAIN: [(&str, usize); 5] = [
                    ("Attack_Start_Charge", 0),
                    ("Attack_Heavy_Charged", 19),
                    ("Attack_Start_Charge_C2", 22),
                    ("Attack_Heavy_Charged_C2", 19),
                    ("Attack_Start_Charge_C3", 16),
                ];
                /// More records than the chain plays.
                const MOST_RECORDS: usize = 120;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(GREAT_SWORD, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    driven.hold(CLICK);
                    let mut starts: Vec<(&str, usize)> = Vec::new();
                    for record in 0..MOST_RECORDS {
                        driven.read(&[]);
                        if let Some((action, _)) =
                            CHAIN.iter().find(|(action, _)| driven.runs(action)).filter(
                                |(action, _)| starts.last().is_none_or(|(last, _)| last != action),
                            )
                        {
                            starts.push((action, record));
                        }
                    }
                    let steps: Vec<(&str, usize)> = starts
                        .iter()
                        .take(CHAIN.len())
                        .enumerate()
                        .map(|(at, (action, record))| {
                            let before =
                                at.checked_sub(1).map_or(*record, |before| starts[before].1);
                            (*action, record - before)
                        })
                        .collect();
                    assert_eq!(steps, CHAIN, "{device:?}: the held chain's steps");
                }
            }

            /// Live 2026-12-08 (replay `test-20261208c`): a weapon key with the weapon away
            /// played the weapon's stand and its draw in the key's own record (records 3429 and
            /// 3751: hatchet stand `4077`, draw `3249`), and the draw's slot rested 25 records
            /// after the key for the hatchet (833 ms; 3429-3454, 3751-3776) and 44 for the great
            /// sword (1,467 ms; 3274-3318). Ours played the stand and draw of the empty hand in
            /// the key's record and changed them in the record after (a take-over of both layers
            /// as the player turned), and rested the slot one record early.
            #[test]
            fn a_weapon_key_draws_with_the_weapons_own_moves_in_its_record_with_keyboard_and_controller()
             {
                use crate::combat::test_support::GREAT_SWORD;
                const DRAW: &str = "Unsheathe_MainHand_1_UB";
                /// Past the sheathe's end.
                const SHEATHED_MS: u64 = 2_000;
                /// The client's records from the key to the draw's rest: hatchet and great sword.
                const HATCHET_RECORDS: usize = 25;
                const GREAT_SWORD_RECORDS: usize = 44;
                /// More records than any draw plays.
                const MOST_RECORDS: usize = 80;
                /// The stand's layer and the draw's.
                const LAYERS: [u8; 2] = [0, 1];
                let sequences = |driven: &Driven| -> Vec<(u8, Option<u32>)> {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .filter(|play| LAYERS.contains(&play.layer))
                        .map(|play| (play.layer, play.sequence))
                        .collect()
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (weapon, records) in [
                        (HATCHET, HATCHET_RECORDS),
                        (GREAT_SWORD, GREAT_SWORD_RECORDS),
                    ] {
                        let tags = weapon.tags;
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        driven.device = device;
                        driven.frame_s = CLIENT_FRAME_S;
                        driven.read(&[ClientKey::Sheathe]);
                        driven.idle_until(driven.now_ms() + SHEATHED_MS);
                        driven.read(&[ClientKey::Weapon1]);
                        assert!(driven.runs(DRAW), "{device:?} {tags:?}: the draw starts");
                        let at_key = sequences(&driven);
                        driven.read(&[]);
                        assert_eq!(
                            at_key,
                            sequences(&driven),
                            "{device:?} {tags:?}: the key's record plays the weapon's moves"
                        );
                        let played = (2..=MOST_RECORDS).find(|_| {
                            driven.read(&[]);
                            !driven.runs(DRAW)
                        });
                        assert_eq!(
                            played,
                            Some(records),
                            "{device:?} {tags:?}: the draw rests as the client's"
                        );
                    }
                }
            }

            /// Live 2026-12-10 (VM test 2, a flail and shield player; patched client trace
            /// 20261209e): the client's own layer 0 played the shield rows from the attack that
            /// drew the flail (record 1085: `1318`, `Attack_Start_Charge` with `Offhand` and
            /// `Shield_OH`) to the stow (`3200` `Strafe`, `2615` `Sprint`, `3413`
            /// `Dodge_Roll_Fast`); ours never set `Shield_OH` and played the plain rows, which
            /// took the client's over each time. A sword or flail with a shield, drawn by the
            /// attack key or by the weapon key, plays its draw and its walk with the shield; the
            /// same weapon with no shield plays its own rows, with keyboard and controller.
            #[test]
            fn a_shield_players_draw_and_walk_play_the_shield_rows_with_keyboard_and_controller() {
                use nw_content::player_slayer::PlayerSlayer;
                /// The shield's stance tag, as the slayer table writes its sequences' tags.
                const SHIELD_TAG: &str = "shield_oh";
                const STRAFE: &str = "Strafe";
                /// The fragment each key draws with.
                const DRAWS: [(ClientKey, &str); 2] =
                    [(CLICK, "Attack_Start_Charge"), (ClientKey::Weapon1, "Idle")];
                /// Past the sheathe's end.
                const SHEATHED_MS: u64 = 2_000;
                /// The record after the draw in which the walk starts.
                const WALK_RECORD: usize = 8;
                /// More records than the draw and the walk's start play.
                const RECORDS: usize = 40;
                /// The pad's left stick straight ahead.
                const STICK_AHEAD: [f32; 2] = [0.0, 1.0];
                let slayer =
                    PlayerSlayer::load(&nw_content::layout::repo_layout()).expect("player slayer");
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for weapon in [SWORD, FLAIL] {
                        for (draw, draw_fragment) in DRAWS {
                            for shield in [true, false] {
                                let case = format!(
                                    "{device:?} {:?} {draw:?} shield {shield}",
                                    weapon.tags
                                );
                                let mut armed = Armed::of(weapon, &[]);
                                if shield {
                                    armed = armed.with_shield(KITE_SHIELD_CLASS);
                                }
                                let mut driven = Driven::new(RETAIL, &[armed]);
                                driven.device = device;
                                driven.frame_s = CLIENT_FRAME_S;
                                driven.read(&[ClientKey::Sheathe]);
                                driven.idle_until(driven.now_ms() + SHEATHED_MS);
                                driven.read(&[draw]);
                                assert_eq!(
                                    driven.tag_on("Shield_OH"),
                                    shield,
                                    "{case}: the draw's record holds the shield's tag"
                                );
                                let mut played: Vec<(String, u32)> = Vec::new();
                                for record in 0..RECORDS {
                                    if record == WALK_RECORD {
                                        driven.hold(ClientKey::Walk);
                                        match device {
                                            InputDevice::Pad => driven.tilt(STICK_AHEAD),
                                            InputDevice::Keys => driven.hold(ClientKey::Forward),
                                        }
                                    }
                                    for play in driven.player().slayer.cage_plays() {
                                        let row = play
                                            .sequence
                                            .filter(|_| play.layer == 0)
                                            .map(|sequence| (play.fragment.clone(), sequence));
                                        if let Some(row) = row.filter(|row| !played.contains(row)) {
                                            played.push(row);
                                        }
                                    }
                                    driven.read(&[]);
                                }
                                for fragment in [draw_fragment, STRAFE] {
                                    let rows: Vec<&(String, u32)> =
                                        played.iter().filter(|(own, _)| own == fragment).collect();
                                    assert!(
                                        !rows.is_empty(),
                                        "{case}: {fragment} plays: {played:?}"
                                    );
                                    for (_, sequence) in rows {
                                        assert_eq!(
                                            slayer
                                                .sequence_tags(*sequence)
                                                .iter()
                                                .any(|tag| tag.eq_ignore_ascii_case(SHIELD_TAG)),
                                            shield,
                                            "{case}: {fragment} plays the shield row only with \
                                             the shield: {sequence}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }

            /// Live 2026-12-12 (PC, sim-3, 02:49:07.618 UTC; patched client trace
            /// `ownaction-slayer-20261211c`): the sheathe key put a drawn sword with a shield
            /// away while the player ran; the client played the shield's sheathe (`3298`,
            /// `Offhand` and `From_Shield_OH`), ours the plain one (`2191`), which took the
            /// client's over, and the player saw no sheathe. The sheathe of a weapon with a
            /// shield plays the shield's rows, standing or on the move, with keyboard and
            /// controller; with no shield it plays the plain rows.
            #[test]
            fn a_sheathe_with_a_shield_plays_the_shield_rows() {
                use nw_content::player_slayer::PlayerSlayer;
                /// The off-hand scope's tag and the tag of the shield a sheathe puts away.
                const SHIELD_SHEATHE_TAGS: [&str; 2] = ["offhand", "from_shield_oh"];
                const SHEATHE_FRAGMENT: &str = "Sheathe_UpperBody";
                /// Past the draw.
                const DRAWN_MS: u64 = 2_000;
                /// More records than the sheathe plays.
                const RECORDS: usize = 40;
                /// The pad's left stick straight ahead.
                const STICK_AHEAD: [f32; 2] = [0.0, 1.0];
                let slayer =
                    PlayerSlayer::load(&nw_content::layout::repo_layout()).expect("player slayer");
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for moving in [false, true] {
                        for shield in [true, false] {
                            let case = format!("{device:?} moving {moving} shield {shield}");
                            let mut armed = Armed::of(SWORD, &[]);
                            if shield {
                                armed = armed.with_shield(KITE_SHIELD_CLASS);
                            }
                            let mut driven = Driven::new(RETAIL, &[armed]);
                            driven.device = device;
                            driven.frame_s = CLIENT_FRAME_S;
                            // The player's own draw, as live: its `Unsheathe_MainHand_1_UB`
                            // sets the off-hand slot's tags that the sheathe reads.
                            driven.put_away();
                            driven.read(&[ClientKey::Weapon1]);
                            driven.idle_until(driven.now_ms() + DRAWN_MS);
                            assert!(driven.drawn(), "{case}: the sword is out");
                            if moving {
                                match device {
                                    InputDevice::Pad => driven.tilt(STICK_AHEAD),
                                    InputDevice::Keys => driven.hold(ClientKey::Forward),
                                }
                            }
                            driven.read(&[ClientKey::Sheathe]);
                            let mut sheathes: Vec<u32> = Vec::new();
                            for _ in 0..RECORDS {
                                for play in driven.player().slayer.cage_plays() {
                                    if play.fragment == SHEATHE_FRAGMENT
                                        && let Some(sequence) = play.sequence
                                        && !sheathes.contains(&sequence)
                                    {
                                        sheathes.push(sequence);
                                    }
                                }
                                driven.read(&[]);
                            }
                            assert!(!sheathes.is_empty(), "{case}: the sheathe plays");
                            for sequence in sheathes {
                                let tags = slayer.sequence_tags(sequence);
                                assert_eq!(
                                    SHIELD_SHEATHE_TAGS.iter().all(|own| tags
                                        .iter()
                                        .any(|tag| tag.eq_ignore_ascii_case(own))),
                                    shield,
                                    "{case}: {sequence} {tags:?}"
                                );
                            }
                        }
                    }
                }
            }

            /// Live 2026-12-14 (PC, sim-3, 02:15:15 UTC; patched client trace
            /// `ownaction-slayer-20261213e`): the sheathe key put a drawn flail with a shield
            /// away; the client played `3309`, built on the plain one-hand sheathe (`2698`, a row
            /// of 600 ms), and rested its upper layer 13 to 14 records after the start; ours
            /// timed it by the flail's own row (800 ms), kept the layer 4 records longer, and the
            /// client replayed its sheathe in each of them. The flail and shield's sheathe plays
            /// as many records as the sword and shield's (both built on a row of 600 ms), and
            /// fewer than the flail's with no shield, standing or on the move, with keyboard and
            /// controller.
            #[test]
            fn a_flail_with_a_shield_sheathes_in_the_time_of_the_row_it_builds_on() {
                const SHEATHE_FRAGMENT: &str = "Sheathe_UpperBody";
                /// Past the draw.
                const DRAWN_MS: u64 = 2_000;
                /// More records than the sheathe plays.
                const RECORDS: usize = 40;
                /// The pad's left stick straight ahead.
                const STICK_AHEAD: [f32; 2] = [0.0, 1.0];
                // The records a sheathe of `armed` plays on the upper layer from the key.
                let sheathe_records = |armed: Armed, device: InputDevice, moving: bool| {
                    let mut driven = Driven::new(RETAIL, &[armed]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    driven.put_away();
                    driven.read(&[ClientKey::Weapon1]);
                    driven.idle_until(driven.now_ms() + DRAWN_MS);
                    assert!(driven.drawn(), "the weapon is out");
                    if moving {
                        match device {
                            InputDevice::Pad => driven.tilt(STICK_AHEAD),
                            InputDevice::Keys => driven.hold(ClientKey::Forward),
                        }
                    }
                    driven.read(&[ClientKey::Sheathe]);
                    let mut records = 0;
                    for _ in 0..RECORDS {
                        if driven
                            .player()
                            .slayer
                            .cage_plays()
                            .iter()
                            .any(|play| play.fragment == SHEATHE_FRAGMENT)
                        {
                            records += 1;
                        }
                        driven.read(&[]);
                    }
                    assert!(!driven.drawn(), "the weapon went away");
                    records
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for moving in [false, true] {
                        let case = format!("{device:?} moving {moving}");
                        let flail_shield = sheathe_records(
                            Armed::of(FLAIL, &[]).with_shield(KITE_SHIELD_CLASS),
                            device,
                            moving,
                        );
                        let sword_shield = sheathe_records(
                            Armed::of(SWORD, &[]).with_shield(KITE_SHIELD_CLASS),
                            device,
                            moving,
                        );
                        let flail = sheathe_records(Armed::of(FLAIL, &[]), device, moving);
                        assert!(flail_shield > 0, "{case}: the sheathe plays");
                        assert_eq!(flail_shield, sword_shield, "{case}");
                        assert!(flail_shield < flail, "{case}: {flail_shield} {flail}");
                    }
                }
            }

            /// Live 2026-12-11 (VM, a player with a flail and shield in the first weapon slot and
            /// a life staff in the second; client trace `ownaction-body-20261211a`, 18:26:13 UTC,
            /// record 5319): from the drawn staff the first weapon key drew the flail, and the
            /// client played the shield draw (`3099`, `Shield_OH` and `From_Unarmed_OH`); ours
            /// kept the staff's `Unarmed_OH`, played the plain draw (`1928`) and every block
            /// after it without the shield (`5008`, `4450`), and took the client's over. A swap
            /// from a weapon with no off hand to a flail with a shield puts the shield's tag on,
            /// and the block after it plays the shield rows, standing or on the move, with
            /// keyboard and controller.
            #[test]
            fn a_swap_from_a_staff_to_a_flail_with_a_shield_blocks_with_the_shield() {
                use nw_content::player_slayer::PlayerSlayer;
                /// The shield's stance tag and the tag of a draw from no off hand.
                const SHIELD_TAGS: [&str; 2] = ["Shield_OH", "From_Unarmed_OH"];
                /// The tag of a hand with no off-hand item.
                const NO_OFF_HAND_TAG: &str = "Unarmed_OH";
                /// Past the staff's draw.
                const STAFF_OUT_MS: u64 = 2_000;
                /// Records after the flail's key: its draw runs.
                const DRAW_RECORDS: usize = 5;
                /// The pad's left stick straight ahead.
                const STICK_AHEAD: [f32; 2] = [0.0, 1.0];
                /// The block's upper-body fragments start so.
                const BLOCK_FRAGMENT: &str = "Block_UpperBody";
                /// The shield's stance tag, as the slayer table writes its sequences' tags.
                const SLAYER_SHIELD_TAG: &str = "shield_oh";
                /// Records the block key is held.
                const BLOCK_RECORDS: usize = 20;
                let slayer =
                    PlayerSlayer::load(&nw_content::layout::repo_layout()).expect("player slayer");
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for moving in [false, true] {
                        let case = format!("{device:?} moving {moving}");
                        let mut driven = Driven::new(
                            RETAIL,
                            &[
                                Armed::of(FLAIL, &[]).with_shield(KITE_SHIELD_CLASS),
                                Armed::of(LIFE_STAFF, &[]),
                            ],
                        );
                        driven.device = device;
                        driven.frame_s = CLIENT_FRAME_S;
                        if moving {
                            driven.hold(ClientKey::Walk);
                            match device {
                                InputDevice::Pad => driven.tilt(STICK_AHEAD),
                                InputDevice::Keys => driven.hold(ClientKey::Forward),
                            }
                        }
                        driven.read(&[WEAPON_2]);
                        driven.idle_until(driven.now_ms() + STAFF_OUT_MS);
                        assert!(
                            driven.tag_on(NO_OFF_HAND_TAG),
                            "{case}: the staff has no off hand: {:?}",
                            driven.tags()
                        );
                        driven.read(&[ClientKey::Weapon1]);
                        for _ in 0..DRAW_RECORDS {
                            driven.read(&[]);
                        }
                        for tag in SHIELD_TAGS {
                            assert!(
                                driven.tag_on(tag),
                                "{case}: the flail's draw puts {tag} on: {:?} with {:?}",
                                driven.tags(),
                                driven.running()
                            );
                        }
                        driven.hold(RIGHT_BUTTON);
                        let mut blocks: Vec<u32> = Vec::new();
                        for _ in 0..BLOCK_RECORDS {
                            driven.read(&[]);
                            blocks.extend(
                                driven
                                    .player()
                                    .slayer
                                    .cage_plays()
                                    .iter()
                                    .filter(|play| play.fragment.starts_with(BLOCK_FRAGMENT))
                                    .filter_map(|play| play.sequence),
                            );
                        }
                        assert!(!blocks.is_empty(), "{case}: the block plays");
                        for sequence in blocks {
                            assert!(
                                slayer
                                    .sequence_tags(sequence)
                                    .iter()
                                    .any(|tag| tag.eq_ignore_ascii_case(SLAYER_SHIELD_TAG)),
                                "{case}: the block plays the shield row: {sequence}"
                            );
                        }
                    }
                }
            }

            /// Live 2026-12-12 (PC, sim-4, 03:29:55 to 03:30:54 UTC): the server put a drawn
            /// flail with a shield away at the inventory's open message and drew it again at
            /// the close message, while the `Inventory` action still played its exit; its
            /// state activity unset the drawn hand's paper doll tags (`playeractions_inventory`
            /// `Inventory`, `SourceTags` `ACTIVE_MAIN_HAND_WEAPON` and `ACTIVE_OFF_HAND_WEAPON`,
            /// on exit `Keep`), and every block after it played the bare one-handed rows
            /// (`4449`, `1048`, `5007`) where the client played the shield block. The
            /// inventory's own `Sheathe` puts the weapon away and its `AutoUnsheathe` draws it
            /// again after the exit (retail `9401_tutorialfood` 36.336 s), so the block after it
            /// plays the shield rows, with keyboard and controller. Live 2026-12-12 (sim-3,
            /// 02:48:58 to 02:49:06 UTC): after the sheathe key the blocks played the bare rows
            /// too; the block draws a sheathed weapon and sets its hands' tags (`Block_UpperBody`
            /// `Sheathe` and `SourceTags` `PaperdollSlot` on enter), so it plays the shield rows.
            #[test]
            fn a_block_after_the_inventory_or_a_sheathe_plays_the_shield_rows() {
                use nw_content::player_slayer::PlayerSlayer;
                /// Past the sword's draw.
                const DRAWN_MS: u64 = 2_000;
                /// How long the inventory screen stays open.
                const OPEN_MS: u64 = 3_000;
                /// Past the inventory's exit and the hand's return after the close.
                const BACK_MS: u64 = 1_500;
                /// The client's input while the inventory screen is open.
                const LOADOUT_OPEN: &str = "Player_LoadoutOpen";
                /// A client record's frame, ms.
                const FRAME_MS: u64 = 33;
                /// The block's upper-body fragments start so.
                const BLOCK_FRAGMENT: &str = "Block_UpperBody";
                /// The shield's stance tag, as the slayer table writes its sequences' tags.
                const SLAYER_SHIELD_TAG: &str = "shield_oh";
                /// Records the block key is held.
                const BLOCK_RECORDS: usize = 20;
                let slayer =
                    PlayerSlayer::load(&nw_content::layout::repo_layout()).expect("player slayer");
                let loadout = |driven: &mut Driven, looking: bool| {
                    let message = ClientFacetMsg::LookingThroughLoadout {
                        header: FacetHeader::of(nw_messages::facet::component::PLAYER, PLAYER),
                        looking,
                    };
                    let at = NOW + driven.now_ms();
                    driven
                        .world
                        .facet_message(&connection(PLAYER), message, at)
                        .expect("the loadout message");
                };
                for (device, by_inventory) in [
                    (InputDevice::Keys, true),
                    (InputDevice::Pad, true),
                    (InputDevice::Keys, false),
                    (InputDevice::Pad, false),
                ] {
                    let case = format!("{device:?} inventory {by_inventory}");
                    let mut driven = Driven::new(
                        RETAIL,
                        &[Armed::of(SWORD, &[]).with_shield(KITE_SHIELD_CLASS)],
                    );
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    let open_input = (0..)
                        .zip(driven.world.combat.data.ability_inputs_on(|_| true))
                        .find_map(|(number, input)| (input == LOADOUT_OPEN).then_some(number))
                        .expect("the loadout input");
                    driven.read(&[ClientKey::Weapon1]);
                    driven.idle_until(driven.now_ms() + DRAWN_MS);
                    assert!(driven.drawn(), "{case}: the sword is out");
                    if by_inventory {
                        loadout(&mut driven, true);
                        let opened_ms = driven.now_ms();
                        while driven.now_ms() < opened_ms + OPEN_MS {
                            driven.raw_step(&[open_input], FRAME_MS);
                        }
                        assert!(!driven.drawn(), "{case}: the inventory put the sword away");
                        loadout(&mut driven, false);
                        driven.idle_until(driven.now_ms() + BACK_MS);
                        assert!(driven.drawn(), "{case}: the sword is out again");
                    } else {
                        driven.read(&[ClientKey::Sheathe]);
                        driven.idle_until(driven.now_ms() + BACK_MS);
                        assert!(!driven.drawn(), "{case}: the sheathe put the sword away");
                    }
                    driven.hold(RIGHT_BUTTON);
                    let mut blocks: Vec<u32> = Vec::new();
                    for _ in 0..BLOCK_RECORDS {
                        driven.read(&[]);
                        blocks.extend(
                            driven
                                .player()
                                .slayer
                                .cage_plays()
                                .iter()
                                .filter(|play| play.fragment.starts_with(BLOCK_FRAGMENT))
                                .filter_map(|play| play.sequence),
                        );
                    }
                    assert!(!blocks.is_empty(), "{case}: the block plays");
                    for sequence in blocks {
                        assert!(
                            slayer
                                .sequence_tags(sequence)
                                .iter()
                                .any(|tag| tag.eq_ignore_ascii_case(SLAYER_SHIELD_TAG)),
                            "{case}: the block plays the shield row: {sequence} with {:?}",
                            driven.tags()
                        );
                    }
                }
            }

            /// Live 2026-12-12 (PC, sim-3 02:30:17.725 UTC record 9360, sim-4 03:17:35.524 and
            /// 03:22:20.194): a crouch press with the inventory open crouched our body alone;
            /// the client's `ToggleCrouch` does not start with the loadout open
            /// (`playeractions_postureinput.actionlist`: `Not IfIsLoadoutOpen`), and the player
            /// ran on at the crouch pace, 2.5 m/s, for minutes. The body takes the posture the
            /// lists set: a press with the inventory open keeps it standing, a press after it
            /// crouches, with keyboard and controller.
            #[test]
            fn a_crouch_press_with_the_inventory_open_keeps_the_body_standing() {
                use nw_sim_core::Posture;
                /// The client's input while the inventory screen is open, and the crouch press
                /// that each device's crouch key sets.
                const LOADOUT_OPEN: &str = "Player_LoadoutOpen";
                const CROUCH_PRESS: &str = "crouch_toggle_virtual";
                /// A client record's frame, ms.
                const FRAME_MS: u64 = 33;
                /// Records the inventory stays open after the press, and past the change.
                const SETTLE_RECORDS: usize = 30;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    let number = |driven: &Driven, name: &str| {
                        (0..)
                            .zip(driven.world.combat.data.ability_inputs_on(|_| true))
                            .find_map(|(number, input)| (input == name).then_some(number))
                            .unwrap_or_else(|| panic!("no input {name}"))
                    };
                    let (open, crouch) =
                        (number(&driven, LOADOUT_OPEN), number(&driven, CROUCH_PRESS));
                    let posture = |driven: &Driven| driven.player().tracked.posture();
                    let message = |looking: bool| ClientFacetMsg::LookingThroughLoadout {
                        header: FacetHeader::of(nw_messages::facet::component::PLAYER, PLAYER),
                        looking,
                    };
                    let at = NOW + driven.now_ms();
                    driven
                        .world
                        .facet_message(&connection(PLAYER), message(true), at)
                        .expect("the open");
                    driven.raw_step(&[open, crouch], FRAME_MS);
                    for _ in 0..SETTLE_RECORDS {
                        driven.raw_step(&[open], FRAME_MS);
                    }
                    assert_eq!(posture(&driven), Posture::Stand, "{device:?}: open");
                    let at = NOW + driven.now_ms();
                    driven
                        .world
                        .facet_message(&connection(PLAYER), message(false), at)
                        .expect("the close");
                    for _ in 0..SETTLE_RECORDS {
                        driven.raw_step(&[], FRAME_MS);
                    }
                    driven.raw_step(&[crouch], FRAME_MS);
                    for _ in 0..SETTLE_RECORDS {
                        driven.raw_step(&[], FRAME_MS);
                    }
                    assert_eq!(posture(&driven), Posture::Crouch, "{device:?}: closed");
                }
            }

            /// Live 2026-12-11 (VM, client trace `ownaction-body-20261211a`, 18:29:19 UTC,
            /// records 10860 to 10914): through the great axe's Whirlwind the client body went
            /// about 3 m with the forward key held, ours stood, and the client was taken back
            /// 3.1 m. `GreatAxe_Whirlwind` (`playeractions_ability_greataxe.actionlist`) moves the
            /// body by the keys: its `CharacterRelativeMovement` gives 4 m/s on the
            /// `Whirlwind_Translation` marker and 0.25 m/s else. The keys move the body through
            /// the spin, with keyboard and controller.
            #[test]
            fn the_keys_move_the_body_through_a_great_axe_whirlwind() {
                use crate::combat::test_support::GREAT_AXE;
                /// The Whirlwind ability.
                const WHIRLWIND: &str = "Ability_Greataxe_Whirlwind";
                /// The Whirlwind's action.
                const WHIRLWIND_ACTION: &str = "GreatAxe_Whirlwind";
                /// The pad's left stick straight ahead.
                const STICK_AHEAD: [f32; 2] = [0.0, 1.0];
                /// Records after the key: the spin starts.
                const START_RECORDS: usize = 3;
                /// Records of the spin that the test walks (1 s).
                const SPIN_RECORDS: usize = 30;
                /// The least the keys take the body in that second, m: the spin's speed is 4 m/s
                /// on its translation marker and 0.25 m/s off it.
                const LEAST_SPIN_MOVE_M: f32 = 1.0;
                /// The most: 4 m/s for the whole second (not the run's or the sprint's speed).
                const MOST_SPIN_MOVE_M: f32 = 4.0;
                let place = |driven: &Driven| {
                    driven
                        .world
                        .world
                        .get::<Body>(driven.entity)
                        .expect("body")
                        .motion
                        .position()
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(GREAT_AXE, &[WHIRLWIND])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    driven.idle_until(driven.now_ms() + TICK_MS);
                    driven.read(&[ClientKey::Ability1]);
                    for _ in 0..START_RECORDS {
                        driven.read(&[]);
                    }
                    assert!(
                        driven
                            .running()
                            .iter()
                            .any(|action| action.contains(WHIRLWIND_ACTION)),
                        "{device:?}: the Whirlwind runs: {:?}",
                        driven.running()
                    );
                    match device {
                        InputDevice::Pad => driven.tilt(STICK_AHEAD),
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                    }
                    let from = place(&driven);
                    for _ in 0..SPIN_RECORDS {
                        driven.read(&[]);
                    }
                    let moved = place(&driven).horizontal_distance(from);
                    assert!(
                        (LEAST_SPIN_MOVE_M..=MOST_SPIN_MOVE_M).contains(&moved),
                        "{device:?}: the keys move the body through the spin at its speed: \
                         {moved} m, {:?}",
                        driven.running()
                    );
                }
            }

            /// The time, after the first record, that the first running action or fragment named
            /// `name` (any case) played, over the records of `keys_of`, `records` of them.
            fn first_play(
                driven: &mut Driven,
                keys_of: impl Fn(u64) -> Vec<ClientKey>,
                records: u64,
                name: &str,
            ) -> (Option<u64>, Vec<(u64, Read)>) {
                let start_ms = driven.now_ms() + TICK_MS;
                let mut first = None;
                let mut reads = Vec::new();
                for record in 0..records {
                    let read = driven.read(&keys_of(record));
                    let at = driven.now_ms() - start_ms;
                    let plays = driven.playing().into_iter().any(|(action, fragment)| {
                        action.eq_ignore_ascii_case(name) || fragment.eq_ignore_ascii_case(name)
                    });
                    if plays && first.is_none() {
                        first = Some(at);
                    }
                    reads.push((at, read));
                }
                (first, reads)
            }

            /// Live 2026-12-04 (`live-20261204f` 19:34:30 and 19:35:15 UTC): the ice gauntlet's
            /// Wind Chill goes on to `IceMagic_WindChill_AimSubState` at 333 ms (the client's frost
            /// play) and to `IceMagic_WindChill_Outro` at 2,333 ms; the fire staff's Flame Thrower
            /// goes on to `Ability_Fire_Staff_FlameThrower_Outro` at the second press (1,500 ms),
            /// and the ability ends after it.
            #[test]
            fn wind_chill_aims_then_ends_in_its_outro_and_a_second_flame_thrower_press_ends_it() {
                const WIND_CHILL: &str = "IceMagic_WindChill";
                const FLAME_THROWER: &str = "Ability_Firestaff_FlameThrower";
                const WIND_CHILL_RECORDS: u64 = 110;
                const FLAME_RECORDS: u64 = 90;
                const CANCEL_RECORD: u64 = 45;
                const AIM_MS: [u64; 2] = [300, 450];
                const OUTRO_MS: [u64; 2] = [2_200, 2_500];
                const CANCEL_MS: [u64; 2] = [1_450, 1_650];
                let pressed_at = |at: &[u64]| {
                    let at = at.to_vec();
                    move |record| {
                        if at.contains(&record) {
                            vec![Q]
                        } else {
                            Vec::new()
                        }
                    }
                };
                let wind_chill = || Driven::new(RETAIL, &[Armed::of(ICE_GAUNTLET, &[WIND_CHILL])]);
                let (aim, _) = first_play(
                    &mut wind_chill(),
                    pressed_at(&[0]),
                    WIND_CHILL_RECORDS,
                    "IceMagic_WindChill_AimSubState",
                );
                assert!(
                    aim.is_some_and(|ms| (AIM_MS[0]..=AIM_MS[1]).contains(&ms)),
                    "Wind Chill aims at about 333 ms: {aim:?}"
                );
                let (outro, _) = first_play(
                    &mut wind_chill(),
                    pressed_at(&[0]),
                    WIND_CHILL_RECORDS,
                    "IceMagic_WindChill_Outro",
                );
                assert!(
                    outro.is_some_and(|ms| (OUTRO_MS[0]..=OUTRO_MS[1]).contains(&ms)),
                    "Wind Chill's outro at about 2,333 ms: {outro:?}"
                );
                let mut flame = Driven::new(RETAIL, &[Armed::of(FIRE_STAFF, &[FLAME_THROWER])]);
                let (cancel, reads) = first_play(
                    &mut flame,
                    pressed_at(&[0, CANCEL_RECORD]),
                    FLAME_RECORDS,
                    "Ability_Fire_Staff_FlameThrower_Outro",
                );
                assert!(
                    cancel.is_some_and(|ms| (CANCEL_MS[0]..=CANCEL_MS[1]).contains(&ms)),
                    "Flame Thrower's outro at the second press: {cancel:?}"
                );
                let crc = lowercase_crc32(FLAME_THROWER);
                let ended = reads
                    .iter()
                    .find(|(_, read)| performs(&read.events).contains(&(false, crc)))
                    .map(|(at, _)| *at);
                assert!(
                    ended.is_some_and(|ms| cancel.is_some_and(|cancel| ms > cancel)),
                    "Flame Thrower ends after its outro: outro {cancel:?}, end {ended:?}"
                );
            }

            /// Live 2026-12-04 (`live-20261204f` 19:36:08 to 19:36:11 UTC): Shooter's Stance's
            /// click in the aim plays `Musket_ShootersStance_Shoot`, and the stance ends some
            /// 433 ms after it, as the musket moves on to its basic reload
            /// (`Firearm_Reload_SubState`), while the right button stays held. No action performs
            /// the ability here: the list's only `PerformActiveAbility` of it is in
            /// `ApplyCooldownIfExitShootersStance`, under `IfNumUsedFreeCooldowns` above 0
            /// (`playeractions_ability_musket.actionlist`, build 25810808).
            #[test]
            fn shooters_stance_shoots_at_the_click_and_ends_as_the_reload_starts() {
                const STANCE_RECORDS: u64 = 100;
                /// The reload starts this soon after the shot.
                const RELOAD_AFTER_SHOT_MS: u64 = 600;
                const SHOOT: &str = "Musket_ShootersStance_Shoot";
                const RELOAD: &str = "Firearm_Reload_SubState";
                let mut driven = musket(STANCE);
                driven.hold(RIGHT_BUTTON);
                let (mut shot, mut reload) = (None, None);
                for record in 0..STANCE_RECORDS {
                    driven.read(&step_keys(&STANCE_STEPS, record));
                    let at = driven.now_ms();
                    let plays = driven.playing();
                    let plays_action = |name: &str| plays.iter().any(|(action, _)| action == name);
                    if shot.is_none() && plays_action(SHOOT) {
                        shot = Some(at);
                    }
                    if shot.is_some() && reload.is_none() && plays_action(RELOAD) {
                        reload = Some(at);
                    }
                }
                let shot = shot.expect("the click shoots");
                assert!(
                    reload
                        .is_some_and(|start| start > shot && start <= shot + RELOAD_AFTER_SHOT_MS),
                    "the reload follows the shot with the aim held: shot {shot}, reload {reload:?}"
                );
            }

            /// The hold records of the shortest pull of a pad's attack trigger. Observed: the 33
            /// pad attack presses of the live replays `runner1-a`, `runner1-b` and `rubber1` held
            /// 2 to 145 records, 5 of them 2.
            const PAD_TRIGGER_TAP_HOLDS: usize = 2;

            /// The action of `weapon`'s basic shot in the world of `driven`: its aimed shot when
            /// `aimed`, else its hip shot.
            fn shot_action(driven: &Driven, weapon: Weapon, aimed: bool) -> String {
                let stance = driven
                    .world
                    .combat
                    .data
                    .stance(weapon.stance())
                    .expect("the weapon's stance");
                let shot = if aimed {
                    stance.aimed_attack(AttackKind::Light)
                } else {
                    stance.attack(AttackKind::Light)
                };
                shot.expect("the shot").action.clone()
            }

            /// The attacks that `reads` started, in order.
            fn swings_of(reads: Vec<(u64, Read)>) -> Vec<(String, u64)> {
                reads
                    .into_iter()
                    .flat_map(|(_, read)| read.swings)
                    .collect()
            }

            /// Retail bow (rifle study 2026-11-20, 1,195 ledgers): 29 hip presses held 167 to
            /// 1,000 ms each sent the hip shot `16=33 18=4720` at the press, and none a melee
            /// start. Live 2026-11-20: ours read the hold as the charged attack and swung
            /// `Bow_Gunbutt` 0.27 s after the press; no arrow flew, and the swing held off the
            /// next hip shots. The shot starts with its fragment, at the start of the press
            /// record's frame ([`fragment_start_ms`], [`hit_start_ms`]).
            #[test]
            fn a_bow_hip_press_held_past_the_charge_shoots_its_hip_shot_with_keyboard_and_controller()
             {
                /// A hold of 330 ms: past the stance's 167 ms charge.
                const HOLD_RECORDS: usize = 10;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                    driven.device = device;
                    driven.press(CLICK, Some(HOLD_RECORDS));
                    let pressed_ms = driven.now_ms() + TICK_MS;
                    let swings = swings_of(driven.idle_until(pressed_ms + RUN_MS));
                    assert_eq!(
                        swings,
                        [(
                            shot_action(&driven, BOW, false),
                            fragment_start_ms(pressed_ms)
                        )],
                        "{device:?}: the hip shot at the press, no swing"
                    );
                }
            }

            /// A bow hip click plays its aim pose one record after the hip shot's start record:
            /// the shot's `EnableAiming` marker (2/30 s) sets `HipAim`, which `AimPose` needs.
            /// Observed (retail own ledgers, `seqmine-2026-11-17/attackseq3`): the aim layer
            /// (`19=46 21=4170`) started 1 record after the hip shot (`17` of `18=4720`) in 247
            /// of 247 hip shots. Live 2026-12-09 22:10 UTC (patched client trace, records 5354 to
            /// 5406): the client started the aim pose 1 record after the shot, ours 2; the client
            /// took the server's state for each such record, lost its shot, and replayed the
            /// server's: the hip shot looked like rapid fire.
            #[test]
            fn a_bow_hip_click_plays_its_aim_pose_one_record_after_the_shot_with_keyboard_and_controller()
             {
                const HIP_SHOT: &str = "Bow_Shoot_HipFire";
                const AIM_POSE: &str = "AimPose";
                /// A live click: down in its press record and the next, up in the third.
                const CLICK_RECORDS: usize = 2;
                const AIM_AFTER_SHOT_RECORDS: usize = 1;
                const WATCH_RECORDS: usize = 10;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    driven.press(CLICK, Some(CLICK_RECORDS));
                    let (mut shot, mut aim) = (None, None);
                    for record in 0..WATCH_RECORDS {
                        driven.read(&[]);
                        if shot.is_none() && driven.runs(HIP_SHOT) {
                            shot = Some(record);
                        }
                        if aim.is_none() && driven.runs(AIM_POSE) {
                            aim = Some(record);
                        }
                    }
                    let shot = shot.expect("the click shoots at the hip");
                    assert_eq!(
                        aim,
                        Some(shot + AIM_AFTER_SHOT_RECORDS),
                        "{device:?}: the aim pose one record after the shot at record {shot}"
                    );
                }
            }

            /// A bow hip click over a sprint keeps the sprint on the body layer in the shot's
            /// record; the body goes to the strafe in the next record. Observed (retail client
            /// traces 2026-12-16 b and d, records 7015 and 4420): layer 0 kept `Sprint_Bow` or
            /// `Sprint_Start_Bow` in the shot's start record and played `Strafe_Bow_HipAim` in the
            /// next, 2 of 2. Live 2026-12-17 12:10:28 UTC (patched client trace, record 40139):
            /// ours played `Strafe_Bow` in the shot's record, the client took the server's state,
            /// lost its own shot, and each record after it fought the server's shot: the hip
            /// shot looked like rapid fire.
            #[test]
            fn a_bow_hip_click_over_a_sprint_keeps_the_sprint_in_its_record_with_keyboard_and_controller()
             {
                const HIP_SHOT: &str = "Bow_Shoot_HipFire";
                const SPRINT_FRAGMENTS: [&str; 2] = ["Sprint", "Sprint_Start"];
                const BODY_LAYER: u8 = 0;
                /// A long sprint, and the live shot 7 records into the sprint start.
                const SPRINT_RECORDS: [usize; 2] = [90, 7];
                /// A live click: down in its press record and the next, up in the third.
                const CLICK_RECORDS: usize = 2;
                const WATCH_RECORDS: usize = 6;
                /// The forward way and the live side way (the left key).
                const WAYS: [(ClientKey, [f32; 2]); 2] = [
                    (ClientKey::Forward, [0.0, 1.0]),
                    (ClientKey::Left, [-1.0, 0.0]),
                ];
                let body = |driven: &Driven| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == BODY_LAYER)
                        .map(|play| play.fragment.clone())
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (key, stick) in WAYS {
                        for sprint_records in SPRINT_RECORDS {
                            let case = format!("{device:?} {key:?} after {sprint_records} records");
                            let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                            driven.device = device;
                            driven.frame_s = CLIENT_FRAME_S;
                            match device {
                                InputDevice::Keys => driven.hold(key),
                                _ => driven.tilt(stick),
                            }
                            for _ in 0..sprint_records {
                                driven.read(&[]);
                            }
                            assert!(
                                body(&driven)
                                    .is_some_and(|own| SPRINT_FRAGMENTS.contains(&own.as_str())),
                                "{case}: it sprints: {:?}",
                                driven.running()
                            );
                            driven.press(CLICK, Some(CLICK_RECORDS));
                            let mut bodies = Vec::new();
                            for _ in 0..WATCH_RECORDS {
                                driven.read(&[]);
                                bodies.push((driven.runs(HIP_SHOT), body(&driven)));
                                if driven.runs(HIP_SHOT)
                                    && bodies.len() > 1
                                    && bodies[bodies.len() - 2].0
                                {
                                    break;
                                }
                            }
                            let shot = bodies
                                .iter()
                                .position(|(shoots, _)| *shoots)
                                .expect("the click shoots at the hip");
                            assert!(
                                bodies[shot]
                                    .1
                                    .as_deref()
                                    .is_some_and(|own| SPRINT_FRAGMENTS.contains(&own)),
                                "{case}: the sprint in the shot's record: {bodies:?}"
                            );
                            assert!(
                                bodies.get(shot + 1).is_some_and(|(_, own)| own
                                    .as_deref()
                                    .is_some_and(|own| !SPRINT_FRAGMENTS.contains(&own))),
                                "{case}: the strafe in the next record: {bodies:?}"
                            );
                        }
                    }
                }
            }

            /// A bow aim from a sprint plays the bow aim sequence on the aim layer from its first
            /// record and the aim strafe on the body from the next. Observed (retail client
            /// traces 2026-12-16 b and d): `Aim_Bow_Aim` (420) or `Aim_Bow_Aim_Idle` (421) from
            /// the aim's install record in 17 of 17, and `Strafe_Bow_Aim` (1245) in the record
            /// after a sprint start. Live 2026-12-17 records 3545 to 3547: ours played the plain
            /// `Aim` (386) and `Strafe_Bow` (2746) until its late `Aim` tag, and the client took
            /// the server's state.
            #[test]
            fn a_bow_aim_from_a_sprint_plays_the_bow_aim_at_once_with_keyboard_and_controller() {
                const READY: &str = "Bow_ReadyWeapon";
                const AIM_LAYER: u8 = 2;
                const BODY_LAYER: u8 = 0;
                const AIM_BOW_AIM: u32 = 420;
                const STRAFE_BOW_AIM: u32 = 1245;
                /// The live sprint start: the aim came 15 records in.
                const SPRINT_RECORDS: usize = 15;
                const WATCH_RECORDS: usize = 10;
                let sequence = |driven: &Driven, layer: u8| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == layer)
                        .and_then(|play| play.sequence)
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt([0.0, 1.0]),
                    }
                    for _ in 0..SPRINT_RECORDS {
                        driven.read(&[]);
                    }
                    driven.hold(RIGHT_BUTTON);
                    let mut records = Vec::new();
                    for _ in 0..WATCH_RECORDS {
                        driven.read(&[]);
                        records.push((
                            driven.runs(READY),
                            sequence(&driven, AIM_LAYER),
                            sequence(&driven, BODY_LAYER),
                        ));
                    }
                    let aim = records
                        .iter()
                        .position(|(ready, ..)| *ready)
                        .unwrap_or_else(|| panic!("{device:?}: the bow aims: {records:?}"));
                    assert_eq!(
                        records[aim].1,
                        Some(AIM_BOW_AIM),
                        "{device:?}: the bow aim in the aim's record: {records:?}"
                    );
                    assert_eq!(
                        records.get(aim + 1).and_then(|record| record.2),
                        Some(STRAFE_BOW_AIM),
                        "{device:?}: the aim strafe in the next record: {records:?}"
                    );
                }
            }

            /// A bow aim let go with forward held sprints again within 3 records. Observed
            /// (retail client trace 2026-12-16 d): `Sprint_Start_Bow` 3 records after the release
            /// in 2 of 2. Live 2026-12-17 records 3861, 3934 and 4149: ours kept `Strafe_Bow` to
            /// the bow lower's end (11 records) and the client took the server's state.
            #[test]
            fn a_bow_aim_let_go_while_moving_sprints_again_soon_with_keyboard_and_controller() {
                const BODY_LAYER: u8 = 0;
                /// `Sprint` and `Sprint_Start`: the sprint states, counted from 0.
                const SPRINT_STATE: u8 = 25;
                /// Long enough for the sprint mode, then the aim.
                const SPRINT_RECORDS: usize = 60;
                const AIM_RECORDS: usize = 30;
                /// Retail's sprint start, records after the release record.
                const SPRINT_WITHIN_RECORDS: usize = 3;
                let body_state = |driven: &Driven| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == BODY_LAYER)
                        .map(|play| play.state)
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt([0.0, 1.0]),
                    }
                    for _ in 0..SPRINT_RECORDS {
                        driven.read(&[]);
                    }
                    assert_eq!(
                        body_state(&driven),
                        Some(SPRINT_STATE),
                        "{device:?}: it sprints"
                    );
                    driven.hold(RIGHT_BUTTON);
                    for _ in 0..AIM_RECORDS {
                        driven.read(&[]);
                    }
                    assert_ne!(
                        body_state(&driven),
                        Some(SPRINT_STATE),
                        "{device:?}: it aims"
                    );
                    driven.let_go(RIGHT_BUTTON);
                    let mut states = Vec::new();
                    for _ in 0..=SPRINT_WITHIN_RECORDS {
                        driven.read(&[]);
                        states.push(body_state(&driven));
                    }
                    assert!(
                        states.contains(&Some(SPRINT_STATE)),
                        "{device:?}: the sprint by record {SPRINT_WITHIN_RECORDS}: {states:?}"
                    );
                }
            }

            /// A jump while the bow or the musket aims plays the strafe jump; one with no aim the
            /// jump. Observed (the patched client traces, the client's own jump starts): the aimed
            /// jump played `Jump_Strafe` in 10 of 10 (`_2H_Ranged_ForwardNav` 2026,
            /// `_Bow_ForwardNav` 754) and the other `JumpV2` in 87 of 87 (2021, 2339). Live
            /// 2026-12-17 records 2587 and 3630: ours sent `JumpV2` at each aimed jump.
            #[test]
            fn an_aimed_jump_plays_the_strafe_jump_with_keyboard_and_controller() {
                const BODY_LAYER: u8 = 0;
                const JUMP_STATE: u8 = 13;
                const AIM_RECORDS: usize = 20;
                const WATCH_RECORDS: usize = 6;
                /// The weapon, its strafe jump and its jump, forward.
                const CASES: [(Weapon, u32, u32); 2] = [(MUSKET, 2026, 2021), (BOW, 754, 2339)];
                let jump_sequence = |driven: &mut Driven| {
                    driven.press(ClientKey::Jump, None);
                    (0..WATCH_RECORDS).find_map(|_| {
                        driven.read(&[]);
                        driven
                            .player()
                            .slayer
                            .cage_plays()
                            .iter()
                            .find(|play| play.layer == BODY_LAYER && play.state == JUMP_STATE)
                            .and_then(|play| play.sequence)
                    })
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (weapon, strafe_jump, jump) in CASES {
                        for aimed in [true, false] {
                            let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                            driven.device = device;
                            driven.frame_s = CLIENT_FRAME_S;
                            match device {
                                InputDevice::Keys => driven.hold(ClientKey::Forward),
                                _ => driven.tilt([0.0, 1.0]),
                            }
                            for _ in 0..AIM_RECORDS {
                                driven.read(&[]);
                            }
                            if aimed {
                                driven.hold(RIGHT_BUTTON);
                                for _ in 0..AIM_RECORDS {
                                    driven.read(&[]);
                                }
                            }
                            let played = jump_sequence(&mut driven);
                            let expected = if aimed { strafe_jump } else { jump };
                            assert_eq!(
                                played,
                                Some(expected),
                                "{device:?} {weapon:?} aimed {aimed}: {:?}",
                                driven.running()
                            );
                        }
                    }
                }
            }

            /// A jump in the reload after an aimed shot, with the aim still held, plays the strafe
            /// jump: no aim action runs then, yet the reload still aims down the sights.
            /// Observed (retail own states, 990 ledgers and own capture `Local2Retail-movement-01`):
            /// a bow or musket jump with the upper layer in the reload (state 38) played
            /// `Jump_Strafe` in 6 of 6. Live 2026-12-17 (records 2017 and 2074 of the capture):
            /// ours sent `JumpV2` at two bow reload jumps and the client was taken over.
            #[test]
            fn a_jump_in_the_reload_of_an_aimed_shot_plays_the_strafe_jump_with_keyboard_and_controller()
             {
                const BODY_LAYER: u8 = 0;
                const UPPER_LAYER: u8 = 1;
                const JUMP_STATE: u8 = 13;
                const RELOAD_STATE: u8 = 38;
                const AIM_RECORDS: usize = 30;
                const SHOT_HOLD_RECORDS: usize = 2;
                const WATCH_RECORDS: usize = 40;
                const JUMP_WATCH_RECORDS: usize = 4;
                /// The weapon and its forward strafe jump.
                const CASES: [(Weapon, u32); 2] = [(MUSKET, 2026), (BOW, 754)];
                let layer_state = |driven: &Driven, layer: u8| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == layer)
                        .map(|play| (play.state, play.sequence))
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (weapon, strafe_jump) in CASES {
                        let case = format!("{device:?} {weapon:?}");
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        driven.device = device;
                        driven.frame_s = CLIENT_FRAME_S;
                        match device {
                            InputDevice::Keys => driven.hold(ClientKey::Forward),
                            _ => driven.tilt([0.0, 1.0]),
                        }
                        driven.hold(RIGHT_BUTTON);
                        for _ in 0..AIM_RECORDS {
                            driven.read(&[]);
                        }
                        driven.press(ClientKey::Attack, Some(SHOT_HOLD_RECORDS));
                        let reloads = (0..WATCH_RECORDS).any(|_| {
                            driven.read(&[]);
                            layer_state(&driven, UPPER_LAYER)
                                .is_some_and(|(state, _)| state == RELOAD_STATE)
                        });
                        assert!(
                            reloads,
                            "{case}: no reload after the shot: {:?}",
                            driven.running()
                        );
                        driven.press(ClientKey::Jump, None);
                        let jumped = (0..JUMP_WATCH_RECORDS).find_map(|_| {
                            driven.read(&[]);
                            layer_state(&driven, BODY_LAYER)
                                .filter(|(state, _)| *state == JUMP_STATE)
                                .and_then(|(_, sequence)| sequence)
                        });
                        assert_eq!(jumped, Some(strafe_jump), "{case}: {:?}", driven.running());
                    }
                }
            }

            /// An aim press with the musket sheathed in a sprint start draws it, and in the
            /// record of the draw the sprint start plays its two-hand ranged clip
            /// (`Sprint_Start_2H_Ranged`) under the gun's raise. Observed (live 2026-12-17, client
            /// trace record 889): the client's `Sprint_Start` of record 874 went from
            /// `Sprint_Start` (`2793`) to `Sprint_Start_2H_Ranged` (`1854`) with
            /// `Firearm_ReadyWeapon_UpperBody` (`3543`); ours kept `2793`, the client lost its aim
            /// in the take-over and restarted the raise in each record after it.
            #[test]
            fn a_sheathed_musket_aimed_in_a_sprint_start_plays_the_ranged_sprint_start_with_keyboard_and_controller()
             {
                const BODY_LAYER: u8 = 0;
                const UPPER_LAYER: u8 = 1;
                const SPRINT_START_STATE: u8 = 25;
                const READY_STATE: u8 = 35;
                /// `Sprint_Start_2H_Ranged`.
                const RANGED_SPRINT_START: u32 = 1854;
                /// Past the sheathe's end.
                const SHEATHED_MS: u64 = 2_000;
                const SPRINT_RECORDS: usize = 4;
                const DRAW_WATCH_RECORDS: usize = 10;
                let layer_state = |driven: &Driven, layer: u8| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == layer)
                        .map(|play| (play.state, play.sequence))
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let case = format!("{device:?}");
                    let mut driven = Driven::new(RETAIL, &[Armed::of(MUSKET, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    driven.read(&[ClientKey::Sheathe]);
                    driven.idle_until(driven.now_ms() + SHEATHED_MS);
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt([0.0, 1.0]),
                    }
                    for _ in 0..SPRINT_RECORDS {
                        driven.read(&[]);
                    }
                    assert_eq!(
                        layer_state(&driven, BODY_LAYER).map(|(state, _)| state),
                        Some(SPRINT_START_STATE),
                        "{case}: the sprint start: {:?}",
                        driven.running()
                    );
                    driven.hold(RIGHT_BUTTON);
                    let drawn = (0..DRAW_WATCH_RECORDS).find_map(|_| {
                        driven.read(&[]);
                        layer_state(&driven, UPPER_LAYER)
                            .filter(|(state, _)| *state == READY_STATE)
                            .map(|_| layer_state(&driven, BODY_LAYER))
                    });
                    assert_eq!(
                        drawn,
                        Some(Some((SPRINT_START_STATE, Some(RANGED_SPRINT_START)))),
                        "{case}: {:?}",
                        driven.running()
                    );
                }
            }

            /// An aimed walk of the bow or the musket stops straight into the aimed idle, with no
            /// `Nav_Stop`. Observed (retail client traces 2026-12-16 a, b and d and 2026-12-17 a):
            /// 44 of 44 aimed walk stops (`Strafe_Bow_Aim`, `Strafe_2H_Ranged_Aim`) went to the
            /// aimed idle (`Idle_Bow_Aim`, `Idle_2H_Ranged_Aim`) and none played
            /// `Nav_Stop_*_Stand_Aim_Walk`; ours played it for 3 records (live 2026-12-17, 11
            /// take-overs).
            #[test]
            fn an_aimed_walk_stops_into_the_aimed_idle_with_keyboard_and_controller() {
                const BODY_LAYER: u8 = 0;
                const IDLE_STATE: u8 = 30;
                const AIM_RECORDS: usize = 40;
                const STOP_WATCH_RECORDS: usize = 3;
                /// The weapon and its aimed idle.
                const CASES: [(Weapon, u32); 2] = [(MUSKET, 4028), (BOW, 4007)];
                let body = |driven: &Driven| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == BODY_LAYER)
                        .map(|play| (play.state, play.sequence))
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (weapon, aimed_idle) in CASES {
                        let case = format!("{device:?} {weapon:?}");
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        driven.device = device;
                        driven.frame_s = CLIENT_FRAME_S;
                        driven.hold(RIGHT_BUTTON);
                        match device {
                            InputDevice::Keys => driven.hold(ClientKey::Forward),
                            _ => driven.tilt([0.0, 1.0]),
                        }
                        for _ in 0..AIM_RECORDS {
                            driven.read(&[]);
                        }
                        let walk = body(&driven);
                        match device {
                            InputDevice::Keys => driven.let_go(ClientKey::Forward),
                            _ => driven.tilt([0.0, 0.0]),
                        }
                        let bodies: Vec<_> = (0..STOP_WATCH_RECORDS)
                            .map(|_| {
                                driven.read(&[]);
                                body(&driven)
                            })
                            .collect();
                        let stop = bodies.iter().find(|play| **play != walk);
                        assert_eq!(
                            stop,
                            Some(&Some((IDLE_STATE, Some(aimed_idle)))),
                            "{case}: from {walk:?}: {bodies:?} {:?}",
                            driven.running()
                        );
                    }
                }
            }

            /// A bow hip shot from a sprint slows the body to the hip shot's 2.25 m/s
            /// (`Bow_Hipfire_Movespeed`), and the stop after it is the run stop
            /// `Nav_Stop_Bow_Stand_Run`. Observed (retail client traces 2026-12-16 d and
            /// 2026-12-17 a): 618 records of `Strafe_Bow_HipAim` under the hip shot at 2.24 m/s
            /// (median); the stop after a ranged strafe was the run stop in 36 of 42. Ours kept
            /// 5.5 m/s and stopped with `Nav_Stop_Bow_Stand_Sprint` (live 2026-12-17).
            #[test]
            fn a_bow_hip_shot_walks_at_the_hip_shot_speed_with_keyboard_and_controller() {
                const BODY_LAYER: u8 = 0;
                const UPPER_LAYER: u8 = 1;
                const SHOT_STATE: u8 = 32;
                const STOP_STATE: u8 = 26;
                /// `Nav_Stop_Bow_Stand_Run`.
                const RUN_STOP: u32 = 1267;
                /// The `Nav` row `Bow_Hipfire_Movespeed`, m/s.
                const HIP_FIRE_SPEED_MPS: f32 = 2.25;
                const SPEED_CLOSE_MPS: f32 = 0.05;
                const SPRINT_RECORDS: usize = 60;
                /// The records from 5.5 m/s to 2.25 m/s at the row's `Decel` 25, and some more.
                const SLOW_RECORDS: usize = 8;
                const SHOT_HOLD_RECORDS: usize = 2;
                const SHOT_WATCH_RECORDS: usize = 20;
                const STOP_WATCH_RECORDS: usize = 4;
                /// The records until `Nav_Start` gives way to `Nav` (733 ms), and some more.
                const NAV_WATCH_RECORDS: usize = 30;
                /// The running walk after `Nav_Start` (`playeractions_nav.actionlist`).
                const NAV_RUNNING: &str = "Nav:";
                let layer_state = |driven: &Driven, layer: u8| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == layer)
                        .map(|play| (play.state, play.sequence))
                };
                let speed = |driven: &Driven| {
                    let [right, forward] = driven.player().tracked.velocity();
                    right.hypot(forward)
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let case = format!("{device:?}");
                    let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt([0.0, 1.0]),
                    }
                    for _ in 0..SPRINT_RECORDS {
                        driven.read(&[]);
                    }
                    driven.press(ClientKey::Attack, Some(SHOT_HOLD_RECORDS));
                    let mut speeds = Vec::new();
                    for _ in 0..SHOT_WATCH_RECORDS {
                        driven.read(&[]);
                        if layer_state(&driven, UPPER_LAYER)
                            .is_some_and(|(state, _)| state == SHOT_STATE)
                        {
                            speeds.push(speed(&driven));
                        }
                    }
                    assert!(
                        speeds.len() > SLOW_RECORDS,
                        "{case}: the hip shot plays: {speeds:?} {:?}",
                        driven.running()
                    );
                    assert!(
                        speeds[SLOW_RECORDS..]
                            .iter()
                            .all(|speed| (speed - HIP_FIRE_SPEED_MPS).abs() < SPEED_CLOSE_MPS),
                        "{case}: the hip shot's speed: {speeds:?}"
                    );
                    driven.press(ClientKey::Attack, Some(SHOT_HOLD_RECORDS));
                    let walks_on = (0..NAV_WATCH_RECORDS).any(|_| {
                        driven.read(&[]);
                        driven
                            .running()
                            .iter()
                            .any(|running| running.starts_with(NAV_RUNNING))
                            && layer_state(&driven, UPPER_LAYER)
                                .is_some_and(|(state, _)| state == SHOT_STATE)
                    });
                    assert!(
                        walks_on,
                        "{case}: the walk under the hip shot: {:?}",
                        driven.running()
                    );
                    let walk = layer_state(&driven, BODY_LAYER);
                    match device {
                        InputDevice::Keys => driven.let_go(ClientKey::Forward),
                        _ => driven.tilt([0.0, 0.0]),
                    }
                    let stop = (0..STOP_WATCH_RECORDS).find_map(|_| {
                        driven.read(&[]);
                        layer_state(&driven, BODY_LAYER).filter(|play| Some(*play) != walk)
                    });
                    assert_eq!(
                        stop,
                        Some((STOP_STATE, Some(RUN_STOP))),
                        "{case}: {:?}",
                        driven.running()
                    );
                }
            }

            /// A bow hip shot in a sprint start, with forward let go 2 records later, stops with
            /// the run stop `Nav_Stop_Bow_Stand_Run` and keeps it to the stop's end: the `Sprint`
            /// that the walk's exit took out does not come back when the stop clears its `Run`
            /// ([`CageRunner::step`]). Observed (retail client traces 2026-12-16 a, b and d and
            /// 2026-12-17 a): 279 stops, no `Nav_Stop` clip changed to another inside one stop
            /// but at a weapon swap. Live 2026-12-17 23:26:37 UTC (patched client trace, records
            /// 4583 to 4594): ours went to `Nav_Stop_Bow_Stand_Sprint` after 8 records, and the
            /// take-over made the client's hip shots flip with the rest in each record.
            #[test]
            fn a_bow_hip_shot_in_a_sprint_start_keeps_the_run_stop_with_keyboard_and_controller() {
                const BODY_LAYER: u8 = 0;
                const STOP_STATE: u8 = 26;
                /// `Nav_Stop_Bow_Stand_Run`.
                const RUN_STOP: u32 = 1267;
                /// The live sprint start before the shot (records 4575 to 4582).
                const SPRINT_START_RECORDS: usize = 8;
                const SHOT_HOLD_RECORDS: usize = 2;
                /// The live records from the shot to the forward key's release (4583 to 4585).
                const FORWARD_AFTER_SHOT_RECORDS: usize = 2;
                /// The stop action (`playeractions_nav.actionlist`).
                const NAV_STOP: &str = "Nav_Stop:";
                const STOP_START_RECORDS: usize = 4;
                /// Past the stop's end at its `NavStop_Exit` (333 ms), and some more.
                const STOP_END_RECORDS: usize = 40;
                let body = |driven: &Driven| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == BODY_LAYER)
                        .map(|play| (play.state, play.sequence))
                };
                let stopping = |driven: &Driven| {
                    driven
                        .running()
                        .iter()
                        .any(|running| running.starts_with(NAV_STOP))
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let case = format!("{device:?}");
                    let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt([0.0, 1.0]),
                    }
                    for _ in 0..SPRINT_START_RECORDS {
                        driven.read(&[]);
                    }
                    driven.press(ClientKey::Attack, Some(SHOT_HOLD_RECORDS));
                    for _ in 0..FORWARD_AFTER_SHOT_RECORDS {
                        driven.read(&[]);
                    }
                    match device {
                        InputDevice::Keys => driven.let_go(ClientKey::Forward),
                        _ => driven.tilt([0.0, 0.0]),
                    }
                    let started = (0..STOP_START_RECORDS).any(|_| {
                        driven.read(&[]);
                        stopping(&driven)
                    });
                    assert!(started, "{case}: the stop: {:?}", driven.running());
                    let mut stop_plays = vec![body(&driven)];
                    while stopping(&driven) && stop_plays.len() < STOP_END_RECORDS {
                        driven.read(&[]);
                        stop_plays.push(body(&driven));
                    }
                    assert!(
                        stop_plays.len() < STOP_END_RECORDS,
                        "{case}: the stop ends: {stop_plays:?}"
                    );
                    assert!(
                        stop_plays
                            .iter()
                            .filter(|play| play.is_some_and(|(state, _)| state == STOP_STATE))
                            .all(|play| *play == Some((STOP_STATE, Some(RUN_STOP)))),
                        "{case}: {stop_plays:?}"
                    );
                }
            }

            /// A musket stop right after a dodge in the reload plays the sprint stop
            /// `Nav_Stop_2H_Ranged_Stand_Sprint` and keeps it to the stop's end: the reload that
            /// starts again after the roll puts on `Sprint_Delay_Timer`, and that delay does not
            /// stop `IfCanSprint` ([`super::cage`]). Observed (retail client trace 2026-12-16 d,
            /// records 6752 to 6822): hip shot, reload, `Dodge_Roll_Fast` at 6766, the reload
            /// again at 6780, `Strafe` at 6781, forward let go at 6784 and `Nav_Stop` on its
            /// `Sprint` row to 6822; ours played the `Run` row, then `Idle` while the client still
            /// stopped.
            #[test]
            fn a_musket_stop_after_a_dodge_in_the_reload_keeps_the_sprint_stop_with_keyboard_and_controller()
             {
                const BODY_LAYER: u8 = 0;
                const UPPER_LAYER: u8 = 1;
                const ROLL_STATE: u8 = 6;
                const STOP_STATE: u8 = 26;
                const RELOAD_STATE: u8 = 38;
                /// `Nav_Stop_2H_Ranged_Stand_Sprint`.
                const SPRINT_STOP: u32 = 1466;
                const RUN_RECORDS: usize = 30;
                const SHOT_HOLD_RECORDS: usize = 2;
                const WATCH_RECORDS: usize = 40;
                /// The retail records from the roll's end to the forward key's release (6781 to
                /// 6784).
                const FORWARD_AFTER_ROLL_RECORDS: usize = 3;
                const STOP_START_RECORDS: usize = 4;
                /// Past the stop's end, and some more.
                const STOP_END_RECORDS: usize = 60;
                let layer_state = |driven: &Driven, layer: u8| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == layer)
                        .map(|play| (play.state, play.sequence))
                };
                let in_state = |driven: &Driven, layer: u8, wanted: u8| {
                    layer_state(driven, layer).is_some_and(|(state, _)| state == wanted)
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let case = format!("{device:?}");
                    let mut driven = Driven::new(RETAIL, &[Armed::of(MUSKET, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    driven
                        .world
                        .world
                        .get_mut::<Player>(driven.entity)
                        .expect("player")
                        .tracked
                        .set_equip_load(nw_sim_core::equip_load::EquipLoad::Fast);
                    match device {
                        InputDevice::Keys => driven.hold(ClientKey::Forward),
                        _ => driven.tilt([0.0, 1.0]),
                    }
                    for _ in 0..RUN_RECORDS {
                        driven.read(&[]);
                    }
                    driven.press(ClientKey::Attack, Some(SHOT_HOLD_RECORDS));
                    let reloads = (0..WATCH_RECORDS).any(|_| {
                        driven.read(&[]);
                        in_state(&driven, UPPER_LAYER, RELOAD_STATE)
                    });
                    assert!(reloads, "{case}: the reload: {:?}", driven.running());
                    driven.press(ClientKey::Dodge, Some(1 + tap_holds(ClientKey::Dodge)));
                    let rolled = (0..WATCH_RECORDS).any(|_| {
                        driven.read(&[]);
                        in_state(&driven, BODY_LAYER, ROLL_STATE)
                    });
                    assert!(rolled, "{case}: the roll: {:?}", driven.running());
                    let rolled_out = (0..WATCH_RECORDS).any(|_| {
                        driven.read(&[]);
                        !in_state(&driven, BODY_LAYER, ROLL_STATE)
                    });
                    assert!(rolled_out, "{case}: the roll's end: {:?}", driven.running());
                    for _ in 0..FORWARD_AFTER_ROLL_RECORDS {
                        driven.read(&[]);
                    }
                    assert!(
                        in_state(&driven, UPPER_LAYER, RELOAD_STATE),
                        "{case}: the reload after the roll: {:?}",
                        driven.running()
                    );
                    match device {
                        InputDevice::Keys => driven.let_go(ClientKey::Forward),
                        _ => driven.tilt([0.0, 0.0]),
                    }
                    let started = (0..STOP_START_RECORDS).any(|_| {
                        driven.read(&[]);
                        in_state(&driven, BODY_LAYER, STOP_STATE)
                    });
                    assert!(started, "{case}: the stop: {:?}", driven.running());
                    let mut stop_plays = vec![layer_state(&driven, BODY_LAYER)];
                    while in_state(&driven, BODY_LAYER, STOP_STATE)
                        && stop_plays.len() < STOP_END_RECORDS
                    {
                        driven.read(&[]);
                        stop_plays.push(layer_state(&driven, BODY_LAYER));
                    }
                    assert!(
                        stop_plays.len() < STOP_END_RECORDS,
                        "{case}: the stop ends: {stop_plays:?}"
                    );
                    assert!(
                        stop_plays
                            .iter()
                            .filter(|play| play.is_some_and(|(state, _)| state == STOP_STATE))
                            .all(|play| *play == Some((STOP_STATE, Some(SPRINT_STOP)))),
                        "{case}: {stop_plays:?}"
                    );
                }
            }

            /// A forward jump while the bow or the musket aims lands with the strafe jump's
            /// landing, `Land_Strafe`, held 3 or 4 records, then walks aimed; the jump with no
            /// aim lands with the sprint landing. Observed (retail own states, 36 ledgers):
            /// after `Jump_Strafe` the landing played `Land_Strafe` in 73 starts and
            /// `Land_SprintV2` in none, held 3 or 4 records. Observed (own captures
            /// `Local2Retail-movement-01`, 2026-12-17): the retail server sent `Land_Strafe` after
            /// 13 of 13 aimed jumps, ours `Land_SprintV2` after 7 of 8.
            #[test]
            fn an_aimed_jump_lands_with_the_strafe_landing_with_keyboard_and_controller() {
                const BODY_LAYER: u8 = 0;
                const LAND_STATE: u8 = 11;
                const STRAFE_STATE: u8 = 26;
                const AIM_RECORDS: usize = 20;
                const WATCH_RECORDS: usize = 40;
                /// The retail holds of `Land_Strafe`, records.
                const LAND_RECORDS: std::ops::RangeInclusive<usize> = 3..=4;
                /// The weapon, its `Land_Strafe_*_ForwardNav` and its `Land_SprintV2_*_ForwardNav`.
                const CASES: [(Weapon, u32, u32); 2] = [(MUSKET, 3785, 4364), (BOW, 4278, 3614)];
                let body = |driven: &Driven| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == BODY_LAYER)
                        .map(|play| (play.state, play.sequence))
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (weapon, strafe_landing, sprint_landing) in CASES {
                        for aimed in [true, false] {
                            let case = format!("{device:?} {weapon:?} aimed {aimed}");
                            let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                            driven.device = device;
                            driven.frame_s = CLIENT_FRAME_S;
                            match device {
                                InputDevice::Keys => driven.hold(ClientKey::Forward),
                                _ => driven.tilt([0.0, 1.0]),
                            }
                            for _ in 0..AIM_RECORDS {
                                driven.read(&[]);
                            }
                            if aimed {
                                driven.hold(RIGHT_BUTTON);
                                for _ in 0..AIM_RECORDS {
                                    driven.read(&[]);
                                }
                            }
                            driven.press(ClientKey::Jump, None);
                            let mut bodies = Vec::new();
                            for _ in 0..WATCH_RECORDS {
                                driven.read(&[]);
                                bodies.push(body(&driven));
                            }
                            let landing = bodies
                                .iter()
                                .position(|play| play.is_some_and(|(state, _)| state == LAND_STATE))
                                .unwrap_or_else(|| panic!("{case}: no landing: {bodies:?}"));
                            let expected = if aimed {
                                strafe_landing
                            } else {
                                sprint_landing
                            };
                            assert_eq!(
                                bodies[landing],
                                Some((LAND_STATE, Some(expected))),
                                "{case}: {bodies:?}"
                            );
                            if aimed {
                                let held = bodies[landing..]
                                    .iter()
                                    .take_while(|play| play == &&bodies[landing])
                                    .count();
                                assert!(
                                    LAND_RECORDS.contains(&held),
                                    "{case}: held {held}: {bodies:?}"
                                );
                                assert_eq!(
                                    bodies[landing + held].map(|(state, _)| state),
                                    Some(STRAFE_STATE),
                                    "{case}: the aim walk after the landing: {bodies:?}"
                                );
                            }
                        }
                    }
                }
            }

            /// A slow roll with the aim held hands over to the aim walk after 7 records: the
            /// 8th record plays the strafe, the aim's upper body and the aim layer, and the body
            /// stands still in it and speeds up at the aim's 12 m/s² after it. Observed (retail
            /// client traces 2026-12-16 a, b and d): a roll followed by the aim lasted 6 or 7
            /// records in 22 of 22, and the first strafe record moved 0.00 m in 16 of 16, then
            /// 0.4, 0.8 and 1.2 m/s. Live 2026-12-17 20:19:26 and 20:20:05 UTC (records 3505 to
            /// 3513 and 4664 to 4672): ours rolled 9 records and slid on from 7.3 m/s; the client
            /// was pulled ahead, sprinted out of its aim and took ours over each record.
            #[test]
            fn a_slow_roll_with_the_aim_held_walks_aimed_after_seven_records_with_keyboard_and_controller()
             {
                const BODY_LAYER: u8 = 0;
                const UPPER_LAYER: u8 = 1;
                const AIM_LAYER: u8 = 2;
                const ROLL_STATE: u8 = 6;
                const STRAFE_STATE: u8 = 26;
                const AIM_UPPER_STATE: u8 = 35;
                const AIM_LAYER_STATE: u8 = 45;
                const ROLL_RECORDS: usize = 7;
                /// Retail's speeds from the first strafe record on, m/s.
                const RETAIL_WALK_MPS: [f32; 4] = [0.0, 0.4, 0.8, 1.2];
                const CLOSE_MPS: f32 = 0.05;
                /// Long enough for the run, then for the aim.
                const RUN_RECORDS: usize = 20;
                const AIM_RECORDS: usize = 30;
                for weapon in [MUSKET, BOW] {
                    for device in [InputDevice::Keys, InputDevice::Pad] {
                        let case = format!("{device:?} {weapon:?}");
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        driven.device = device;
                        driven.frame_s = CLIENT_FRAME_S;
                        driven
                            .world
                            .world
                            .get_mut::<Player>(driven.entity)
                            .expect("player")
                            .tracked
                            .set_equip_load(nw_sim_core::equip_load::EquipLoad::Slow);
                        match device {
                            InputDevice::Keys => driven.hold(ClientKey::Forward),
                            _ => driven.tilt([0.0, 1.0]),
                        }
                        for _ in 0..RUN_RECORDS {
                            driven.read(&[]);
                        }
                        driven.hold(RIGHT_BUTTON);
                        for _ in 0..AIM_RECORDS {
                            driven.read(&[]);
                        }
                        driven.press(ClientKey::Dodge, Some(1 + tap_holds(ClientKey::Dodge)));
                        let mut records = Vec::new();
                        let mut last = driven.place();
                        for _ in 0..ROLL_RECORDS + RETAIL_WALK_MPS.len() {
                            driven.read(&[]);
                            let now = driven.place();
                            let state = |layer: u8| {
                                driven
                                    .player()
                                    .slayer
                                    .cage_plays()
                                    .iter()
                                    .find(|play| play.layer == layer)
                                    .map(|play| play.state)
                            };
                            records.push((
                                state(BODY_LAYER),
                                state(UPPER_LAYER),
                                state(AIM_LAYER),
                                now.horizontal_distance(last) / CLIENT_FRAME_S,
                            ));
                            last = now;
                        }
                        assert!(
                            records[..ROLL_RECORDS]
                                .iter()
                                .all(|record| record.0 == Some(ROLL_STATE)),
                            "{case}: the roll for {ROLL_RECORDS} records: {records:?}"
                        );
                        let (walk, upper, aim, _) = records[ROLL_RECORDS];
                        assert_eq!(
                            (walk, upper, aim),
                            (
                                Some(STRAFE_STATE),
                                Some(AIM_UPPER_STATE),
                                Some(AIM_LAYER_STATE)
                            ),
                            "{case}: the aim walk in the record after the roll: {records:?}"
                        );
                        assert!(
                            records[ROLL_RECORDS..]
                                .iter()
                                .zip(RETAIL_WALK_MPS)
                                .all(|(record, want)| (record.3 - want).abs() < CLOSE_MPS),
                            "{case}: the aim walk speeds up from still: {records:?}"
                        );
                    }
                }
            }

            /// A musket hip shot, walked forward and left as live, never plays the plain `Aim`
            /// (386) on its aim layer: the aim keeps the hip aim (`Aim_2H_Ranged_HipAim`, 415) as `HipAim` goes off. Observed
            /// (retail client traces 2026-12-16 b and d): 386 in 0 of 5,802 aim records, and a hip
            /// aim ended on 415 in 19 of 19. Live 2026-12-17 record 741: ours played 386 as the
            /// shot's `HipAim` went off, and the take-over wiped the client's own reload: the
            /// client's next click played a shot only it showed (a double shot).
            #[test]
            fn a_musket_hip_shot_never_plays_the_plain_aim_with_keyboard_and_controller() {
                const AIM_LAYER: u8 = 2;
                const PLAIN_AIM: u32 = 386;
                const CLICK_RECORDS: usize = 2;
                /// Past the shot (32 records) and the reload's start.
                const WATCH_RECORDS: usize = 45;
                /// The live walk: forward and left from 10 records into the shot.
                const WALK_FROM_RECORD: usize = 10;
                const FORWARD_LEFT: [f32; 2] = [-1.0, 1.0];
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(MUSKET, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    driven.press(CLICK, Some(CLICK_RECORDS));
                    let mut aims = Vec::new();
                    for record in 0..WATCH_RECORDS {
                        if record == WALK_FROM_RECORD {
                            match device {
                                InputDevice::Keys => {
                                    driven.hold(ClientKey::Forward);
                                    driven.hold(ClientKey::Left);
                                }
                                _ => driven.tilt(FORWARD_LEFT),
                            }
                        }
                        driven.read(&[]);
                        aims.push(
                            driven
                                .player()
                                .slayer
                                .cage_plays()
                                .iter()
                                .find(|play| play.layer == AIM_LAYER)
                                .and_then(|play| play.sequence),
                        );
                    }
                    assert!(
                        aims.iter().any(Option::is_some),
                        "{device:?}: the hip shot aims: {aims:?}"
                    );
                    assert!(
                        !aims.contains(&Some(PLAIN_AIM)),
                        "{device:?}: no plain aim: {aims:?}"
                    );
                }
            }

            /// A bow hip click in the shot's buffer window plays the shot again at its own
            /// transition clip (`Bow_Shoot_HipFire` to itself: buffered from 400 ms, at
            /// 1,000 ms), and its upper layer starts anew in that record. Observed (patched
            /// client trace, live 2026-12-10 01:02:36 UTC, records 5635 to 5664): the client
            /// started its own upper layer anew at the replay; ours kept the first shot's start,
            /// and the client took the server's state and replayed the old shot: the rapid
            /// twitch and the repeated sound.
            #[test]
            fn a_bow_hip_shot_played_again_starts_its_upper_layer_anew_with_keyboard_and_controller()
             {
                const HIP_SHOT: &str = "Bow_Shoot_HipFire";
                const UPPER_LAYER: u8 = 1;
                /// A live click: down in its press record and the next, up in the third.
                const CLICK_RECORDS: usize = 2;
                /// The second click 500 ms after the first: inside the shot's buffer window.
                const SECOND_CLICK_RECORD: usize = 15;
                /// Past the replay at 1,000 ms.
                const WATCH_RECORDS: usize = 40;
                let upper_start = |driven: &Driven| {
                    driven
                        .player()
                        .slayer
                        .cage_plays()
                        .iter()
                        .find(|play| play.layer == UPPER_LAYER && play.fragment == HIP_SHOT)
                        .map(|play| play.started_ms)
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    driven.press(CLICK, Some(CLICK_RECORDS));
                    let mut starts = Vec::new();
                    for record in 0..WATCH_RECORDS {
                        if record == SECOND_CLICK_RECORD {
                            driven.press(CLICK, Some(CLICK_RECORDS));
                        }
                        driven.read(&[]);
                        if let Some(start) = upper_start(&driven)
                            && starts.last() != Some(&start)
                        {
                            starts.push(start);
                        }
                    }
                    assert!(
                        driven.runs(HIP_SHOT),
                        "{device:?}: the hip shot still plays"
                    );
                    assert_eq!(
                        starts.len(),
                        2,
                        "{device:?}: the first shot's start, then the replay's: {starts:?}"
                    );
                }
            }

            /// Live 2026-12-01 (VM, 20:42:47 to 20:43:21 UTC): a bow that the inventory screen
            /// gave back to the hand shot nothing, at the hip or aimed; the server started no
            /// slayer state for 34 s of presses. The client sends the close again after the
            /// first (retail newchar 2026-09-18: closes that follow a close). The shot starts
            /// with its fragment, at the start of the click record's frame
            /// ([`fragment_start_ms`]).
            #[test]
            fn a_bow_shoots_its_hip_shot_after_the_inventory_gave_it_back() {
                /// How long the inventory screen stays open.
                const OPEN_MS: u64 = 4_000;
                /// How long after the close the click comes.
                const AFTER_CLOSE_MS: u64 = 14_000;
                let loadout = |driven: &mut Driven, looking: bool| {
                    let message = ClientFacetMsg::LookingThroughLoadout {
                        header: FacetHeader::of(nw_messages::facet::component::PLAYER, PLAYER),
                        looking,
                    };
                    let at = NOW + driven.now_ms();
                    driven
                        .world
                        .facet_message(&connection(PLAYER), message, at)
                        .expect("the loadout message");
                };
                let mut driven = Driven::new(RETAIL, &[Armed::of(BOW, &[])]);
                let mut swings = driven.read(&[]).swings;
                loadout(&mut driven, true);
                let opened_ms = driven.now_ms();
                swings.extend(swings_of(driven.idle_until(opened_ms + OPEN_MS)));
                loadout(&mut driven, false);
                swings.extend(driven.read(&[]).swings);
                loadout(&mut driven, false);
                swings.extend(swings_of(
                    driven.idle_until(opened_ms + OPEN_MS + AFTER_CLOSE_MS),
                ));
                let pressed_ms = driven.now_ms() + TICK_MS;
                swings.extend(driven.read(&[CLICK]).swings);
                swings.extend(swings_of(driven.idle_until(pressed_ms + RUN_MS)));
                assert_eq!(
                    swings,
                    [(
                        shot_action(&driven, BOW, false),
                        fragment_start_ms(pressed_ms)
                    )]
                );
            }

            /// Retail musket (rifle study 2026-11-20): the first aimed shot goes out 267 ms after
            /// the aim's start; presses in the shot's reload before its `18=1716` step fire
            /// nothing; a later one waits for the next shot 1,734 ms after the shot before. Live
            /// 2026-11-20: ours fired an aimed shot every 530 ms of fast presses (22 in 11 s)
            /// while the client played one shot and its reload.
            #[test]
            fn a_musket_fires_one_aimed_shot_per_reload_however_fast_the_presses_come() {
                /// Retail's time from an aimed shot to the next one a press waited for, ms (rifle
                /// study 2026-11-20: a median 1,734 ms, p10 1,712, of 86 shots).
                const AIMED_SHOT_GAP_MS: u64 = 1_734;
                /// Retail's time from the aim's start to the first aimed shot, ms (rifle study
                /// 2026-11-20: 267 ms, p10 252, of 71 aims).
                const AIM_READY_MS: u64 = 267;
                /// The first shot comes within this many records after the aim is up.
                const READY_RECORDS: u64 = 3;
                /// A press every 200 ms for 2.2 s.
                const PRESS_EVERY: u64 = 6;
                const RECORDS: u64 = 66;
                // With client frames the windows from a shot to the next (shot 267, reload 633
                // and 633, ready 300 ms) pass 8, 18, 18 and 8 records after the record that
                // started each (findings 6.12 of `2026-12-03-cage-engine.md`;
                // `cage_runner::tests::a_window_passes_in_the_record_its_retail_time_passes_in`):
                // 52 records, 1,733 ms. Frames of 33 ms take 8, 19, 19 and 9 records: 1,815 ms.
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(MUSKET, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    let aimed = shot_action(&driven, MUSKET, true);
                    // A key is down in the record of its press, a pad trigger for its shortest
                    // pull.
                    let tap_records = match device {
                        InputDevice::Keys => 1,
                        InputDevice::Pad => 1 + PAD_TRIGGER_TAP_HOLDS,
                    };
                    // The aim starts in the first record, the presses from the next on. The aim
                    // and the shots count from their fragments' starts, the start of their
                    // records' frames ([`hit_start_ms`]).
                    driven.hold(RIGHT_BUTTON);
                    let aim_ms = driven.now_ms();
                    let mut swings = driven.read(&[]).swings;
                    for record in 1..RECORDS {
                        if record % PRESS_EVERY == 1 {
                            driven.press(CLICK, Some(tap_records));
                        }
                        swings.extend(driven.read(&[]).swings);
                    }
                    let starts: Vec<u64> = swings
                        .iter()
                        .filter(|(action, _)| *action == aimed)
                        .map(|(_, started_ms)| *started_ms)
                        .collect();
                    assert_eq!(starts.len(), 2, "{device:?}: two shots: {swings:?}");
                    let ready = aim_ms + AIM_READY_MS;
                    assert!(
                        (ready..ready + READY_RECORDS * TICK_MS).contains(&starts[0]),
                        "{device:?}: the first once the aim is up: {} ms after it",
                        starts[0] - aim_ms
                    );
                    // The gap counts the input records' own time, to the nearest record.
                    let gap = starts[1] - starts[0];
                    assert!(
                        (AIMED_SHOT_GAP_MS - TICK_MS..AIMED_SHOT_GAP_MS + TICK_MS).contains(&gap),
                        "{device:?}: the waiting press shoots at the gap: {gap} ms"
                    );
                }
            }

            /// Retail musket (the own rifle ledgers of the 2026-11-18 ranged study, measured
            /// 2026-12-07): a press while the aim loop plays (`Firearm_Aim_UpperBody`, the aim
            /// fully up) fired the aimed shot, 322 of 322 presses, its state 26 to 55 ms after the
            /// press (median 34 ms). Of 16 aims made while a player held Stopping Power off its
            /// cooldown, 14 brought no Stopping Power cooldown; the 2 others were followed by it
            /// within 1.5 s (one in the state of the aim's own Stopping Power shot,
            /// `Firearm_Shoot_Primary_Upperbody_StoppingPower`). Ours fired nothing and started
            /// Stopping Power's cooldown with each aim: the aim's
            /// action sets that cooldown only while Stopping Power's shot plays
            /// (`IfFragmentPlaying`), and the runner took it as a cooldown of the whole action,
            /// so the aim was an ability step and its shot an ability strike.
            #[test]
            fn a_musket_press_in_the_full_aim_fires_its_aimed_shot() {
                /// The aim is held this many records before the press: past its raise, into its
                /// loop.
                const AIM_UP_RECORDS: u64 = 30;
                /// Retail's latest shot state after its press, ms (the measure above).
                const SHOT_WITHIN_MS: u64 = 55;
                /// The records read after the press: the measure's 500 ms window at 30 records
                /// a second.
                const AFTER_RECORDS: u64 = 15;
                const AIM_LOOP: &str = "Firearm_AimShoot_SubState:Firearm_Aim_UpperBody";
                const STOPPING_POWER: &str = "Ability_Musket_StoppingPower";
                let stopping_power = lowercase_crc32(STOPPING_POWER);
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(MUSKET, &[])]);
                    driven.device = device;
                    driven.frame_s = CLIENT_FRAME_S;
                    let aimed = shot_action(&driven, MUSKET, true);
                    driven.hold(RIGHT_BUTTON);
                    let mut swings = Vec::new();
                    let mut cooldowns = Vec::new();
                    for _ in 0..AIM_UP_RECORDS {
                        let read = driven.read(&[]);
                        swings.extend(read.swings);
                        cooldowns.extend(read.cooldowns);
                    }
                    assert!(
                        swings.is_empty(),
                        "{device:?}: no shot before the press: {swings:?}"
                    );
                    assert!(
                        driven
                            .running()
                            .iter()
                            .any(|running| running.starts_with(AIM_LOOP)),
                        "{device:?}: the aim loop plays: {:?}",
                        driven.running()
                    );
                    let before_press_ms = driven.now_ms();
                    driven.press(CLICK, Some(tap_records(device)));
                    for _ in 0..=AFTER_RECORDS {
                        let read = driven.read(&[]);
                        swings.extend(read.swings);
                        cooldowns.extend(read.cooldowns);
                    }
                    let starts: Vec<u64> = swings
                        .iter()
                        .filter(|(action, _)| *action == aimed)
                        .map(|(_, started_ms)| *started_ms)
                        .collect();
                    assert_eq!(starts.len(), 1, "{device:?}: one aimed shot: {swings:?}");
                    assert!(
                        (before_press_ms..=before_press_ms + SHOT_WITHIN_MS).contains(&starts[0]),
                        "{device:?}: the shot starts with the press: {} ms after the record before",
                        starts[0].saturating_sub(before_press_ms)
                    );
                    assert!(
                        !cooldowns
                            .iter()
                            .any(|(_, cooldown)| cooldown.ability == stopping_power),
                        "{device:?}: the aim starts no Stopping Power cooldown"
                    );
                }
            }

            /// The records a press of the attack key holds it down: a key one, a pad's trigger
            /// its shortest pull ([`PAD_TRIGGER_TAP_HOLDS`]).
            const fn tap_records(device: InputDevice) -> usize {
                match device {
                    InputDevice::Keys => 1,
                    InputDevice::Pad => 1 + PAD_TRIGGER_TAP_HOLDS,
                }
            }

            /// A staff's light and heavy casts at a mob land one hit each: the script runner
            /// casts the action's spell and its flight hits; the attack key starts no shot of its
            /// own ([`CageRunner::is_spell_shot`]). Retail (own casts, the hits on one target
            /// within 150 ms of the cast's first, status effect ticks left out): one damaging hit
            /// for 155 of 158 fire staff light casts (16 ledgers), 199 of 230 heavy casts (14)
            /// and 1,850 of 1,927 life staff light casts (43); the life staff heavy is Unknown.
            /// Ours landed the key's shot and the spell's; the pacing refused the second as too
            /// fast and noted the player as an `AttackTooFast` suspect at every cast (a false
            /// suspect).
            #[test]
            fn a_staff_cast_at_a_mob_lands_one_hit_with_keyboard_and_controller() {
                /// The records of the heavy's hold: past the fire staff's 0.667 s charge.
                const HEAVY_RECORDS: usize = 30;
                /// Past the landing of the cast's flight.
                const CAST_RUN_MS: u64 = 3_000;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for weapon in [FIRE_STAFF, LIFE_STAFF] {
                        for heavy in [false, true] {
                            let mut driven = Driven::facing_mob(RETAIL, &[Armed::of(weapon, &[])]);
                            driven.device = device;
                            let mob = mob_entity(0);
                            let records = if heavy {
                                HEAVY_RECORDS
                            } else {
                                tap_records(device)
                            };
                            driven.press(CLICK, Some(records));
                            let (mut landed, mut swings, mut casts) = (Vec::new(), Vec::new(), 0);
                            while driven.now_ms() < CAST_RUN_MS {
                                let at = driven.now_ms() + TICK_MS;
                                landed.extend(driven.world.player_swings_due(NOW + at));
                                let read = driven.read(&[]);
                                swings.extend(read.swings);
                                casts += read
                                    .events
                                    .iter()
                                    .filter(|event| matches!(event, AbilityEvent::Cast { .. }))
                                    .count();
                            }
                            let tags = weapon.tags;
                            assert!(
                                swings.is_empty(),
                                "{device:?} {tags:?} heavy {heavy}: no shot of the key: {swings:?}"
                            );
                            assert_eq!(
                                casts, 1,
                                "{device:?} {tags:?} heavy {heavy}: the runner casts the spell"
                            );
                            assert!(
                                matches!(
                                    landed.as_slice(),
                                    [Ok(AttackOutcome::Hit { target, .. })] if *target == mob
                                ),
                                "{device:?} {tags:?} heavy {heavy}: one hit: {landed:?}"
                            );
                        }
                    }
                }
            }

            /// A staff's heavy cast held from its press plays out, its upper layer rests one record,
            /// and the held key's charge starts in the next, with no light cast between, with
            /// keyboard and controller. Observed (patched client traces 2026-12-09, the key held):
            /// the life staff's heavy cast (1,230 ms) rested 37 records after its start, the fire
            /// staff's (1,100 ms) 33, and the client's next `Attack_Start_Charge_Upperbody` came a
            /// record later. Ours started the charge in the cast's last record (the life staff's
            /// one record early as well); the client took over, lost the held key for a record
            /// and cast a light attack between the heavies.
            #[test]
            fn a_held_staff_key_rests_a_record_after_each_heavy_cast_and_casts_no_light() {
                const HEAVY: &str = "Magic_Staff_Cast_Primary_C2";
                const LIGHT: &str = "Magic_Staff_Cast_Primary_C1";
                const CHARGE: &str = "Attack_Start_Charge_Upperbody";
                /// The upper layer.
                const UPPER: u8 = 1;
                /// Two heavy casts and their charges.
                const HOLD_RECORDS: usize = 150;
                /// The client's records of each heavy cast, its start record the first.
                const LIFE_STAFF_CAST_RECORDS: usize = 37;
                const FIRE_STAFF_CAST_RECORDS: usize = 33;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (weapon, cast_records) in [
                        (LIFE_STAFF, LIFE_STAFF_CAST_RECORDS),
                        (FIRE_STAFF, FIRE_STAFF_CAST_RECORDS),
                    ] {
                        let tags = weapon.tags;
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        driven.device = device;
                        driven.frame_s = CLIENT_FRAME_S;
                        driven.press(CLICK, None);
                        let mut upper = Vec::new();
                        for _ in 0..HOLD_RECORDS {
                            driven.read(&[]);
                            let play = driven
                                .player()
                                .slayer
                                .cage_plays()
                                .iter()
                                .find(|play| play.layer == UPPER)
                                .map(|play| play.fragment.clone())
                                .unwrap_or_default();
                            upper.push(play);
                        }
                        assert!(
                            !upper.iter().any(|fragment| fragment == LIGHT),
                            "{device:?} {tags:?}: no light cast while held: {upper:?}"
                        );
                        let heavy_starts: Vec<usize> = (1..upper.len())
                            .filter(|&at| upper[at] == HEAVY && upper[at - 1] != HEAVY)
                            .collect();
                        assert!(
                            heavy_starts.len() >= 2,
                            "{device:?} {tags:?}: two heavy casts: {upper:?}"
                        );
                        let start = heavy_starts[0];
                        let rest = start + cast_records;
                        assert_eq!(
                            upper[start..rest]
                                .iter()
                                .filter(|fragment| *fragment == HEAVY)
                                .count(),
                            cast_records,
                            "{device:?} {tags:?}: the heavy cast plays {cast_records} records"
                        );
                        assert_eq!(
                            upper[rest], "",
                            "{device:?} {tags:?}: the upper layer rests a record"
                        );
                        assert_eq!(
                            upper[rest + 1],
                            CHARGE,
                            "{device:?} {tags:?}: the held key's charge starts after the rest"
                        );
                    }
                }
            }

            /// A press kept from a staff cast's buffer window starts the charge and the next light
            /// cast in the record that the window's instant clip opens, with keyboard and
            /// controller. Retail (own ledgers, findings `2026-12-01-staff-held-heavy.md`): the
            /// life staff's next cast came 26 records after a heavy cast's start (instant clip
            /// 900 ms) and 28 after a light cast's (967 ms), the charge and the light in the same
            /// input record. Live (client trace 2026-12-11, records 6129 to 6159): the client
            /// started both 26 records after the heavy; ours started the charge 2 records later and
            /// the light 3, and the client played the cast again. The first cast, from a fresh
            /// press, is not checked: its start record is Unknown (no retail record of it).
            #[test]
            fn a_staff_press_in_a_cast_window_starts_the_next_cast_with_its_instant_clip() {
                const LIGHT: &str = "Magic_Staff_Cast_Primary_C1";
                const HEAVY: &str = "Magic_Staff_Cast_Primary_C2";
                const CHARGE: &str = "Attack_Start_Charge_Upperbody";
                /// The upper layer.
                const UPPER: u8 = 1;
                /// The records from a cast's start to the press: inside its buffer window.
                const PRESS_AFTER_RECORDS: usize = 12;
                /// Retail's records from a cast's start to the next cast's start.
                const AFTER_LIGHT_RECORDS: usize = 28;
                const AFTER_HEAVY_RECORDS: usize = 26;
                /// The first hold that gives a heavy cast: past the 0.667 s charge.
                const HEAVY_HOLD_RECORDS: usize = 25;
                /// The casts whose next cast is checked.
                const CASTS: usize = 3;
                const RUN_RECORDS: usize = 200;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for heavy_first in [false, true] {
                        let mut driven = Driven::new(RETAIL, &[Armed::of(LIFE_STAFF, &[])]);
                        driven.device = device;
                        driven.frame_s = CLIENT_FRAME_S;
                        let first_hold = if heavy_first {
                            HEAVY_HOLD_RECORDS
                        } else {
                            tap_records(device)
                        };
                        driven.press(CLICK, Some(first_hold));
                        let mut last: Option<(String, u64)> = None;
                        let mut starts: Vec<(usize, String)> = Vec::new();
                        let mut pressed_for = None;
                        for record in 0..RUN_RECORDS {
                            driven.read(&[]);
                            let play = driven
                                .player()
                                .slayer
                                .cage_plays()
                                .iter()
                                .find(|play| play.layer == UPPER)
                                .map(|play| (play.fragment.clone(), play.started_ms))
                                .unwrap_or_default();
                            if !play.0.is_empty() && last.as_ref() != Some(&play) {
                                starts.push((record, play.0.clone()));
                            }
                            last = Some(play);
                            let cast_start = starts
                                .iter()
                                .rev()
                                .find(|(_, fragment)| fragment == LIGHT || fragment == HEAVY)
                                .map(|(at, _)| *at);
                            let key_up = !driven.down.iter().any(|(key, _)| *key == CLICK)
                                && !driven.controls.keys.contains(&CLICK);
                            if let Some(at) = cast_start
                                && record >= at + PRESS_AFTER_RECORDS
                                && pressed_for != Some(at)
                                && key_up
                            {
                                driven.press(CLICK, Some(tap_records(device)));
                                pressed_for = Some(at);
                            }
                        }
                        let mut casts: Vec<&(usize, String)> = starts
                            .iter()
                            .filter(|(_, fragment)| fragment == LIGHT || fragment == HEAVY)
                            .collect();
                        // The fresh press's cast shows its asked step in the record after its
                        // own start: the first cast counts from its first record.
                        if let [first, second, ..] = casts.as_slice()
                            && second.0 == first.0 + 1
                            && second.1 == first.1
                        {
                            casts.remove(1);
                        }
                        assert!(
                            casts.len() > CASTS,
                            "{device:?} heavy first {heavy_first}: {starts:?}"
                        );
                        let first_cast = if heavy_first { HEAVY } else { LIGHT };
                        assert_eq!(casts[0].1, first_cast, "{device:?}: {starts:?}");
                        for pair in casts.windows(2).take(CASTS) {
                            let (at, fragment) = pair[0];
                            let gap = if fragment == HEAVY {
                                AFTER_HEAVY_RECORDS
                            } else {
                                AFTER_LIGHT_RECORDS
                            };
                            assert_eq!(
                                (pair[1].0 - at, pair[1].1.as_str()),
                                (gap, LIGHT),
                                "{device:?} heavy first {heavy_first}: after {fragment} at \
                                 {at}: {starts:?}"
                            );
                        }
                        assert!(
                            !starts
                                .iter()
                                .skip_while(|(at, _)| *at <= casts[0].0)
                                .take_while(|(at, _)| *at <= casts[CASTS].0)
                                .any(|(_, fragment)| fragment == CHARGE),
                            "{device:?} heavy first {heavy_first}: the charge and the light \
                             start in one record: {starts:?}"
                        );
                    }
                }
            }

            /// The ice gauntlet's heavy (`Ability_IceMagic_Heavy`, 1,030 ms, ended by
            /// `IfFragmentDone` 0.2 s before its end) plays to its fragment's end, 31 records,
            /// when nothing follows it; a press of the key after its start gives the next charge
            /// 24 records after its start; the key held from the press before it gives no charge
            /// and no light while it plays, and its charge after the record of rest; with
            /// keyboard and controller. Observed (retail own ledgers of the pinned build): the
            /// heavy went to the rest 31 records after its start in 2 of 2 heavies that nothing
            /// followed, and on to `Attack_Start_Charge_UpperBody` 24 records after its start in
            /// 27 of 27 heavies with a press after its start. Observed (patched client traces
            /// 2026-12-07 to 2026-12-11): with the key held from its press, the client still
            /// played the heavy 26 to 28 records after its start; ours started the held key's
            /// charge at 24, the client took over, lost the held key for a record and cast a
            /// light (live 2026-12-11).
            #[test]
            fn an_ice_gauntlet_heavy_plays_out_and_only_a_new_press_charges_before_its_end() {
                const HEAVY: &str = "Ability_IceMagic_Heavy";
                const LIGHT: &str = "Ability_IceMagic_Primary";
                const CHARGE: &str = "Attack_Start_Charge_UpperBody";
                /// The upper layer.
                const UPPER: u8 = 1;
                /// The records read: the charge, the heavy and what follows it.
                const RECORDS: usize = 70;
                /// The retail records from the heavy's start to its rest, nothing following.
                const PLAYED_OUT_RECORDS: usize = 31;
                /// The retail records from the heavy's start to the charge of a new press.
                const PRESSED_CHARGE_RECORDS: usize = 24;
                /// The records after the heavy's start at which the key goes up.
                const LET_GO_RECORDS: usize = 2;
                /// The records after the heavy's start at which the key goes down again.
                const NEW_PRESS_RECORDS: usize = 10;
                #[derive(Debug, Clone, Copy, PartialEq)]
                enum Key {
                    Held,
                    LetGo,
                    PressedAgain,
                }
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for key in [Key::Held, Key::LetGo, Key::PressedAgain] {
                        let mut driven = Driven::new(RETAIL, &[Armed::of(ICE_GAUNTLET, &[])]);
                        driven.device = device;
                        driven.frame_s = CLIENT_FRAME_S;
                        driven.hold(CLICK);
                        let mut upper = Vec::new();
                        let mut heavy = None;
                        for at in 0..RECORDS {
                            driven.read(&[]);
                            let play = driven
                                .player()
                                .slayer
                                .cage_plays()
                                .iter()
                                .find(|play| play.layer == UPPER)
                                .map(|play| play.fragment.clone())
                                .unwrap_or_default();
                            if heavy.is_none() && play == HEAVY {
                                heavy = Some(at);
                            }
                            let since = heavy.map(|start| at - start);
                            if key != Key::Held && since == Some(LET_GO_RECORDS) {
                                driven.let_go(CLICK);
                            }
                            if key == Key::PressedAgain && since == Some(NEW_PRESS_RECORDS) {
                                driven.hold(CLICK);
                            }
                            upper.push(play);
                        }
                        let start = heavy
                            .unwrap_or_else(|| panic!("{device:?} {key:?}: a heavy: {upper:?}"));
                        let after = &upper[start..];
                        assert!(
                            !after.iter().any(|fragment| fragment == LIGHT),
                            "{device:?} {key:?}: no light: {after:?}"
                        );
                        let heavy_records = if key == Key::PressedAgain {
                            PRESSED_CHARGE_RECORDS
                        } else {
                            PLAYED_OUT_RECORDS
                        };
                        assert!(
                            after[..heavy_records]
                                .iter()
                                .all(|fragment| fragment == HEAVY),
                            "{device:?} {key:?}: the heavy plays {heavy_records} records: {after:?}"
                        );
                        let (next, charge_at) = match key {
                            Key::PressedAgain => (CHARGE, PRESSED_CHARGE_RECORDS),
                            Key::Held | Key::LetGo => ("", PLAYED_OUT_RECORDS),
                        };
                        assert!(
                            after[charge_at].eq_ignore_ascii_case(next),
                            "{device:?} {key:?}: {next:?} at {charge_at}: {after:?}"
                        );
                        if key == Key::Held {
                            assert!(
                                after[PLAYED_OUT_RECORDS + 1].eq_ignore_ascii_case(CHARGE),
                                "{device:?}: the held key's charge after the rest: {after:?}"
                            );
                        }
                    }
                }
            }

            /// The kit's weapons fire as the retail items of their item class: a kit weapon fires
            /// spread shots ([`Weapon::spread_shot`]) when the weapon rows of the items of its
            /// class do ([`WeaponRow::spread_shot`]: `RangedAttackProfile` `Blunderbuss`), and
            /// holds the loads of one of those items ([`Weapon::shots`], [`Weapon::reload_ms`]:
            /// `MaxLoadedAmmo`, `AutoReloadAmmoSeconds`). Observed (`WeaponItemDefinitions`,
            /// build 25810808): `BlunderbussT1` to `BlunderbussT5` have the profile
            /// `Blunderbuss`, and the items of the blunderbuss class 2 loads, reloaded in 0.6,
            /// 1.46 or 2 s; `MusketT2` to `MusketT5` the profile `Musket`, and the items of the
            /// musket class 1 load and no reload time (retail reloads a musket by its action
            /// list's reload); the items of the hatchet class 1 load and no reload time. The
            /// kit's blunderbuss had no flag: its key fired the runner's shots, which the key of
            /// no retail blunderbuss does. The kit's musket was loaded again 1 s after its shot,
            /// and the kit's hatchet had no load.
            #[test]
            fn the_kit_weapons_fire_as_the_retail_items_of_their_class() {
                let bundle = nw_content::ContentBundle::load(&nw_content::layout::repo_layout())
                    .expect("the content bundle");
                let source = nw_content::combat::CombatSource::from_tables(&bundle.tables);
                let rows: BTreeMap<String, &WeaponRow> = source
                    .weapons
                    .iter()
                    .map(|(id, row)| (id.to_ascii_lowercase(), row))
                    .collect();
                let stats: BTreeMap<String, String> = source
                    .item_stats
                    .iter()
                    .map(|(item, row)| (item.to_ascii_lowercase(), row.to_ascii_lowercase()))
                    .collect();
                let mut other_loads = Vec::new();
                for weapon in WEAPONS {
                    let retail: Vec<&WeaponRow> = source
                        .item_classes
                        .iter()
                        .filter(|(_, class)| class.eq_ignore_ascii_case(weapon.item_class))
                        .filter_map(|(item, _)| rows.get(stats.get(&item.to_ascii_lowercase())?))
                        .copied()
                        .collect();
                    let spread: BTreeSet<bool> = retail.iter().map(|row| row.spread_shot).collect();
                    assert_eq!(
                        spread,
                        BTreeSet::from([weapon.spread_shot]),
                        "{}: the spread-shot flag of its retail items",
                        weapon.tree()
                    );
                    let loads: BTreeSet<(u8, u64)> = retail
                        .iter()
                        .map(|row| (row.max_loaded_ammo, row.reload_ms))
                        .collect();
                    if !loads.contains(&(weapon.shots, weapon.reload_ms)) {
                        other_loads.push((weapon.tree(), (weapon.shots, weapon.reload_ms), loads));
                    }
                }
                assert_eq!(
                    other_loads,
                    [],
                    "kit weapons whose (loads, reload ms) are those of none of their retail items"
                );
            }

            /// A press of a bow or a gun whose key fires the script runner's shots
            /// (`KeyFire::SeenShots`) plays the stance's shot of the fragment that fired
            /// (`Stance::fired_shot`): the hip fire without the right button, the aimed fire with
            /// it. The test gun is made for this test and is no retail weapon: the blunderbuss
            /// stance on a row without spread shots, a `SeenShots` stance whose hip and aimed
            /// shots share one damage row (`Blunderbuss_Primary_Attack`). Ours named a runner
            /// shot aimed when its row was the aimed shot's, so each hip shot of such a stance
            /// played the aimed fire (`Firearm_AimShoot_SubState`: its hit at 33 ms, 780 ms long,
            /// no dodge cut before 600 ms). Retail (27 blunderbuss ledgers, the first own
            /// upper-slot start within 300 ms of a press): 871 presses without the right button
            /// started the hip fire (`33/97`, `Firearm_Shoot_HipFire_2H_Ranged_Blunderbuss`) and
            /// none the aimed fire. The aimed fire is the musket's: a press as its aim starts
            /// shoots once the aim is up (retail 267 ms after the aim's start, rifle study
            /// 2026-11-20).
            #[test]
            fn a_runner_shot_plays_the_fragment_that_fired_with_keyboard_and_controller() {
                /// The test gun: the blunderbuss stance, its key firing the runner's shots.
                const SEEN_SHOT_GUN: Weapon = Weapon {
                    spread_shot: false,
                    ..BLUNDERBUSS
                };
                /// Past the draw of the join.
                const SETTLED_MS: u64 = 1_000;
                /// Past the shot of either press and either device's tap.
                const SHOT_RECORDS: usize = 20;
                let fire_time = |attack: &BasicAttack| match attack.hit {
                    AttackHit::Projectile { fire_ms, .. } | AttackHit::HitScan { fire_ms, .. } => {
                        Some(fire_ms)
                    }
                    AttackHit::Melee { .. } => None,
                };
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for (weapon, aimed) in [(SEEN_SHOT_GUN, false), (MUSKET, true)] {
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        driven.device = device;
                        driven.idle_until(driven.now_ms() + SETTLED_MS);
                        let stance = driven
                            .world
                            .combat
                            .data
                            .stance(weapon.stance())
                            .expect("the weapon's stance");
                        let hip = stance.attack(AttackKind::Light).expect("the hip fire");
                        let aim = stance
                            .aimed_attack(AttackKind::Light)
                            .expect("the aimed fire");
                        if weapon == SEEN_SHOT_GUN {
                            assert_eq!(hip.damage_row, aim.damage_row, "one row for both shots");
                            assert_ne!(hip.action, aim.action, "two plays");
                        }
                        let shot = if aimed { aim } else { hip }.clone();
                        if aimed {
                            driven.hold(RIGHT_BUTTON);
                            driven.read(&[]);
                        }
                        driven.press(CLICK, Some(tap_records(device)));
                        let mut played = Vec::new();
                        for _ in 0..SHOT_RECORDS {
                            played.extend(driven.read(&[]).attacks);
                        }
                        let plays: Vec<_> = played
                            .iter()
                            .map(|attack| {
                                (
                                    attack.action.as_str(),
                                    fire_time(attack),
                                    attack.length_ms,
                                    &attack.dodge_cancel_ms,
                                )
                            })
                            .collect();
                        let tags = weapon.tags;
                        assert_eq!(
                            plays,
                            [(
                                shot.action.as_str(),
                                fire_time(&shot),
                                shot.length_ms,
                                &shot.dodge_cancel_ms
                            )],
                            "{device:?} {tags:?} aimed {aimed}: the shot's own fragment plays"
                        );
                    }
                }
            }

            /// Retail presses with the weapon sheathed and no sheathe playing (own slot states,
            /// 2026-12-07): the first own state after the press, 30 to 83 ms on, started the
            /// weapon's hip shot with no unsheathe for 3 of 3 bow presses (`33/4720`), 1 of 1
            /// musket press (`33/74`) and 6 of 6 blunderbuss presses (`33/97`, its spread shot
            /// request 165 to 177 ms after the press). Ours draws the weapon in the press record
            /// ([`SimWorld::move_from_input`]) and plays its hip shot there; the shot of a bow or
            /// a musket starts at the start of the press record's frame ([`fragment_start_ms`]).
            /// A blunderbuss fires spread shots (`KeyFire::SpreadShot`: retail
            /// `RangedAttackProfile` `Blunderbuss`): its shot is the request the client sends
            /// after the press, which this test does not send, so its key starts no swing.
            #[test]
            fn a_sheathed_bow_or_gun_draws_into_its_hip_shot_at_the_press_with_keyboard_and_controller()
             {
                /// Past the sheathe's end.
                const SHEATHED_MS: u64 = 2_000;
                /// The draw action of the main hand (`playeractions_sheathe.actionlist`).
                const UNSHEATHE: &str = "Unsheathe_MainHand";
                let drawn = |driven: &Driven| driven.player().gear.as_ref().and_then(Gear::drawn);
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    for weapon in [BOW, MUSKET, BLUNDERBUSS] {
                        let mut driven = Driven::new(RETAIL, &[Armed::of(weapon, &[])]);
                        driven.device = device;
                        driven.read(&[ClientKey::Sheathe]);
                        driven.idle_until(driven.now_ms() + SHEATHED_MS);
                        let tags = weapon.tags;
                        assert_eq!(drawn(&driven), None, "{device:?} {tags:?}: sheathed");
                        driven.press(CLICK, Some(tap_records(device)));
                        let pressed_ms = driven.now_ms() + TICK_MS;
                        let swings = driven.read(&[]).swings;
                        assert_eq!(
                            drawn(&driven),
                            Some(slot::MAIN_HAND_OPTION_1),
                            "{device:?} {tags:?}: drawn in the press record"
                        );
                        let hip = shot_action(&driven, weapon, false);
                        let playing = driven.playing();
                        assert!(
                            playing.iter().any(|(action, _)| *action == hip),
                            "{device:?} {tags:?}: its hip shot plays: {playing:?}"
                        );
                        assert!(
                            !playing
                                .iter()
                                .any(|(action, _)| action.starts_with(UNSHEATHE)),
                            "{device:?} {tags:?}: no unsheathe: {playing:?}"
                        );
                        let key_shots = if weapon == BLUNDERBUSS {
                            Vec::new()
                        } else {
                            vec![(hip, fragment_start_ms(pressed_ms))]
                        };
                        assert_eq!(
                            swings, key_shots,
                            "{device:?} {tags:?}: the key's own shot at the press"
                        );
                    }
                }
            }

            /// A drawn blunderbuss's right button is its aim, as a bow's and a musket's: no block
            /// starts ([`SimWorld::stamina_input`]) and its aimed shot's action plays. Retail (27
            /// ledgers): 1,046 of 1,118 downs of a drawn blunderbuss's aim key started its aim
            /// within 1 s, 70 nothing and 2 a block (a swap to a staff); no block started with
            /// it drawn. A still player's camera moved 4.76 m along the view (median, 19 aims)
            /// in the 0.6 s after the key, as a bow's (4.83 m) and a musket's (4.70 m) did.
            #[test]
            fn a_drawn_blunderbuss_aims_at_the_right_button_with_keyboard_and_controller() {
                use crate::world::Vitals;
                /// The records the aim takes to play: its ready action first.
                const AIM_RECORDS: usize = 12;
                for device in [InputDevice::Keys, InputDevice::Pad] {
                    let mut driven = Driven::new(RETAIL, &[Armed::of(BLUNDERBUSS, &[])]);
                    driven.device = device;
                    driven.hold(RIGHT_BUTTON);
                    let mut played = BTreeSet::new();
                    for _ in 0..AIM_RECORDS {
                        driven.read(&[]);
                        let blocks = driven
                            .world
                            .world
                            .get::<Vitals>(driven.entity)
                            .expect("vitals")
                            .block_key;
                        assert!(!blocks, "{device:?}: no block");
                        played.extend(driven.playing().into_iter().map(|(action, _)| action));
                    }
                    let aimed = shot_action(&driven, BLUNDERBUSS, true);
                    assert!(
                        played.contains(&aimed),
                        "{device:?}: the aimed shot's action plays: {played:?}"
                    );
                }
            }

            /// A death plays the lists' `Death` (`playeractions_death`, `IfDead`; its own end is
            /// never), and the respawn ends it. A player sprints and swings after each of two
            /// deaths in a row, as after the first.
            #[test]
            fn a_player_sprints_and_swings_after_each_of_two_deaths() {
                use crate::world::Vitals;
                const DEATH: &str = "Death";
                const SPRINT: &str = "Sprint";
                const DEATHS: usize = 2;
                /// The records a sprint takes to start from a still stand.
                const SPRINT_RECORDS: usize = 90;
                /// The records a light attack takes to start its swing.
                const SWING_RECORDS: usize = 30;
                let mut driven = Driven::new(RETAIL, &[Armed::of(SWORD, &[])]);
                let min_respawn_ms = driven.world.combat.min_respawn_ms;
                for death in 1..=DEATHS {
                    let health = driven
                        .world
                        .world
                        .get::<Vitals>(driven.entity)
                        .expect("vitals")
                        .health
                        .current();
                    let died_ms = driven.now_ms();
                    driven
                        .world
                        .apply_hit(PLAYER, PLAYER, health, 0, NOW + died_ms)
                        .expect("the death");
                    driven.idle_until(died_ms + min_respawn_ms + TICK_MS);
                    assert!(driven.runs(DEATH), "death {death}: {:?}", driven.running());
                    driven
                        .world
                        .request_respawn(&connection(PLAYER), None, NOW + driven.now_ms())
                        .expect("the respawn");
                    driven.hold(ClientKey::Forward);
                    for _ in 0..SPRINT_RECORDS {
                        driven.read(&[]);
                    }
                    assert!(!driven.runs(DEATH), "death {death}: {:?}", driven.running());
                    assert!(driven.runs(SPRINT), "death {death}: {:?}", driven.running());
                    driven.let_go(ClientKey::Forward);
                    driven.read(&[]);
                    let mut swung = !driven.read(&[CLICK]).swings.is_empty();
                    for _ in 0..SWING_RECORDS {
                        swung |= !driven.read(&[]).swings.is_empty();
                    }
                    assert!(swung, "death {death}: {:?}", driven.running());
                    driven.keys_up();
                }
            }

            /// The retail move guard: the clean stretches of the retail own traces, each played
            /// into a test world record by record with the retail record's inputs and view, and
            /// the records whose body, upper-body or aim layer differs from the retail client's
            /// own state (state or sequence: the two the client's take-over check compares,
            /// `FUN_1421ae2c0`), counted per stretch against the stored counts. A count that
            /// rises fails the test: a change made a weapon or a move play less like retail.
            mod guard {
                use std::collections::BTreeMap;
                use std::io::{BufRead, BufReader};
                use std::path::{Path, PathBuf};

                use flate2::read::MultiGzDecoder;
                use nw_content::player_slayer::PlayerSlayer;
                use nw_sim_core::equip_load::EquipLoad;

                use super::*;
                use crate::combat::test_support::{GREAT_AXE, GREAT_SWORD, RAPIER, SPEAR};

                /// The retail own traces (trace script `ownaction-v13`, keyboard and mouse,
                /// client build 25810808), from the repository folder; each one is read as it
                /// is or compressed ([`GZIP_SUFFIX`] added), and names its stretches either way.
                const TRACES: [&str; 4] = [
                    "local-data/logs/client-trace/ownaction-body-20261216a.log.gz",
                    "local-data/logs/client-trace/ownaction-body-20261216b.log.gz",
                    "local-data/logs/client-trace/ownaction-body-20261216d.log",
                    "local-data/captures/own/Local2Retail-movement-01/client-trace/ownaction-body-20261217a.log",
                ];
                /// The stored counts of differing records per stretch, from the repository
                /// folder.
                const STORED_COUNTS: &str = "local-data/guard/retail-move-guard.json";
                /// The environment switch that stores this run's counts.
                const STORE_SWITCH: &str = "NW_GUARD_STORE";
                /// The environment switch that names a stretch whose records the test prints:
                /// each record's input changes, the retail and server plays and body speeds, and
                /// the server's tags and held effects.
                const SHOW_SWITCH: &str = "NW_GUARD_SHOW";
                /// The repository folder, from this crate's folder.
                const REPO_FROM_CRATE: &str = "../..";
                /// The suffix of a compressed trace.
                const GZIP_SUFFIX: &str = ".gz";
                /// The inputs the trace script logs by name instead of by number (the names of
                /// `player-abilities.json` `inputs`).
                const NAMED_INPUTS: [(&str, u32); 5] = [
                    ("attack_primary_hold", 191),
                    ("fishing_primary", 221),
                    ("fishing_primary_hold", 536),
                    ("attack_primary", 555),
                    ("attack_primary_release", 567),
                ];
                /// The trace's word for a record with no input on.
                const NO_INPUT: &str = "none";
                /// The counters a record counter runs through before it starts again at 0.
                const COUNTER_SPAN: u64 = 1 << u16::BITS;
                /// A counter this far below the one before it started again at 0.
                const COUNTER_WRAP_DROP: u64 = COUNTER_SPAN / 2;
                /// The most records in a row the trace leaves without an own line (Observed:
                /// at most 4 in the four traces).
                const MOST_MISSING_OWN: u64 = 5;
                /// The layers compared: the body, the upper body and the aim layer.
                const COMPARED_LAYERS: usize = 3;
                /// The upper layer's rest state.
                const UPPER_REST_STATE: u8 = 44;
                /// The trace's number for no state or no sequence.
                const NONE_NUMBER: i64 = -1;
                /// The records at rest in a row that end a stretch and start the next one.
                const SETTLED_RECORDS: usize = 5;
                /// The fewest records of a stretch.
                const FEWEST_RECORDS: usize = 10;
                /// The most a stretch climbs or drops, m: the test world is flat.
                const MOST_RISE_M: f32 = 2.0;
                /// The records the test world plays at rest before a stretch: the drawn
                /// weapon's draw ends in them.
                const SETTLE_RECORDS: usize = 60;
                /// The differing plays each stretch's report names.
                const REPORTED_DIFFERENCES: usize = 3;
                /// The body fragment of a body at rest.
                const REST_FRAGMENT: &str = "Idle";
                /// The inputs of an open screen: the player's own actions are off.
                const SCREEN_INPUTS: [&str; 2] = ["PlayerActionMapDisabled", "Player_LoadoutOpen"];
                /// The starts of the ability input names: an ability needs its cooldown and its
                /// target, which a stretch does not carry.
                const ABILITY_INPUTS: [&str; 2] = ["ability", "attack_special"];
                /// The starts of the fragments the flat test world cannot play as retail did:
                /// stations, gathering, screens, ledges, weapon changes and abilities.
                const LEFT_OUT_FRAGMENTS: [&str; 9] = [
                    "Crafting",
                    "Gather",
                    "Inventory",
                    "Use",
                    "Vault",
                    "Sheathe",
                    "Unsheathe",
                    "Ability_",
                    "Attack_Special",
                ];
                /// The dodge fragment of each equip load (`ActionConditionEquipLoadCategory`): the
                /// trace's dodges tell the retail character's load.
                const LOAD_DODGES: [(&str, EquipLoad); 3] = [
                    ("Dodge_Roll_Fast", EquipLoad::Fast),
                    ("Dodge_Roll", EquipLoad::Normal),
                    ("Dodge_Roll_Slow", EquipLoad::Slow),
                ];
                /// The sequence tag of a shield in the off hand: the trace does not tell the
                /// shield's kind, which the shield actions ask for.
                const SHIELD_TAG: &str = "shield_oh";
                /// The sequence tag of a body out of stamina: stamina does not carry over.
                const EXHAUSTED_TAG: &str = "exhausted";
                /// Each test weapon with the lowercase sequence tags of its own plays.
                const WEAPON_TAGS: [(Weapon, &[&str]); 15] = [
                    (SWORD, &["1h_melee", "sword"]),
                    (RAPIER, &["1h_melee", "rapier"]),
                    (HATCHET, &["1h_melee", "axe"]),
                    (FLAIL, &["1h_melee", "flail"]),
                    (SPEAR, &["2h_melee", "spear"]),
                    (GREAT_AXE, &["2h_melee", "greataxe"]),
                    (WAR_HAMMER, &["2h_melee", "warhammer"]),
                    (GREAT_SWORD, &["2h_melee", "greatsword"]),
                    (BOW, &["bow"]),
                    (MUSKET, &["2h_ranged"]),
                    (BLUNDERBUSS, &["2h_ranged", "blunderbuss"]),
                    (FIRE_STAFF, &["magicstaff", "fire"]),
                    (LIFE_STAFF, &["magicstaff", "heal"]),
                    (ICE_GAUNTLET, &["magicgauntlet", "ice"]),
                    (VOID_GAUNTLET, &["magicgauntlet", "voidgauntlet"]),
                ];

                /// A layer's play: its state and its sequence (`None` for the upper layer at
                /// rest); `None` for a layer that plays nothing.
                type Play = Option<(u8, Option<u32>)>;

                /// The retail client's own state after one record.
                #[derive(Debug, Clone, Copy)]
                struct Own {
                    /// The body's yaw (the camera yaw convention).
                    yaw: f32,
                    /// The camera's yaw and pitch.
                    view: LookDir,
                    /// The body's place on the ground plane, m.
                    ground: [f32; 2],
                    /// The body's height, m.
                    z: f32,
                    /// The plays of the compared layers.
                    layers: [Play; COMPARED_LAYERS],
                }

                /// One record of a retail trace.
                #[derive(Debug, Clone)]
                struct Step {
                    /// The record's counter.
                    counter: u16,
                    /// The inputs on, in order.
                    inputs: Vec<u32>,
                    /// The own state after it; `None` where the trace has no own line.
                    own: Option<Own>,
                }

                /// A clean stretch of a trace: from a body at rest to the next rest.
                #[derive(Debug)]
                struct Stretch {
                    /// Its name: the trace's file name and the first record's counter.
                    name: String,
                    /// The weapon drawn.
                    weapon: Weapon,
                    /// The character's equip load.
                    load: EquipLoad,
                    /// The records, the first one at rest.
                    steps: Vec<Step>,
                }

                /// The tables the guard reads: the input names and the sequences.
                struct Tables {
                    inputs: Vec<String>,
                    slayer: PlayerSlayer,
                }

                impl Tables {
                    fn load() -> Self {
                        let layout = nw_content::layout::repo_layout();
                        Self {
                            inputs: PlayerAbilities::load(&layout).expect("abilities").inputs,
                            slayer: PlayerSlayer::load(&layout).expect("slayer"),
                        }
                    }

                    /// The number of input `name` of the trace.
                    fn input_number(&self, name: &str) -> u32 {
                        let named = NAMED_INPUTS.iter().find(|(own, _)| *own == name);
                        named.map_or_else(
                            || name.parse().unwrap_or_else(|_| panic!("input {name}")),
                            |(_, number)| *number,
                        )
                    }

                    fn input_name(&self, number: u32) -> &str {
                        &self.inputs[number as usize]
                    }

                    /// The fragment of `play`, `-` for none.
                    fn fragment(&self, play: Play) -> &str {
                        play.and_then(|(_, sequence)| sequence)
                            .and_then(|sequence| self.slayer.fragment_name(sequence))
                            .unwrap_or("-")
                    }

                    /// A play as the report shows it: state, fragment, sequence and its tags.
                    fn shown(&self, play: Play) -> String {
                        play.map_or_else(
                            || "none".to_owned(),
                            |(state, sequence)| {
                                let tags = sequence.map_or(&[][..], |sequence| {
                                    self.slayer.sequence_tags(sequence)
                                });
                                format!(
                                    "{state}:{}#{}{tags:?}",
                                    self.fragment(play),
                                    sequence.map_or(NONE_NUMBER, i64::from)
                                )
                            },
                        )
                    }

                    /// Whether `own` is a body at rest: no body action, the upper layer at
                    /// rest and no aim.
                    fn at_rest(&self, own: &Own) -> bool {
                        self.fragment(own.layers[0]) == REST_FRAGMENT
                            && own.layers[1] == Some((UPPER_REST_STATE, None))
                            && own.layers[2].is_none()
                    }

                    /// Why the flat test world cannot play `step` as retail did; `None` when
                    /// it can.
                    fn left_out(&self, step: &Step) -> Option<String> {
                        for &input in &step.inputs {
                            let name = self.input_name(input);
                            if SCREEN_INPUTS.contains(&name)
                                || ABILITY_INPUTS.iter().any(|start| name.starts_with(start))
                            {
                                return Some(format!("input {name}"));
                            }
                        }
                        for play in step.own.iter().flat_map(|own| own.layers) {
                            let fragment = self.fragment(play);
                            if LEFT_OUT_FRAGMENTS
                                .iter()
                                .any(|start| fragment.starts_with(start))
                            {
                                return Some(format!("fragment {fragment}"));
                            }
                            let tags = play
                                .and_then(|(_, sequence)| sequence)
                                .map_or(&[][..], |sequence| self.slayer.sequence_tags(sequence));
                            if tags.iter().any(|tag| tag == EXHAUSTED_TAG) {
                                return Some(format!("exhausted {fragment}"));
                            }
                        }
                        None
                    }

                    /// The weapons whose tags the plays of `own` hold, without one whose tags
                    /// another's hold (a musket's stance tag in a blunderbuss play).
                    fn weapons(&self, own: &Own, found: &mut Vec<Weapon>) {
                        for sequence in own
                            .layers
                            .iter()
                            .flatten()
                            .filter_map(|(_, sequence)| *sequence)
                        {
                            let tags = self.slayer.sequence_tags(sequence);
                            for (weapon, wanted) in WEAPON_TAGS {
                                if wanted.iter().all(|tag| tags.iter().any(|own| own == tag))
                                    && !found.contains(&weapon)
                                {
                                    found.push(weapon);
                                }
                            }
                        }
                    }
                }

                /// The one weapon `found` names, after dropping each weapon whose tags another
                /// found weapon's tags hold; `None` when none or more than one is left.
                fn one_weapon(found: &[Weapon]) -> Option<Weapon> {
                    let tags_of = |weapon: Weapon| {
                        WEAPON_TAGS
                            .iter()
                            .find(|(own, _)| *own == weapon)
                            .map(|(_, tags)| *tags)
                            .expect("a weapon of the list")
                    };
                    let kept: Vec<Weapon> = found
                        .iter()
                        .copied()
                        .filter(|weapon| {
                            !found.iter().any(|other| {
                                other != weapon
                                    && tags_of(*weapon).len() < tags_of(*other).len()
                                    && tags_of(*weapon)
                                        .iter()
                                        .all(|tag| tags_of(*other).contains(tag))
                            })
                        })
                        .collect();
                    match kept.as_slice() {
                        [weapon] => Some(*weapon),
                        _ => None,
                    }
                }

                /// The value of field `key` of a trace line's `tokens`.
                fn field<'a>(tokens: &[&'a str], key: &str) -> &'a str {
                    tokens
                        .iter()
                        .find_map(|token| {
                            token
                                .strip_prefix(key)
                                .and_then(|rest| rest.strip_prefix('='))
                        })
                        .unwrap_or_else(|| panic!("field {key} of {tokens:?}"))
                }

                fn number<T: std::str::FromStr>(text: &str) -> T {
                    text.parse().unwrap_or_else(|_| panic!("a number: {text}"))
                }

                /// The plays of a trace `layers` field: `state:started:sequence` per layer.
                fn layer_plays(text: &str) -> [Play; COMPARED_LAYERS] {
                    let mut plays = [None; COMPARED_LAYERS];
                    for (play, layer) in plays.iter_mut().zip(text.split(',')) {
                        let parts: Vec<i64> = layer.split(':').map(number).collect();
                        let [state, _, sequence] = parts[..] else {
                            panic!("a layer: {layer}");
                        };
                        *play = (state != NONE_NUMBER).then(|| {
                            (
                                u8::try_from(state).expect("a state"),
                                (sequence != NONE_NUMBER)
                                    .then(|| u32::try_from(sequence).expect("a sequence")),
                            )
                        });
                    }
                    plays
                }

                /// The records of the trace at `path`, one per counter from its first input
                /// line to its last own line, each with the inputs of the newest input line
                /// (the trace logs the inputs only when they change).
                fn read_trace(path: &Path, tables: &Tables) -> Vec<Step> {
                    let file = std::fs::File::open(path)
                        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
                    let reader: Box<dyn BufRead> = if path.to_string_lossy().ends_with(GZIP_SUFFIX)
                    {
                        Box::new(BufReader::new(MultiGzDecoder::new(file)))
                    } else {
                        Box::new(BufReader::new(file))
                    };
                    let mut inputs: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
                    let mut owns: BTreeMap<u64, Own> = BTreeMap::new();
                    let (mut newest, mut wraps) = (None::<u64>, 0);
                    for line in reader.lines() {
                        let line = line.expect("a trace line");
                        let tokens: Vec<&str> = line.split_whitespace().collect();
                        let Some(kind) = tokens.get(2) else { continue };
                        if *kind != "OWN" && *kind != "INPUT" {
                            continue;
                        }
                        let raw: u64 = number(field(&tokens, "counter"));
                        if newest.is_some_and(|newest| raw + COUNTER_WRAP_DROP < newest) {
                            wraps += 1;
                        }
                        newest = Some(raw);
                        let counter = raw + wraps * COUNTER_SPAN;
                        if *kind == "INPUT" {
                            let on = field(&tokens, "on");
                            let mut numbers: Vec<u32> = if on == NO_INPUT {
                                Vec::new()
                            } else {
                                on.split(',')
                                    .map(|name| tables.input_number(name))
                                    .collect()
                            };
                            numbers.sort_unstable();
                            inputs.insert(counter, numbers);
                        } else {
                            let place: Vec<f32> =
                                field(&tokens, "pos").split(',').map(number).collect();
                            owns.insert(
                                counter,
                                Own {
                                    yaw: number(field(&tokens, "yaw")),
                                    view: LookDir {
                                        yaw: number(field(&tokens, "cam_yaw")),
                                        pitch: number(field(&tokens, "cam_pitch")),
                                    },
                                    ground: [place[0], place[1]],
                                    z: place[2],
                                    layers: layer_plays(field(&tokens, "layers")),
                                },
                            );
                        }
                    }
                    let (Some(first), Some(last)) =
                        (inputs.keys().next().copied(), owns.keys().last().copied())
                    else {
                        panic!("{}: no records", path.display());
                    };
                    let mut steps = Vec::new();
                    let mut held: &[u32] = &[];
                    let mut since_own = 0;
                    for counter in first..=last {
                        if let Some(changed) = inputs.get(&counter) {
                            held = changed;
                        }
                        let own = owns.get(&counter).copied();
                        since_own = if own.is_some() { 0 } else { since_own + 1 };
                        assert!(
                            since_own <= MOST_MISSING_OWN,
                            "{}: no own line up to counter {counter}",
                            path.display()
                        );
                        steps.push(Step {
                            counter: u16::try_from(counter % COUNTER_SPAN).expect("a counter"),
                            inputs: held.to_vec(),
                            own,
                        });
                    }
                    steps
                }

                /// The equip load of the character of trace `name` of records `steps`: the one
                /// its dodges tell; the default load when it does not dodge.
                fn trace_load(name: &str, steps: &[Step], tables: &Tables) -> EquipLoad {
                    let mut loads: Vec<EquipLoad> = Vec::new();
                    for own in steps.iter().filter_map(|step| step.own.as_ref()) {
                        let fragment = tables.fragment(own.layers[0]);
                        let load = LOAD_DODGES
                            .iter()
                            .find(|(dodge, _)| *dodge == fragment)
                            .map(|(_, load)| *load);
                        if let Some(load) = load.filter(|load| !loads.contains(load)) {
                            loads.push(load);
                        }
                    }
                    match loads.as_slice() {
                        [] => EquipLoad::default(),
                        [load] => *load,
                        _ => panic!("{name}: the dodges tell more than one load: {loads:?}"),
                    }
                }

                /// The clean stretches of trace `name` of records `steps`: each from a body
                /// settled at rest, through moves and weapon actions the flat test world can
                /// play, to the next settled rest or to the record before one it cannot play;
                /// with the reasons other stretches were left out.
                fn stretches(
                    name: &str,
                    steps: &[Step],
                    tables: &Tables,
                    left_out: &mut BTreeMap<String, usize>,
                ) -> Vec<Stretch> {
                    let load = trace_load(name, steps, tables);
                    let mut found = Vec::new();
                    let mut close = |part: &[Step]| {
                        let mut weapons = Vec::new();
                        let (mut low, mut high) = (f32::MAX, f32::MIN);
                        let mut shield = false;
                        for own in part.iter().filter_map(|step| step.own.as_ref()) {
                            tables.weapons(own, &mut weapons);
                            (low, high) = (low.min(own.z), high.max(own.z));
                            shield |= own.layers.iter().flatten().any(|(_, sequence)| {
                                sequence.is_some_and(|sequence| {
                                    tables
                                        .slayer
                                        .sequence_tags(sequence)
                                        .iter()
                                        .any(|tag| tag == SHIELD_TAG)
                                })
                            });
                        }
                        let mut at_start = Vec::new();
                        if let Some(own) = part.first().and_then(|step| step.own.as_ref()) {
                            tables.weapons(own, &mut at_start);
                        }
                        let reason = match one_weapon(&weapons) {
                            _ if part.len() < FEWEST_RECORDS => "short".to_owned(),
                            _ if high - low > MOST_RISE_M => "climbs".to_owned(),
                            _ if shield => "shield".to_owned(),
                            None => format!("weapons {weapons:?}"),
                            Some(weapon) if one_weapon(&at_start) != Some(weapon) => {
                                "starts sheathed".to_owned()
                            }
                            Some(weapon) => {
                                found.push(Stretch {
                                    name: format!("{name}@{}", part[0].counter),
                                    weapon,
                                    load,
                                    steps: part.to_vec(),
                                });
                                return;
                            }
                        };
                        *left_out.entry(reason).or_default() += 1;
                    };
                    let mut start: Option<usize> = None;
                    let (mut rested, mut moved) = (0, false);
                    for (index, step) in steps.iter().enumerate() {
                        if tables.left_out(step).is_some() {
                            if let Some(first) = start.filter(|_| moved) {
                                close(&steps[first..index]);
                            }
                            (start, rested, moved) = (None, 0, false);
                            continue;
                        }
                        let Some(own) = &step.own else { continue };
                        if tables.at_rest(own) {
                            rested += 1;
                        } else {
                            (rested, moved) = (0, true);
                        }
                        match start {
                            None if rested >= SETTLED_RECORDS => {
                                (start, moved) = (Some(index), false);
                            }
                            Some(first) if moved && rested >= SETTLED_RECORDS => {
                                close(&steps[first..=index]);
                                (start, moved) = (Some(index), false);
                            }
                            _ => {}
                        }
                    }
                    found
                }

                impl Driven {
                    /// Sends one keyboard record that holds exactly the inputs `inputs` and
                    /// looks along `view`.
                    fn replay(&mut self, inputs: &[u32], view: LookDir, input_count: u32) {
                        let left_out: Vec<u32> = (0..input_count)
                            .filter(|input| inputs.binary_search(input).is_err())
                            .collect();
                        let controls = ClientControls::new(InputDevice::Keys)
                            .with_recorded(inputs)
                            .with_left_out(&left_out);
                        self.view = view;
                        let record = self.frame(&controls, self.frame_s);
                        let sent: Vec<u32> = (0..input_count)
                            .filter(|input| record.input_on(*input))
                            .collect();
                        assert_eq!(sent, inputs, "the record holds the retail inputs");
                        self.controls = controls;
                        self.send(record);
                    }

                    /// The plays of the compared layers.
                    fn layer_plays(&self) -> [Play; COMPARED_LAYERS] {
                        let plays = self.player().slayer.cage_plays();
                        std::array::from_fn(|layer| {
                            plays
                                .iter()
                                .find(|play| usize::from(play.layer) == layer)
                                .map(|play| (play.state, play.sequence))
                        })
                    }

                    /// Gives the player the equip load `load`, turns its body to `yaw` and the
                    /// camera to `view`.
                    fn set_up(&mut self, load: EquipLoad, yaw: f32, view: LookDir) {
                        let mut player = self
                            .world
                            .world
                            .get_mut::<Player>(self.entity)
                            .expect("player");
                        player.tracked.set_equip_load(load);
                        player.facing.yaw = Some(yaw);
                        player.view = Some(view);
                    }
                }

                /// What one stretch gave: the records compared, the ones that differ, and
                /// the differing plays (layer, retail, server) with their records.
                struct Played {
                    compared: usize,
                    differing: usize,
                    differences: BTreeMap<(usize, String, String), usize>,
                }

                /// Plays `stretch` into a test world; `Err` when the world does not start at
                /// the stretch's rest.
                fn play(stretch: &Stretch, tables: &Tables) -> Result<Played, String> {
                    let input_count = u32::try_from(tables.inputs.len()).expect("inputs");
                    let mut driven = Driven::new(RETAIL, &[Armed::of(stretch.weapon, &[])]);
                    driven.frame_s = CLIENT_FRAME_S;
                    let (first, rest) = stretch.steps.split_first().expect("a first record");
                    let start = first.own.expect("a stretch starts on an own line");
                    for _ in 0..SETTLE_RECORDS {
                        driven.set_up(stretch.load, start.yaw, start.view);
                        driven.replay(&first.inputs, start.view, input_count);
                    }
                    if driven.layer_plays() != start.layers {
                        return Err(format!(
                            "{} {}: the world rests in {:?}, retail in {:?}",
                            stretch.name,
                            stretch.weapon.item_class,
                            driven.layer_plays().map(|play| tables.shown(play)),
                            start.layers.map(|play| tables.shown(play)),
                        ));
                    }
                    let mut played = Played {
                        compared: 0,
                        differing: 0,
                        differences: BTreeMap::new(),
                    };
                    let shown = std::env::var(SHOW_SWITCH).is_ok_and(|name| name == stretch.name);
                    let mut view = start.view;
                    let mut inputs_before = &first.inputs;
                    // The newest own place and the records since it, for the retail body speed.
                    let (mut ground_before, mut records_since) = (start.ground, 0_u16);
                    for step in rest {
                        if let Some(own) = step.own {
                            view = own.view;
                        }
                        driven.replay(&step.inputs, view, input_count);
                        records_since += 1;
                        if shown {
                            let names = |inputs: &[u32], others: &[u32]| -> Vec<&str> {
                                inputs
                                    .iter()
                                    .filter(|input| !others.contains(input))
                                    .map(|input| tables.input_name(*input))
                                    .collect()
                            };
                            println!(
                                "{} on {:?} off {:?}",
                                step.counter,
                                names(&step.inputs, inputs_before),
                                names(inputs_before, &step.inputs),
                            );
                            let retail_speed = step.own.map(|own| {
                                let [east, north] = own.ground;
                                let [east_before, north_before] = ground_before;
                                (east - east_before).hypot(north - north_before)
                                    / (f32::from(records_since) * CLIENT_FRAME_S)
                            });
                            let [right, forward] = driven.player().tracked.velocity();
                            println!(
                                "    retail {:?} speed {retail_speed:?}\n    server {:?} speed {}\n    server tags {:?}\n    server effects {:?}",
                                step.own
                                    .map(|own| own.layers.map(|play| tables.shown(play))),
                                driven.layer_plays().map(|play| tables.shown(play)),
                                right.hypot(forward),
                                driven.player().slayer.cage_state().tags(),
                                driven
                                    .player()
                                    .status_effects
                                    .held_view(&driven.world.content.status_effects)
                                    .effects,
                            );
                        }
                        if let Some(own) = step.own {
                            (ground_before, records_since) = (own.ground, 0);
                        }
                        inputs_before = &step.inputs;
                        let Some(own) = step.own else { continue };
                        played.compared += 1;
                        let server = driven.layer_plays();
                        let mut differs = false;
                        for (layer, (retail, server)) in own.layers.iter().zip(server).enumerate() {
                            if *retail != server {
                                differs = true;
                                *played
                                    .differences
                                    .entry((layer, tables.shown(*retail), tables.shown(server)))
                                    .or_default() += 1;
                            }
                        }
                        played.differing += usize::from(differs);
                    }
                    Ok(played)
                }

                /// The file of trace `relative`: as it is, or compressed when only that is kept.
                fn trace_file(relative: &str) -> PathBuf {
                    let plain = repo_path(relative);
                    if plain.exists() {
                        return plain;
                    }
                    let compressed = repo_path(&format!("{relative}{GZIP_SUFFIX}"));
                    assert!(
                        compressed.exists(),
                        "trace {relative}: neither it nor {} is there",
                        compressed.display()
                    );
                    compressed
                }

                /// The repository path of `relative`.
                fn repo_path(relative: &str) -> PathBuf {
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join(REPO_FROM_CRATE)
                        .join(relative)
                }

                #[test]
                fn the_retail_stretches_play_no_worse_than_their_stored_counts() {
                    let tables = Tables::load();
                    let mut left_out = BTreeMap::new();
                    let mut all = Vec::new();
                    for trace in TRACES {
                        let name = Path::new(trace)
                            .file_name()
                            .expect("a file name")
                            .to_string_lossy()
                            .into_owned();
                        let steps = read_trace(&trace_file(trace), &tables);
                        all.extend(stretches(&name, &steps, &tables, &mut left_out));
                    }
                    println!("left out: {left_out:?}");
                    let mut counts = BTreeMap::new();
                    let mut start_faults = Vec::new();
                    let mut per_weapon: BTreeMap<String, (usize, usize, usize)> = BTreeMap::new();
                    for stretch in &all {
                        match play(stretch, &tables) {
                            Err(fault) => start_faults.push(fault),
                            Ok(played) => {
                                let mut named: Vec<_> = played.differences.iter().collect();
                                named.sort_by(|one, other| other.1.cmp(one.1));
                                println!(
                                    "{} {}: {} of {} records differ; {:?}",
                                    stretch.name,
                                    stretch.weapon.item_class,
                                    played.differing,
                                    played.compared,
                                    &named[..named.len().min(REPORTED_DIFFERENCES)],
                                );
                                let total = per_weapon
                                    .entry(stretch.weapon.item_class.to_owned())
                                    .or_default();
                                *total = (
                                    total.0 + 1,
                                    total.1 + played.compared,
                                    total.2 + played.differing,
                                );
                                counts.insert(stretch.name.clone(), played.differing);
                            }
                        }
                    }
                    for (weapon, (stretches, compared, differing)) in &per_weapon {
                        println!(
                            "{weapon}: {stretches} stretches, {differing} of {compared} records differ"
                        );
                    }
                    assert!(
                        start_faults.is_empty(),
                        "start faults:\n{}",
                        start_faults.join("\n")
                    );
                    let stored_path = repo_path(STORED_COUNTS);
                    if std::env::var_os(STORE_SWITCH).is_some() {
                        std::fs::create_dir_all(stored_path.parent().expect("a folder"))
                            .expect("the counts folder");
                        std::fs::write(
                            &stored_path,
                            serde_json::to_string_pretty(&counts).expect("counts"),
                        )
                        .expect("the stored counts");
                        return;
                    }
                    let stored: BTreeMap<String, usize> = serde_json::from_str(
                        &std::fs::read_to_string(&stored_path).unwrap_or_else(|error| {
                            panic!(
                                "{}: {error}; run once with {STORE_SWITCH}=1 to store the counts",
                                stored_path.display()
                            )
                        }),
                    )
                    .expect("the stored counts");
                    assert_eq!(
                        stored.keys().collect::<Vec<_>>(),
                        counts.keys().collect::<Vec<_>>(),
                        "the stretches changed; run with {STORE_SWITCH}=1 to store them"
                    );
                    let worse: Vec<String> = counts
                        .iter()
                        .filter(|(name, count)| **count > stored[*name])
                        .map(|(name, count)| format!("{name}: {} -> {count}", stored[name]))
                        .collect();
                    let better: Vec<String> = counts
                        .iter()
                        .filter(|(name, count)| **count < stored[*name])
                        .map(|(name, count)| format!("{name}: {} -> {count}", stored[name]))
                        .collect();
                    println!("better (store them with {STORE_SWITCH}=1): {better:?}");
                    assert!(
                        worse.is_empty(),
                        "stretches that play less like retail:\n{}",
                        worse.join("\n")
                    );
                }
            }
        }
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! The rows of the player's action lists ([`AbilityList`]: the weapon classes a list is on for,
//! its actions, the fragments they play, and the cooldown, mana and spell rows they name;
//! abilities design note, 2026-10-31), which the player grid holds
//! ([`crate::player_cage::PlayerCage`]), and the player ability table
//! (`combat/player-abilities.json`, written by `content-tool player-abilities`, read here): the
//! client's input action names in input-number order.
//!
//! The player script runner (`nw_sim_core::cage_runner`) is the one interpreter of the lists, as
//! the client's engine runs them on each input record.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nw_formats::mannequin::{
    AbilityUse, CageWorld, CastKind, ChargeTake, Condition, FragmentCase, GroupClear,
    MotionActivity, MoveClear, StateActivity, TagActivity, TagGroup,
};
use serde::{Deserialize, Serialize};

use crate::generated::SpellData;
use crate::layout::{ContentLayout, PLAYER_ABILITIES, write_atomic};
use crate::player_attacks::{BasicAttack, Flight};

/// A bad table file.
#[derive(Debug, thiserror::Error)]
pub enum PlayerAbilitiesError {
    /// The file cannot be read or written.
    #[error("player ability table {path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// Why.
        source: std::io::Error,
    },
    /// The file is not the table's JSON.
    #[error("player ability table: {0}")]
    Json(#[from] serde_json::Error),
}

/// A `CAGE-Named` clip of a fragment: the marker it sets while it plays.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FragmentMarker {
    /// The marker (`Magic_IsReadying_Smite`).
    pub name: String,
    /// When it starts, ms after the fragment starts.
    pub start_ms: u64,
    /// When it ends, ms after the fragment starts; `None` for a clip that is the last of its
    /// layer: it lasts while its fragment plays ([`FragmentRow::markers_at`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
}

/// Whether a clip from `start_ms` to `end_ms` (`None`: while its fragment plays) is on
/// `since_start_ms` after its fragment started. A clip that is the last of its procedural layer
/// has no end of its own and stays on while its action keeps the fragment, also past the end of
/// the fragment's animation layers (Inferred from the data: the fire staff's
/// `Ability_Fire_Staff_Speed_Loop` sets `BlockDisabled` from 0 s with no end, and its animation
/// loops; the client data has no other end for it).
fn clip_on(start_ms: u64, end_ms: Option<u64>, since_start_ms: u64) -> bool {
    since_start_ms >= start_ms && end_ms.is_none_or(|end_ms| since_start_ms < end_ms)
}

/// A `CAGE-TransitionInstant` clip of a fragment: while it plays, the action it names takes the
/// place of the action that plays the fragment when its input is on and its condition holds
/// (the fire staff's `Ability_Fire_Staff_Incinerate_Intro` goes on to its `_Loop`, which only
/// starts this way). A `CAGE-TransitionBuffered` clip before it on its layer to the same place
/// keeps a key press for it: when the input and condition hold while the buffered clip plays,
/// the transition is taken once the instant clip starts (the flail's abilities: buffered from
/// 0.1 s, instant from 1.4 s of `Ability_Flail_Slam`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FragmentTransition {
    /// Where it leads.
    pub to: TransitionTo,
    /// `Input`: the input that must be on; `None` for none or `Test_AlwaysTrue`.
    pub input: Option<String>,
    /// `Condition`: the list's named condition, resolved; `None` for none.
    pub condition: Option<Condition>,
    /// When it starts, ms after the fragment starts.
    pub start_ms: u64,
    /// When it ends, ms after the fragment starts; `None` for a clip that is the last of its
    /// layer: it lasts while its fragment plays ([`FragmentTransition::on_at`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
    /// When its `CAGE-TransitionBuffered` clip starts, ms after the fragment starts; `None`
    /// without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer_start_ms: Option<u64>,
    /// The clip's `TransitionKey` when its `SingleActivationKeyLockout` is on; `None` without
    /// one. Observed (`FUN_14257e240`, the clip update): a clip that fires locks its key to the
    /// id of its owner, and a clip whose key is locked to that id does not fire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_key: Option<String>,
}

impl FragmentTransition {
    /// Whether it is on `since_start_ms` after its fragment started: from its start to its end,
    /// or while the fragment plays when it has no end.
    pub fn on_at(&self, since_start_ms: u64) -> bool {
        self.on_from(self.start_ms, since_start_ms)
    }

    /// [`FragmentTransition::on_at`] for a start of `start_ms` in place of its own: a client
    /// marker that opens it.
    pub fn on_from(&self, start_ms: u64, since_start_ms: u64) -> bool {
        clip_on(start_ms, self.end_ms, since_start_ms)
    }
}

/// Where a transition clip leads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionTo {
    /// Another action starts and the running one stops: the clip's `NewAction`.
    Action(String),
    /// The running action goes on with another fragment: the clip's `NewFragment` without a
    /// `NewAction`, also one that an action of the list plays (the life staff's
    /// `Ability_Life_Staff_HealingWave` goes on to its `Ability_Life_Staff_HealingWave_Aim` after
    /// 0.43 s, and to `Magic_LowerWeapon`, whose
    /// `Magic_AimExit` marker ends the action, when the aim is left).
    Fragment(String),
}

/// One entry (option) of a fragment the actions of a list play. A fragment has an entry for each
/// tag state its animation database names, and Mannequin plays the entry of the character's tag
/// state ([`AbilityList::fragment_for`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FragmentRow {
    /// Its name.
    pub name: String,
    /// The Mannequin tags of the entry (its `Tags`, split at `+`): it plays for a tag state that
    /// holds all of them. Empty for the default entry. Observed (`player_bow.adb`, build
    /// 25810808): `Bow_ReadyWeapon_UpperBody` goes on to `Bow_Penetrating_Aim_SubState` in its
    /// `Bow+PenetratingAim` entry, to `Bow_RainOfArrows_AimSubState` in its `Bow+HeavyAim` one
    /// and to the archery list's `Bow_AimChargeShoot_SubState` in its `Bow` one.
    #[serde(default)]
    pub tags: Vec<String>,
    /// The Mannequin scopes it plays on for the list's stance (`UpperBody`, `Weapon`): a
    /// fragment that starts on a scope takes it from the one that played there. Empty when the
    /// controller definitions do not name the fragment.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// How long its animation layers play, ms: the longest layer, its last clip played to the
    /// clip's end; for a fragment that ends in a loop ([`FragmentRow::loops`]), until that loop
    /// starts. 0 when the build found no clip of it, or for an entry without clips (the musket's
    /// `Ability_Musket_LoadChargeShot_UB` for the tags `2H_Ranged+Rifle`).
    pub length_ms: u64,
    /// Whether its first animation layer ends in a looping clip (`flags="Loop"`, no clip after
    /// it): the fragment never finishes by itself, and plays until its action stops or a
    /// transition moves it on (Observed: 30 retail fire staff Flame Thrower plays, whose
    /// `Ability_Fire_Staff_FlameThrower` loops from 0.633 s and whose action stops when it is
    /// done, lasted 1.39 to 3.82 s (p10 to p90) until its exit transition; 19 Ice Gauntlet
    /// Entombed plays 2.2 to 10.5 s, whose `Ability_IceMagic_Entombed_Loop` loops from 0 s;
    /// ability ends of `abilityends`, all 1,195 retail ledgers of the capture index). A loop on a
    /// later layer only (an additive or hand pose) does not count: retail ends such a row as a
    /// row with no loop (content-tool `ends_in_loop`).
    #[serde(default)]
    pub loops: bool,
    /// Its markers, by start.
    pub markers: Vec<FragmentMarker>,
    /// Its transitions, by start.
    #[serde(default)]
    pub transitions: Vec<FragmentTransition>,
    /// The hit of its clips (as a basic attack's); `None` for a fragment that holds none.
    pub hit: Option<BasicAttack>,
    /// Its `CAGE-CastSpell` clips whose spell does not fly (a flying one is its
    /// [`FragmentRow::hit`]), by start.
    #[serde(default)]
    pub casts: Vec<FragmentCast>,
    /// Its `CAGE-PayManaCost` clips, by start.
    #[serde(default)]
    pub mana_pays: Vec<ManaPay>,
}

/// A `CAGE-CastSpell` clip of a fragment: it casts its spell from the caster when it starts,
/// while its condition holds. Observed (`player_magicstaff_fire.adb`, build 25810808): the fire
/// staff's Incinerate casts `Spell_Ability_FireStaff_Incinerate` only by such a clip of
/// `Ability_Fire_Staff_Incinerate_Loop`; no activity of its action casts a spell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FragmentCast {
    /// Its spell.
    pub spell: SpellRow,
    /// When it starts, ms after the fragment starts.
    pub start_ms: u64,
    /// The clip's named condition, resolved; `None` for none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<Condition>,
}

/// A `CAGE-PayManaCost` clip of a fragment: the player pays its `CostID`'s mana when it starts.
/// Observed (`player_magicstaff_fire.adb`, build 25810808): the fire staff's Flame Thrower
/// fragment pays `FireStaff_FlameThrower` in 49 clips over its 25 s; Burn Out's
/// `Ability_Fire_Staff_Speed_Loop` pays `FireStaff_Speed_Intro`; the ice gauntlet's Wind Chill
/// aim pays `IceMagic_WindChill`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManaPay {
    /// The mana it costs (`ManaCosts_Player`).
    pub cost: f32,
    /// When it starts, ms after the fragment starts.
    pub start_ms: u64,
}

impl FragmentRow {
    /// The markers it sets `since_start_ms` after it starts: each from its start to its end,
    /// one without an end while the fragment plays (the life staff's aim loop sets
    /// `Magic_IsReady_Heal` from 0.067 s on). A marker past the end of the animation layers is
    /// on while the action keeps the fragment (`IfFragmentDone` holds at the end of the
    /// animation layers, not of the procedural ones: Observed, 133 retail blunderbuss Vortex
    /// Shot plays, whose `Ability_Blunderbuss_VortexShot` animation lasts 1.333 s and whose
    /// `CanDodgeCancel` clip lasts to 3.05 s, ended 1.19 to 1.26 s after the server's answer in
    /// 105 of them; its action's only deactivation is `IfFragmentDone`).
    pub fn markers_at(&self, since_start_ms: u64) -> Vec<&str> {
        self.markers
            .iter()
            .filter(|marker| clip_on(marker.start_ms, marker.end_ms, since_start_ms))
            .map(|marker| marker.name.as_str())
            .collect()
    }

    /// Whether it is done at `time` in a record, `exit_offset_ms` before its end
    /// (`IfFragmentDone`), its end read as `end` says: its animation layers played to their end
    /// less the offset; a fragment that ends in a loop is never done.
    ///
    /// Observed (client build 25810808): `IfFragmentDone` (`FUN_142a63d40`) holds when the
    /// action's fragment plays once (action flag `0x1000`, set at install from its scope) and the
    /// scope's fragment time is at least its duration less `ExitOffsetSeconds` (0.2 s when the
    /// test names none: `nw_formats::mannequin::DEFAULT_EXIT_OFFSET_MS`). The duration is
    /// the sum of the fragment's normal parts (`FUN_146dc23a0`), with no blend-out term, and
    /// every CAGE action is built without the automatic blend-out (flag `0x2`,
    /// `FUN_142a5e5d0`).
    pub fn done_at(&self, time: FragmentTime, exit_offset_ms: u32, end: FragmentEnd) -> bool {
        let exit_offset_ms = u64::from(exit_offset_ms);
        let done = match end {
            FragmentEnd::Passed if exit_offset_ms == 0 => time.at_record_start_ms >= self.length_ms,
            FragmentEnd::Passed => time.at_record_end_ms + exit_offset_ms > self.length_ms,
            FragmentEnd::Reached => time.at_record_end_ms + exit_offset_ms >= self.length_ms,
            FragmentEnd::Stunned(stun_ms) => {
                time.at_record_end_ms + exit_offset_ms >= self.length_ms.min(stun_ms)
            }
        };
        !self.loops && done
    }
}

/// A fragment's time in a record, ms from the fragment's start ([`FragmentRow::done_at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragmentTime {
    /// At the start of the record.
    pub at_record_start_ms: u64,
    /// At the end of the record: the start plus the record's frame.
    pub at_record_end_ms: u64,
}

/// How a fragment's end is read ([`FragmentRow::done_at`]). The split is Inferred from the
/// ends below; its client cause is Unknown. Lead (cage-engine notes 6.7, Observed): the scope's
/// fragment time starts at minus its transition parts, which a fragment that follows another on
/// its scope may have; a transition shorter than a frame moves only an end on a frame edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FragmentEnd {
    /// An action's own fragment. With no exit offset, the time at the start of the record
    /// reaches the end: done in the record after the one whose time reaches its end. With an
    /// exit offset, the time at the end of the record passes the end less the offset: done in
    /// the record whose time passes it, which is the record after on a frame edge. Observed
    /// (retail own ledgers of the pinned build, 15 of 15, seqmine `attackseq3`): the ice
    /// gauntlet's heavy `Ability_IceMagic_Heavy` (1,030 ms less 0.2 s, 24.9 frames) went on to
    /// the held key's charge 24 records after its start; ours, which read the time at the start
    /// of the record, went on at 25, the client took over and cast a light (live 2026-12-09).
    /// Observed (live 2026-12-08, replay
    /// `test-20261208c`, the client's first records): the great sword's sheathe (1,000 ms less
    /// 0.2 s, 24 frames) rested 24 records after its start, the hatchet's (600 ms less 0.2 s)
    /// 12, the hatchet's draw (833 ms, 25 frames) 25, the great sword's (1,467 ms, 44 frames)
    /// 44; retail's run `Nav_Stop` (733 ms less 0.2 s, 16 frames) ends 6 records before its
    /// 22-record length. Off a frame edge (patched client traces 2026-12-09, the key held): the
    /// life staff's heavy cast `Magic_Staff_Cast_Primary_C2` (1,230 ms, 36.9 frames, done with
    /// no offset) rested its layer 37 records after its start; ours, which read the time at the
    /// end of the record, rested it at 36, and the client took over. Rain of Arrows' 1,344 ms
    /// shot ended 41 records in (live 2026-12-04; whether that count takes in its start
    /// record: Unknown).
    Passed,
    /// The time at the end of the record reaches the end: a hit reaction's fragment
    /// (`SetReactionFragment`). Retail: a
    /// level 0 shake (`unarmed_r0_f`, 567 ms, 17 frames) cleared its slot 16 records after its
    /// start record (new character 2026-09-18, 94.211 s).
    Reached,
    /// A hit reaction's fragment with no `CanTransition` marker, cut at its hit's stun, ms
    /// (`HitStun`): the time at the end of the record reaches the stun, or the fragment's end
    /// when that comes first, as [`FragmentEnd::Reached`] reaches the end. Observed (retail own
    /// ledger, new character 2026-09-18, seqmine `attackseq3`, records of 1/30 s): the great
    /// sword's `2960` (`r_R2_F`, 800 ms) of a `HitStun` 18 hit started in record 7682 and ended
    /// (`16=45`) in record 7699, 18 frames in; the presses of 7688 and 7693 started nothing,
    /// the press of 7699 started the press start in 7700. The mined reactions end so for every
    /// stun ([`crate::player_attacks::ReactionEntry::stun_ms`]).
    Stunned(u64),
}

/// A `SpellData` row, as far as the server reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpellRow {
    /// `SpellID`.
    pub id: String,
    /// `SpellTypes` (`Ability`, `Celestial`, ...).
    pub types: Option<String>,
    /// `ShapeTypes` (`Sphere`, `Cone`, ...); `None`: no area.
    pub shape: Option<String>,
    /// `Radius`, m.
    pub radius_m: Option<f32>,
    /// `CastDistance`, m.
    pub cast_distance_m: Option<f32>,
    /// `Duration`, ms; -1 lasts until its projectile ends.
    pub duration_ms: Option<i64>,
    /// `DamageTableRow`.
    pub damage_row: Option<String>,
    /// `StatusEffects`, in order.
    pub status_effects: Vec<String>,
    /// `TargetTypes` (`Enemy`, `Friend`, `Self`, `All`, `Group`).
    pub target_types: Option<String>,
    /// The mana its `ManaCost` id costs.
    pub mana_cost: Option<f32>,
    /// Its projectile, when it flies; `None`: it is where it is cast.
    #[serde(default)]
    pub projectile: Option<SpellProjectile>,
    /// `ClearOnExit`: a target that leaves its area loses its status effects.
    #[serde(default)]
    pub clear_on_exit: bool,
    /// `ClearOnEnd`: the targets in its area lose its status effects when it ends.
    #[serde(default)]
    pub clear_on_end: bool,
    /// `SecondarySpellId`: the spell its projectile casts where it ends, or its area casts in
    /// itself (its own secondary and tertiary left out).
    #[serde(default)]
    pub secondary: Option<Box<SpellRow>>,
    /// `TertiarySpellId`: the spell it casts with its secondary, in the same place (its own
    /// secondary and tertiary left out).
    #[serde(default)]
    pub tertiary: Option<Box<SpellRow>>,
    /// How long the slice of its `SpellPrefabPath` keeps its area, ms: the first timed event of
    /// the slice that turns off its detection volume ([`SpellRow::lasting_ms`]); for a spell its
    /// parent casts in the parent's area, the parent's lasting ([`SpellRow::inner_spells`]).
    #[serde(default)]
    pub slice_lasting_ms: Option<u64>,
    /// `AttachToOwner`: its area moves with its caster.
    #[serde(default)]
    pub attach_to_owner: bool,
    /// The one-shot damage volumes of the slice of its `SpellPrefabPath`
    /// ([`SpellBlast`]), in slice order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blasts: Vec<SpellBlast>,
}

/// A damage volume of a spell's slice: from `after_ms` after its area opens until `until_ms`, it
/// hits each target inside its radius once with its damage row, and a pull of that row goes
/// toward the area's centre. Observed in the client data (`greataxe_gravitywell_vortex`):
/// Gravity Well's vortex pulls with `GreatAxe_GravityWell_Vortex` in 4 m from 0 to 3.5 s, roots
/// with `GreatAxe_GravityWell_Vortex_Root` in 0.5 m from 0 to 1.0 s, and bursts with
/// `GreatAxe_GravityWell_Burst` in 4 m from 3.0 s; the spell row names none of these rows.
/// Inferred: a target is taken once while the volume is active (the root's volume is a
/// detection capsule that the slice turns off at 1.0 s).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpellBlast {
    /// When it starts to hit, ms after its area opens.
    pub after_ms: u64,
    /// When it stops, ms after its area opens; `None`: when its area ends.
    pub until_ms: Option<u64>,
    /// Its radius, m.
    pub radius_m: f32,
    /// Its damage row.
    pub damage_row: String,
}

/// The separator of a spell row's status effects (`A,B`).
const SPELL_EFFECT_SEPARATOR: char = ',';
/// A text cell that is on (`ClearOnExit`).
const CELL_TRUE: &str = "1";

impl SpellRow {
    /// The spell of the `SpellData` row `row`: its `ManaCost` id costs `mana_cost`, it flies as
    /// `projectile`, it casts `secondary` and `tertiary` (`inner`) where it ends, and its slice
    /// keeps its area `slice_lasting_ms` and holds the damage volumes `blasts`.
    pub fn of_data(
        row: &SpellData,
        mana_cost: Option<f32>,
        projectile: Option<SpellProjectile>,
        [secondary, tertiary]: [Option<SpellRow>; 2],
        (slice_lasting_ms, blasts): (Option<u64>, Vec<SpellBlast>),
    ) -> Self {
        Self {
            id: row.spell_id.clone(),
            types: row.spell_types.clone(),
            shape: row.shape_types.clone(),
            // Lengths of metres.
            radius_m: row.radius.map(|radius| radius as f32),
            cast_distance_m: row.cast_distance.map(|distance| distance as f32),
            duration_ms: row.duration,
            damage_row: row.damage_table_row.clone(),
            status_effects: row
                .status_effects
                .iter()
                .flat_map(|effects| effects.split(SPELL_EFFECT_SEPARATOR))
                .map(str::trim)
                .filter(|effect| !effect.is_empty())
                .map(str::to_owned)
                .collect(),
            target_types: row.target_types.clone(),
            mana_cost,
            projectile,
            clear_on_exit: row.clear_on_exit.as_deref() == Some(CELL_TRUE),
            clear_on_end: row.clear_on_end == Some(true),
            secondary: secondary.map(Box::new),
            tertiary: tertiary.map(Box::new),
            slice_lasting_ms,
            attach_to_owner: row.attach_to_owner == Some(true),
            blasts,
        }
    }

    /// How long its area lasts: a `Duration` above 0; else, when it does not fly, as long as its
    /// slice keeps it ([`SpellRow::slice_lasting_ms`]); else one pass (`None`). Observed in the
    /// client data: `VoidGauntlet_NullChamber_AoE` (Oblivion, `Duration` -1) turns off its
    /// detection volume 6 s after its slice starts and removes the slice at 7 s.
    pub fn lasting_ms(&self) -> Option<u64> {
        self.duration_ms
            .and_then(|duration| u64::try_from(duration).ok())
            .filter(|duration| *duration > 0)
            .or(self.slice_lasting_ms.filter(|_| self.projectile.is_none()))
    }

    /// The spells it casts in its own area where it ends: its secondary and its tertiary, each
    /// with this spell's shape, radius and lasting where the row has none. Observed in the data:
    /// Oblivion's `VoidGauntlet_NullChamber_DoT` and `_Empower`, the Slam upgrade's
    /// `Spell_Flail_Slam_AOE_DoT` and `_Support`, and Ice Shower's `IceMagic_Spell_Shower_Frostbite`
    /// and `_Quick` have no `Radius` and no `Duration` above 0, and only their parent's area
    /// holds the targets they apply to.
    pub fn inner_spells(&self) -> impl Iterator<Item = Self> + '_ {
        [&self.secondary, &self.tertiary]
            .into_iter()
            .flatten()
            .map(|inner| Self {
                shape: inner.shape.clone().or_else(|| self.shape.clone()),
                radius_m: inner.radius_m.or(self.radius_m),
                slice_lasting_ms: inner.lasting_ms().or_else(|| self.lasting_ms()),
                ..(**inner).clone()
            })
    }
}

/// The projectile of a spell: its `RangedAttackProfile` / `RangedAttackName` in the ranged
/// attack database and its prefab's flight.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpellProjectile {
    /// `m_maxRange`.
    pub range_m: f32,
    /// `m_projectileRadius`.
    pub radius_m: f32,
    /// How it flies; `None` for a hit scan (`m_isHitScan`).
    pub flight: Option<Flight>,
}

/// One spell an action casts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbilityCast {
    /// The conditions of the branches the cast is in.
    pub condition: Condition,
    /// How it aims.
    pub kind: CastKind,
    /// Its spell.
    pub spell: SpellRow,
}

/// One action of an ability list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListAction {
    /// Its name.
    pub name: String,
    /// Its fragment; empty for an action that plays none.
    pub fragment: String,
    /// It starts while this holds; `None`: it does not start by itself.
    pub activation: Option<Condition>,
    /// It stops when this holds; `None`: when its fragment is done.
    pub deactivation: Option<Condition>,
    /// Its tag activities: the Mannequin tags its start, its end and its branches set and unset.
    pub tag_activities: Vec<TagActivity>,
    /// Its ability parts (the ability it starts, costs, cooldowns, effects).
    pub ability: Option<AbilityUse>,
    /// The spells it casts.
    pub casts: Vec<AbilityCast>,
    /// The heart rune charge it takes as it starts (`ConsumeCharge`).
    #[serde(default)]
    pub charge_take: Option<ChargeTake>,
    /// The ability key presses it clears as it starts or stops (`ClearActiveAbilityMoveInput`).
    #[serde(default)]
    pub move_clears: Vec<MoveClear>,
    /// The tag groups it clears as it starts or stops (`ClearMannequinTagGroup`).
    #[serde(default)]
    pub group_clears: Vec<GroupClear>,
    /// The fragments it plays in place of its own (`ChangeActionFragment`): the first case
    /// whose condition holds as it starts.
    #[serde(default)]
    pub fragment_cases: Vec<FragmentCase>,
    /// Its state activities: weapon tags from a slot, sheathing, input clears and toggles, the
    /// weapon option in use, status effects.
    #[serde(default)]
    pub state_activities: Vec<StateActivity>,
    /// Its body motion activities: how it turns the body (`CameraRelativeFacing`,
    /// `InputRelativeFacing`) and how its clip's root moves it (`AnimationDrivenMotion`), each
    /// with its entries and their conditions ([`MotionActivity`]). Empty in a table written
    /// before they were kept.
    #[serde(default)]
    pub motion_activities: Vec<MotionActivity>,
}

impl ListAction {
    /// The casts whose conditions hold in `world`.
    pub fn casts_in(&self, world: &dyn CageWorld) -> Vec<&AbilityCast> {
        self.casts
            .iter()
            .filter(|cast| cast.condition.holds_in(world))
            .collect()
    }
}

/// One ability list of the player grid.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AbilityList {
    /// The item classes of the weapons it is on for (`WeaponRequirements`, any of them).
    pub weapon_classes: Vec<String>,
    /// Its actions, in file order.
    pub actions: Vec<ListAction>,
    /// The fragments its actions play.
    pub fragments: Vec<FragmentRow>,
    /// The `Cooldowns_Player` times its actions start or test and its fragment entries test, ms,
    /// by ability id.
    pub cooldowns_ms: BTreeMap<String, u64>,
    /// The `ManaCosts_Player` costs its actions and its fragment entries test, by cost id.
    pub mana_costs: BTreeMap<String, f32>,
    /// The groups of the player's tag definition (`playermaletags.xml`) that hold a tag its
    /// actions set or a group they clear: a tag that goes on takes the place of the other tags
    /// of its group, and a [`GroupClear`] takes all of them off.
    #[serde(default)]
    pub tag_groups: Vec<TagGroup>,
}

impl AbilityList {
    /// An entry of the fragment `name` (any case): the first the table holds. Its name, scopes
    /// and presence are those of every entry; [`AbilityList::fragment_for`] gives the entry that
    /// plays.
    pub fn fragment(&self, name: &str) -> Option<&FragmentRow> {
        self.fragment_entries(name).next()
    }

    /// The entries of the fragment `name` (any case), in table order.
    pub fn fragment_entries<'a, 'b>(
        &'a self,
        name: &'b str,
    ) -> impl Iterator<Item = &'a FragmentRow> + use<'a, 'b> {
        self.fragments
            .iter()
            .filter(move |fragment| fragment.name.eq_ignore_ascii_case(name))
    }

    /// The entry of the fragment `name` (any case) that Mannequin plays for the tag state
    /// `tags`: of the entries whose every tag is in `tags` (any case), the first with the most
    /// tags (as [`nw_formats::mannequin::AnimDatabase::options`] picks); `None` when no entry
    /// fits.
    pub fn fragment_for(&self, name: &str, tags: &[&str]) -> Option<&FragmentRow> {
        let fits = |fragment: &&FragmentRow| {
            fragment
                .tags
                .iter()
                .all(|tag| tags.iter().any(|own| own.eq_ignore_ascii_case(tag)))
        };
        self.fragment_entries(name).filter(fits).fold(
            None,
            |best: Option<&FragmentRow>, fragment| match best {
                Some(best) if best.tags.len() >= fragment.tags.len() => Some(best),
                _ => Some(fragment),
            },
        )
    }

    /// The action `name`.
    pub fn action(&self, name: &str) -> Option<&ListAction> {
        self.actions.iter().find(|action| action.name == name)
    }

    /// The cooldown time of ability `id` (any case), ms.
    pub fn cooldown_ms(&self, id: &str) -> Option<u64> {
        self.cooldowns_ms
            .iter()
            .find(|(own, _)| own.eq_ignore_ascii_case(id))
            .map(|(_, time)| *time)
    }

    /// The mana of cost `id` (any case).
    pub fn mana_cost(&self, id: &str) -> Option<f32> {
        self.mana_costs
            .iter()
            .find(|(own, _)| own.eq_ignore_ascii_case(id))
            .map(|(_, cost)| *cost)
    }
}

/// The player ability table.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlayerAbilities {
    /// The client's input action names, in input-number order
    /// ([`nw_formats::input_profile`]): the CAGE input names the lists test.
    #[serde(default)]
    pub inputs: Vec<String>,
}

impl PlayerAbilities {
    /// The table of `layout`.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerAbilitiesError`] when the file is missing or bad.
    pub fn load(layout: &ContentLayout) -> Result<Self, PlayerAbilitiesError> {
        let path = layout.file(PLAYER_ABILITIES);
        let text = std::fs::read_to_string(&path)
            .map_err(|source| PlayerAbilitiesError::Io { path, source })?;
        Ok(serde_json::from_str(&text)?)
    }

    /// Writes the table at `path`, creating parent folders.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerAbilitiesError`] when the file cannot be written.
    pub fn write(&self, path: &Path) -> Result<(), PlayerAbilitiesError> {
        let io = |source| PlayerAbilitiesError::Io {
            path: path.to_path_buf(),
            source,
        };
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).map_err(io)?;
        }
        write_atomic(path, &serde_json::to_vec_pretty(self)?).map_err(io)
    }

    /// The number of input action `name`; `None` when the client has no such input.
    #[must_use]
    pub fn input_number(&self, name: &str) -> Option<u32> {
        let at = self.inputs.iter().position(|input| input == name)?;
        u32::try_from(at).ok()
    }

    /// The input action names whose numbers `on` holds.
    pub fn inputs_on(&self, on: impl Fn(u32) -> bool) -> Vec<String> {
        self.inputs
            .iter()
            .enumerate()
            .filter(|(number, _)| u32::try_from(*number).is_ok_and(&on))
            .map(|(_, name)| name.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use nw_formats::mannequin::{CageState, InputTest};

    use super::*;

    const MARKER: &str = "Magic_IsReadying_Smite";
    const MARKER_START_MS: u64 = 200;
    const MARKER_END_MS: u64 = 600;
    const COOLDOWN: &str = "Ability_Life_Staff_Smite";
    const COOLDOWN_MS: u64 = 4_000;

    fn smite_list() -> AbilityList {
        AbilityList {
            weapon_classes: vec!["LifeStaff".to_owned()],
            actions: vec![ListAction {
                charge_take: None,
                move_clears: Vec::new(),
                group_clears: Vec::new(),
                fragment_cases: Vec::new(),
                state_activities: Vec::new(),
                motion_activities: Vec::new(),
                name: "Smite".to_owned(),
                fragment: "Smite".to_owned(),
                activation: Some(Condition::True),
                deactivation: None,
                tag_activities: Vec::new(),
                ability: None,
                casts: vec![AbilityCast {
                    condition: Condition::All(vec![
                        Condition::Input(InputTest::named("attack_shoot")),
                        Condition::Marker(MARKER.to_owned()),
                    ]),
                    kind: CastKind::Raycast,
                    spell: SpellRow {
                        id: "LifeStaff_Smite".to_owned(),
                        types: None,
                        shape: Some("Sphere".to_owned()),
                        radius_m: Some(3.0),
                        cast_distance_m: Some(20.0),
                        duration_ms: Some(500),
                        damage_row: None,
                        status_effects: Vec::new(),
                        target_types: Some("Enemy".to_owned()),
                        mana_cost: Some(16.0),
                        projectile: None,
                        clear_on_exit: false,
                        clear_on_end: false,
                        secondary: None,
                        tertiary: None,
                        slice_lasting_ms: None,
                        attach_to_owner: false,
                        blasts: Vec::new(),
                    },
                }],
            }],
            fragments: vec![FragmentRow {
                name: "Smite".to_owned(),
                tags: Vec::new(),
                scopes: Vec::new(),
                length_ms: 1_000,
                loops: false,
                markers: vec![FragmentMarker {
                    name: MARKER.to_owned(),
                    start_ms: MARKER_START_MS,
                    end_ms: Some(MARKER_END_MS),
                }],
                transitions: Vec::new(),
                hit: None,
                casts: Vec::new(),
                mana_pays: Vec::new(),
            }],
            cooldowns_ms: BTreeMap::from([(COOLDOWN.to_owned(), COOLDOWN_MS)]),
            mana_costs: BTreeMap::from([("LifeStaff_Smite".to_owned(), 16.0)]),
            tag_groups: Vec::new(),
        }
    }

    /// A `SpellData` row of `fields`.
    fn spell_row(fields: serde_json::Value) -> SpellRow {
        let row: SpellData = serde_json::from_value(fields).expect("row");
        SpellRow::of_data(&row, None, None, [None, None], (None, Vec::new()))
    }

    #[test]
    fn an_area_lasts_its_duration_else_its_slice_when_it_does_not_fly() {
        const DURATION_MS: i64 = 8_000;
        const SLICE_MS: u64 = 6_000;
        let timed = spell_row(serde_json::json!({ "spell_id": "Timed", "duration": DURATION_MS }));
        assert_eq!(timed.lasting_ms(), u64::try_from(DURATION_MS).ok());
        let slice = SpellRow {
            slice_lasting_ms: Some(SLICE_MS),
            ..spell_row(serde_json::json!({ "spell_id": "Slice", "duration": -1 }))
        };
        assert_eq!(slice.lasting_ms(), Some(SLICE_MS));
        let flying = SpellRow {
            projectile: Some(SpellProjectile {
                range_m: 20.0,
                radius_m: 0.5,
                flight: None,
            }),
            ..slice.clone()
        };
        assert_eq!(
            flying.lasting_ms(),
            None,
            "a flying spell's -1 is its flight"
        );
        assert_eq!(
            spell_row(serde_json::json!({ "spell_id": "Once", "duration": -1 })).lasting_ms(),
            None
        );
    }

    /// Oblivion's rows (client data): its area has a sphere of 5 m and its secondary and
    /// tertiary have neither shape nor radius nor a lasting of their own.
    #[test]
    fn the_inner_spells_take_the_area_lasting_shape_and_radius_they_lack() {
        const LASTING_MS: u64 = 6_000;
        const RADIUS_M: f32 = 5.0;
        const OWN_RADIUS_M: f32 = 2.0;
        let dot = spell_row(serde_json::json!({ "spell_id": "Dot", "duration": -1 }));
        let empower = spell_row(serde_json::json!({
            "spell_id": "Empower",
            "duration": -1,
            "radius": OWN_RADIUS_M,
        }));
        let area = SpellRow {
            slice_lasting_ms: Some(LASTING_MS),
            secondary: Some(Box::new(dot)),
            tertiary: Some(Box::new(empower)),
            ..spell_row(serde_json::json!({
                "spell_id": "Area",
                "duration": -1,
                "radius": RADIUS_M,
                "shape_types": "Sphere",
            }))
        };
        /// An inner spell's id, radius, shape and lasting.
        type Facts<'a> = (&'a str, Option<f32>, Option<&'a str>, Option<u64>);
        let inner: Vec<SpellRow> = area.inner_spells().collect();
        let facts: Vec<Facts<'_>> = inner
            .iter()
            .map(|spell| {
                (
                    spell.id.as_str(),
                    spell.radius_m,
                    spell.shape.as_deref(),
                    spell.lasting_ms(),
                )
            })
            .collect();
        assert_eq!(
            facts,
            [
                ("Dot", Some(RADIUS_M), Some("Sphere"), Some(LASTING_MS)),
                (
                    "Empower",
                    Some(OWN_RADIUS_M),
                    Some("Sphere"),
                    Some(LASTING_MS)
                ),
            ]
        );
    }

    #[test]
    fn an_action_casts_while_its_marker_is_on_and_its_key_is() {
        let list = smite_list();
        let fragment = list.fragment("smite").expect("fragment");
        assert_eq!(fragment.markers_at(MARKER_START_MS), [MARKER]);
        assert!(
            fragment.markers_at(MARKER_END_MS).is_empty(),
            "the end is out"
        );
        let markers = fragment.markers_at(MARKER_START_MS);
        let state = |inputs: &'static [&'static str]| CageState {
            tags: &[],
            markers: &markers,
            inputs,
        };
        let action = list.action("Smite").expect("action");
        assert_eq!(action.casts_in(&state(&["attack_shoot"])).len(), 1);
        assert!(action.casts_in(&state(&[])).is_empty());
        assert_eq!(
            list.cooldown_ms("ability_life_staff_smite"),
            Some(COOLDOWN_MS)
        );
        assert_eq!(list.mana_cost("lifestaff_smite"), Some(16.0));
    }

    /// The bow's aim fragment (`player_bow.adb`, build 25810808) has a `Bow` entry and a
    /// `Bow+PenetratingAim` one: a tag state with `PenetratingAim` plays the second, any other
    /// bow state the first, and a state without `Bow` none.
    #[test]
    fn the_entry_of_the_tag_state_plays() {
        const AIM: &str = "Bow_Aim_UpperBody";
        let entry = |tags: &[&str], length_ms| FragmentRow {
            name: AIM.to_owned(),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            scopes: Vec::new(),
            length_ms,
            loops: true,
            markers: Vec::new(),
            transitions: Vec::new(),
            hit: None,
            casts: Vec::new(),
            mana_pays: Vec::new(),
        };
        let mut list = smite_list();
        list.fragments = vec![entry(&["Bow"], 1), entry(&["Bow", "PenetratingAim"], 2)];
        let length = |tags: &[&str]| {
            list.fragment_for("bow_aim_upperbody", tags)
                .map(|row| row.length_ms)
        };
        assert_eq!(length(&["Bow", "LongBow"]), Some(1));
        assert_eq!(length(&["bow", "LongBow", "penetratingaim"]), Some(2));
        assert_eq!(length(&["Sword"]), None);
        assert_eq!(list.fragment(AIM).map(|row| row.length_ms), Some(1));
        assert_eq!(list.fragment_entries(AIM).count(), 2);
    }

    /// The fire staff's `Ability_Fire_Staff_Speed_Loop` (build 25810808): its animation loops
    /// from 0 s, `BlockDisabled` has no end, and its transition to `Ability_Fire_Staff_Speed_Stop`
    /// is on from 0.867 s with no end.
    #[test]
    fn a_looping_fragment_is_never_done_and_its_open_clips_stay_on() {
        const BLOCK_DISABLED: &str = "BlockDisabled";
        const STOP_START_MS: u64 = 867;
        const LONG_AFTER_MS: u64 = 60_000;
        let mut fragment = FragmentRow {
            name: "Ability_Fire_Staff_Speed_Loop".to_owned(),
            tags: Vec::new(),
            scopes: Vec::new(),
            length_ms: 0,
            loops: true,
            markers: vec![FragmentMarker {
                name: BLOCK_DISABLED.to_owned(),
                start_ms: 0,
                end_ms: None,
            }],
            transitions: vec![FragmentTransition {
                to: TransitionTo::Action("Ability_Fire_Staff_Speed_Stop".to_owned()),
                input: None,
                condition: None,
                start_ms: STOP_START_MS,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            hit: None,
            casts: Vec::new(),
            mana_pays: Vec::new(),
        };
        assert!(
            !fragment.done_at(time(LONG_AFTER_MS), 0, FragmentEnd::Reached),
            "a loop is never done"
        );
        assert_eq!(fragment.markers_at(LONG_AFTER_MS), [BLOCK_DISABLED]);
        let transition = &fragment.transitions[0];
        assert!(!transition.on_at(STOP_START_MS - 1));
        assert!(transition.on_at(STOP_START_MS));
        assert!(transition.on_at(LONG_AFTER_MS), "no end: on while it plays");
        fragment.loops = false;
        assert!(
            fragment.done_at(time(0), 0, FragmentEnd::Reached),
            "without the loop, a fragment of no length is done at once"
        );
    }

    /// The same fragment time at a record's start and end.
    const fn time(time_ms: u64) -> FragmentTime {
        FragmentTime {
            at_record_start_ms: time_ms,
            at_record_end_ms: time_ms,
        }
    }

    #[test]
    fn a_fragment_is_done_at_the_end_of_its_animation_less_its_offset() {
        const EXIT_OFFSET_MS: u32 = 100;
        let list = smite_list();
        let fragment = list.fragment("Smite").expect("fragment");
        let length = fragment.length_ms;
        let done_ms = length - u64::from(EXIT_OFFSET_MS);
        for end in [FragmentEnd::Reached, FragmentEnd::Passed] {
            assert!(!fragment.done_at(time(done_ms - 1), EXIT_OFFSET_MS, end));
            assert!(fragment.done_at(time(done_ms + 1), EXIT_OFFSET_MS, end));
            assert!(fragment.done_at(time(length), 0, end));
            assert!(!fragment.done_at(time(length - 1), 0, end));
        }
        // On the end less the offset: a hit reaction is done, an action's own fragment passes
        // it a record later.
        assert!(fragment.done_at(time(done_ms), EXIT_OFFSET_MS, FragmentEnd::Reached));
        assert!(!fragment.done_at(time(done_ms), EXIT_OFFSET_MS, FragmentEnd::Passed));
    }

    /// An action's own fragment with no offset is done once its time at the start of a record
    /// reaches its end; with an offset once its time at the end of a record passes its end
    /// less the offset; a hit reaction's once its time at the end of a record reaches its end.
    /// In 1/30 s records after the start record: the life staff's 1,230 ms heavy cast in
    /// record 37, the fire staff's 1,100 ms one in record 33, the run's `Nav_Stop` (733 ms
    /// less 0.2 s) in record 16, the ice gauntlet's heavy (1,030 ms less 0.2 s) in record 24,
    /// the great sword's sheathe (1,000 ms less 0.2 s) in record 24, the hatchet's (600 ms
    /// less 0.2 s) in record 12, the sprint's `Nav_Stop` (1,500 ms less 0.2 s) in record 39;
    /// the shake `unarmed_r0_f` (567 ms) in record 16.
    #[test]
    fn an_actions_fragment_is_done_in_the_record_after_its_time_reaches_its_end() {
        /// The client's records in a second, and a second, ms.
        const RECORDS_PER_S: u64 = 30;
        const SECOND_MS: u64 = 1_000;
        const EXIT_OFFSET_MS: u32 = 200;
        const SHAKE_MS: u64 = 567;
        const SHAKE_RECORDS: u64 = 16;
        let start_ms = |records: u64| (records * SECOND_MS + RECORDS_PER_S / 2) / RECORDS_PER_S;
        let in_record = |records: u64| FragmentTime {
            at_record_start_ms: start_ms(records),
            at_record_end_ms: start_ms(records + 1),
        };
        let list = smite_list();
        let mut fragment = list.fragment("Smite").expect("fragment").clone();
        // The life and fire staffs' heavy casts (live), retail's run stop, the ice gauntlet's
        // heavy (retail), the great sword's and the hatchet's sheathes and the sprint stop (live).
        for (length_ms, offset_ms, records) in [
            (1_230, 0, 37),
            (1_100, 0, 33),
            (733, EXIT_OFFSET_MS, 16),
            (1_030, EXIT_OFFSET_MS, 24),
            (1_000, EXIT_OFFSET_MS, 24),
            (600, EXIT_OFFSET_MS, 12),
            (1_500, EXIT_OFFSET_MS, 39),
        ] {
            fragment.length_ms = length_ms;
            let passed = FragmentEnd::Passed;
            assert!(
                !fragment.done_at(in_record(records - 1), offset_ms, passed),
                "{length_ms}"
            );
            assert!(
                fragment.done_at(in_record(records), offset_ms, passed),
                "{length_ms}"
            );
        }
        fragment.length_ms = SHAKE_MS;
        let reached = FragmentEnd::Reached;
        assert!(!fragment.done_at(in_record(SHAKE_RECORDS - 1), 0, reached));
        assert!(fragment.done_at(in_record(SHAKE_RECORDS), 0, reached));
    }

    #[test]
    fn a_table_with_numbered_clip_ends_reads_them_as_ends() {
        let text = r#"{"name":"Smite","start_ms":200,"end_ms":600}"#;
        let marker: FragmentMarker = serde_json::from_str(text).expect("marker");
        assert_eq!(marker.end_ms, Some(MARKER_END_MS));
        let open: FragmentMarker =
            serde_json::from_str(r#"{"name":"Smite","start_ms":200}"#).expect("open marker");
        assert_eq!(open.end_ms, None);
    }

    #[test]
    fn the_inputs_on_are_named_by_their_numbers() {
        let table = PlayerAbilities {
            inputs: vec!["ability1".to_owned(), "attack_shoot".to_owned()],
        };
        assert_eq!(table.inputs_on(|number| number == 1), ["attack_shoot"]);
        assert_eq!(table.input_number("attack_shoot"), Some(1));
        assert_eq!(table.input_number("no_such_input"), None);
        let text = serde_json::to_string(&table).expect("json");
        assert_eq!(
            serde_json::from_str::<PlayerAbilities>(&text).expect("back"),
            table
        );
    }

    #[test]
    #[ignore = "needs the build 25810808 content in NW_CONTENT_DIR"]
    fn a_built_fragment_that_an_empty_clip_ends_lasts_its_clip() {
        // Observed (client data): `player_blunderbuss.adb`
        // `Ability_Blunderbuss_ClawShot_Hit_Confirm` plays `blunderbuss_a1_clawshot_wait` (0.333
        // s long) and `player.adb`
        // `Ability_Rune_Sandworm_Cast` plays `heartgems_ability_sandworm_cast` (1.167 s), each
        // then an empty clip whose blend has `ExitTime -1`: the fragment ends with its clip.
        // Before `nw_formats::mannequin::AnimClip::chained_end` both lasted 0 ms, and every
        // marker and transition of them ended at 0. Retail length: Unknown (no capture tells
        // these fragments' ends apart from the ability's later states).
        const CLAW_SHOT: (&str, u64) = ("Ability_Blunderbuss_ClawShot_Hit_Confirm", 333);
        const SANDWORM: (&str, u64) = ("Ability_Rune_Sandworm_Cast", 1_167);
        let table = crate::player_cage::PlayerCage::load(&crate::layout::repo_layout())
            .expect("player grid");
        for (name, length_ms) in [CLAW_SHOT, SANDWORM] {
            let fragment = table
                .lists
                .iter()
                .find_map(|cage| cage.list.fragment(name))
                .expect(name);
            assert_eq!(fragment.length_ms, length_ms, "{name}");
            assert!(
                fragment
                    .markers
                    .iter()
                    .map(|marker| marker.end_ms)
                    .chain(fragment.transitions.iter().map(|to| to.end_ms))
                    .any(|end_ms| end_ms.is_none()),
                "{name}: a marker or transition lasts while the fragment plays: {fragment:?}"
            );
            assert!(
                !fragment.done_at(time(length_ms - 1), 0, FragmentEnd::Reached),
                "{name}"
            );
            assert!(
                fragment.done_at(time(length_ms), 0, FragmentEnd::Reached),
                "{name}"
            );
        }
    }

    #[test]
    #[ignore = "needs the build 25810808 content in NW_CONTENT_DIR"]
    fn the_built_loops_beast_form_and_dry_fire_have_their_clip_data() {
        // Observed (client data, build 25810808): the aim and loop fragments end in a looping
        // clip (`Bow_Aim_UpperBody` `bow_aim_halfdrw_idle_ub`, `Ability_VoidGauntlet_Harvest`
        // `void_gnt_harvest_loop_ub`, the fire staff's Flame Thrower loop from 0.633 s); the
        // heart rune's beast form plays `archetype_beast_combat_taunt_01` (3.3333335 s at speed 2)
        // and `_02` (2.6666667 s at speed 1.5) of the beast archetype's folder, which
        // `player_shared.chrparams` names; the musket's dry fire for `2H_Ranged+Crouch+HeavyAim`
        // (the tags `Musket_ShootersStance_Ready` sets) plays `rifle_crch_aim_idle` to an empty
        // clip at 0.8 s, sets `ForceReload` from 0.633 s and goes back to
        // `Ability_Musket_ShootersStance_Aim` from 0.667 s. Before, each was 0 ms long.
        const LOOPS: [(&str, u64); 4] = [
            ("Bow_Aim_UpperBody", 0),
            ("Ability_VoidGauntlet_Harvest", 0),
            ("Ability_Fire_Staff_FlameThrower", 633),
            ("Ability_IceMagic_Entombed_Loop", 0),
        ];
        const BEAST_FORM: [(&str, u64); 2] = [
            ("Ability_Rune_BeastMode_Activate", 1_667),
            ("Ability_Rune_BeastMode_Deactivate", 1_778),
        ];
        const DRY_FIRE: &str = "Firearm_Shoot_DryFire_UpperBody";
        const DRY_FIRE_MS: u64 = 800;
        const FORCE_RELOAD: (&str, u64) = ("ForceReload", 633);
        // The action of the list that plays `Ability_Musket_ShootersStance_Aim`.
        const BACK_TO_AIM: (&str, u64) = ("Musket_ShootersStance_Aim_SubState", 667);
        let table = crate::player_cage::PlayerCage::load(&crate::layout::repo_layout())
            .expect("player grid");
        let fragment = |name: &str| {
            table
                .lists
                .iter()
                .find_map(|cage| cage.list.fragment(name))
                .unwrap_or_else(|| panic!("{name}"))
        };
        for (name, loop_start_ms) in LOOPS {
            let row = fragment(name);
            assert!(row.loops, "{name}");
            assert_eq!(row.length_ms, loop_start_ms, "{name}");
            assert!(
                !row.done_at(time(u64::MAX / 2), 0, FragmentEnd::Reached),
                "{name}"
            );
        }
        for (name, length_ms) in BEAST_FORM {
            let row = fragment(name);
            assert!(!row.loops, "{name}");
            assert_eq!(row.length_ms, length_ms, "{name}");
        }
        let back_to_aim = |transition: &FragmentTransition| {
            transition.to == TransitionTo::Action(BACK_TO_AIM.0.to_owned())
                && transition.start_ms == BACK_TO_AIM.1
        };
        let musket = table
            .lists
            .iter()
            .map(|cage| &cage.list)
            .filter(|list| list.weapon_classes.iter().any(|class| class == "Musket"))
            .find_map(|list| {
                list.fragment_entries(DRY_FIRE)
                    .find(|row| row.transitions.iter().any(back_to_aim))
            })
            .expect(DRY_FIRE);
        assert_eq!((musket.length_ms, musket.loops), (DRY_FIRE_MS, false));
        assert!(musket.markers_at(FORCE_RELOAD.1).contains(&FORCE_RELOAD.0));
    }
}

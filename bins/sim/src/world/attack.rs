// SPDX-License-Identifier: AGPL-3.0-or-later
//! Attacks, hits and player health (M6-A spec sections 7 and 8).
//!
//! [`SimWorld::attack`] is the one attack of a player: it checks the attack (parent spec section
//! 9: range and attack rate), rolls the hit, and applies it with [`SimWorld::apply_hit`], which
//! mob attacks and hits from other sims use too. A player at 0 health is dead: it cannot move or
//! attack, every mob forgets it, its character is saved at once, and it lives again with full
//! health where it died when its client asks (M6-B spec section 8).
//!
//! Hits and deaths send messages (M6-B spec section 7): a hit made sends the attacker a 2071, a
//! hit applied on a player sends it a 3601, and a death a 4299. A mob's melee hit on a player
//! sends it a 2218; while the player holds block, the hit does no damage and the 2218 says so
//! (live-tutorial note, section 7). They wait in the world until
//! [`SimWorld::take_messages`] or the tick takes them.
//!
//! [`SimWorld::attack_input`] turns the attack bits of a client's input records into the basic
//! attacks of the weapon's stance ([`nw_content::player_attacks`]): a press during an attack's
//! combo link starts the link's step, else the stance's first; the hold picks the step's light,
//! heavy or charged attack. A melee attack sweeps its `CAGE-Damage` shapes through their windows
//! against every target ([`SimWorld::sweep`]); a projectile or a hit scan fires
//! ([`SimWorld::player_swings_due`]). A stance effect the player holds gives the stance's variant
//! ([`nw_content::player_attacks::Stance::with_effects`]).

use bevy_ecs::component::Component;
use bevy_ecs::entity::Entity;
use nw_bus::{BusId, ConnectionRef, Hit};
use nw_common::logging::PLAY_TARGET;
use std::sync::Arc;

use nw_content::character_points::ATTRIBUTE_COUNT;
use nw_content::combat::{
    AffixDamage, AttackRow, CombatData, DamageCategory, IncomingHit, LevelRow, MobGuard,
    RangedBlock, WeaponRow,
};
use nw_content::passive_abilities::Trigger;
use nw_content::player_attacks::{
    AttackHit, AttackKind, AttackMotion, BasicAttack, GritWindow, Homing, MeleeShape, Stance,
};
use nw_content::player_sequences::{PlayerSequences, StanceSequences};
use nw_content::respawn_points::{nearest_respawn_point, respawn_point};
use nw_content::status_effects::{Control, RowKey};
use nw_formats::mannequin::{CageWorld, StatusTest};
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::paperdoll::slot;
use nw_messages::{
    AdjustFxScriptsMsg, AttackKeyBits, CombatEffectMsg, DamageDealtMsg, DamageItem, DeathRecapMsg,
    FacetHeader, HIT_TAG, InputRecord, MeleeDamage, MeleeHitMsg, OnDamageMsg, ServerMessage,
    SpreadshotProcessedMsg, SpreadshotRequestMsg, facet_entity,
};
use nw_sim_core::cage_runner::{clock_ms, frame_us, hit_start_ms, record_target_lock};
use nw_sim_core::character::swim_floor;
use nw_sim_core::tracking::DODGE_BUFFER_MS;
use nw_sim_core::{
    AmongCharacters, CharacterBody, Damage, Ground, Health, LevelGround, PlayerAttack,
    TUTORIAL_START, TrackedBody, armor_rating, armor_share, mob_hit, player_hit,
    weapon_damage_scale,
};

use crate::camera::RightClick;

use super::abilities::fresh_aim;
use super::anti_cheat::Suspect;
use super::encounter::Tutorial;
use super::encounter_roots::EncounterObjects;
use super::gear::{ItemReason, unix_ns};
use super::hit_reaction::{Grit, PlayerReaction, ReactionCount};
use super::hit_shape::{
    MOB_SWING_HALF_ARC_RAD, MetVolume, PLAYER_CAPSULE, PlacedVolume, SweptShape, Wedge,
    bodies_overlap, body_frame, homing_score, nearest_volume, placed_volumes, turn,
};
use super::mob_timeline::{HitSide, limiter_chain_count, yaw_toward};
use super::passives::{EventCause, HitAim, HitMods};
use super::projectile::{Shot, ShotHit};
use super::stamina::{Dodge, Guard};
use super::{Body, MESSAGE_CHANNEL, Outgoing, Placement, Player, Position, SimWorld};
use crate::combat::{AttackOutcome, AttackRefusal, RemoteHit, RespawnRefusal};
use crate::mob_ai::GuardHit;
use crate::mobs::{
    Capsule, DEFAULT_BLOCK_STAMINA, DEFAULT_HIT_TAG, MobAttackIntent, MobReach, MoveHit,
    spawn_index,
};
use crate::objectives::Event;

/// The game event a player's kill of another player fires for the killer.
pub(super) const PLAYER_KILL_EVENT: &str = "PlayerKill";
/// How high above the sea a player still swims (Inferred: retail swam at 0.0 to 1.55 m above the
/// tutorial's sea and walked onto the beach at 3.5 m).
const SWIM_HEIGHT_M: f32 = 1.6;
/// How far from its death place an open-world player may come back at a public respawn point (a
/// shrine, a settlement or outpost, a permanent camp, a war camp), across the ground. Observed
/// (probe `respawnstore` of the tools repository, 2026-11-28): 108 retail requests (1938) of 137
/// ledgers that named a capital of the open world moved the player 1.2 to 1,420.8 m from its
/// death place (the farthest: `NH-MSQ-3` 579.012 s, the eighth-nearest shrine; `MSQ20-lv65`
/// 856.202 s, 1,218.0 m), so retail offers more than the nearest point. The one longer move,
/// 6,802.8 m (`soultrialhealervg` 411.772 s), left a soul trial for the open world. Inferred: a
/// margin over the farthest; a point farther away is a client that names a point it was not
/// offered, and it comes back at the known point nearest its death.
const RESPAWN_REACH_M: f32 = 2_000.0;

/// The slots whose items rate a player's armor (`ArmorItemDefinitions`, and the shield's
/// armor columns of `WeaponItemDefinitions`): the shield in the off hand rates in the hand
/// and on the back alike (Inferred: no column turns its armor off when it is sheathed).
const ARMOR_SLOTS: [u32; 6] = [
    slot::HEAD,
    slot::CHEST,
    slot::HANDS,
    slot::LEGS,
    slot::FEET,
    slot::OFF_HAND_OPTION_1,
];

/// The armor rating of a mob of level row `level` against a hit of `category`.
fn mob_armor(level: &LevelRow, category: DamageCategory) -> f64 {
    if category == DamageCategory::Elemental {
        level.elemental_armor_rating
    } else {
        level.physical_armor_rating
    }
}

/// The share of a hit that armor taking off `share` takes off once the armor is `scale` times
/// as much (a rend effect: `PhysicalArmor` -0.1 is 0.9): `armor / (armor + k)` with the armor
/// scaled, from the share alone. A hit of the `True` category takes no armor.
fn rent_share(share: f64, scale: f64, category: DamageCategory) -> f64 {
    if category == DamageCategory::True || share <= 0.0 {
        return 0.0;
    }
    if share >= 1.0 {
        return share;
    }
    let armor = share / (1.0 - share) * scale;
    armor / (armor + 1.0)
}

/// The visual script of a heal: crc32 of `potionheal` (retail 608 after the potion).
const HEAL_SCRIPT: u32 = 0xf7e1_e0d6;
/// Microseconds per millisecond.
const US_PER_MS: u64 = 1000;
/// When a mount food takes effect after its quick slot press (its `MannequinTag` `MountItem` is
/// no use of a weapon stance). Observed: retail's press record of
/// `9401_tutorialfood-Hungry-as-a-horse` at 67.12 s, the emptied quick slot and the done quest
/// step at 67.81 s.
pub(super) const MOUNT_FOOD_USE_MS: u64 = 690;
/// A blocked hit that breaks the guard takes half its health (newchar-retail 422387: 17.025 of
/// the same attack's 34.05 unblocked).
const BROKEN_GUARD_DAMAGE_DIVISOR: u32 = 2;
/// The `BlockStability` of a mob's guard in the blocked hit's stamina (`AttackRow::block_stamina`):
/// none: its guard takes its own share of the hit's block stamina
/// ([`nw_content::combat::MOB_GUARD_STAMINA_SHARE`]; Observed: the share was the same for
/// guards whose main hands have a `BlockStability` of 15, such as `Undead_Navigator_Pistol`,
/// `1hSwordT1Damned` and `Lost_Knight_Axe`).
const NO_BLOCK_STABILITY: f64 = 0.0;
/// How far from a player's body the mobs whose capsules stop it are looked for, m (Inferred: an
/// input message moves the body by at most eight records, under 2 m at a sprint, and the widest
/// mob capsules are a few metres; our choice with room to spare).
const CHARACTER_SEARCH_M: f32 = 10.0;
// The search reads the mobs' place grid, which gives every mob within its reach.
const _: () = assert!(CHARACTER_SEARCH_M <= crate::mobs::NEAR_REACH_M);

/// A basic attack a player's client plays: when it started and its dodge cancel windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlayingAttack {
    started_ms: u64,
    length_ms: u64,
    /// [`BasicAttack::dodge_cancel_ms`].
    dodge_cancel_ms: Option<Vec<[u64; 2]>>,
    /// [`BasicAttack::block_disabled_ms`].
    block_disabled_ms: Vec<[u64; 2]>,
    /// [`BasicAttack::grit`].
    grit: Vec<GritWindow>,
}

impl PlayingAttack {
    /// The attack `attack` started at `started_ms`.
    pub(super) fn of(attack: &BasicAttack, started_ms: u64) -> Self {
        Self {
            started_ms,
            length_ms: attack.length_ms,
            dodge_cancel_ms: attack.dodge_cancel_ms.clone(),
            block_disabled_ms: attack.block_disabled_ms.clone(),
            grit: attack.grit.clone(),
        }
    }

    /// Whether its grit is on at `now_ms` ([`BasicAttack::grit`], its conditions read at its
    /// start).
    pub(super) fn grit_on(&self, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.started_ms);
        self.grit.iter().any(|grit| grit.on(elapsed))
    }

    /// Whether the attack holds the block down at `now_ms` (`BlockDisabled`).
    pub(super) fn block_disabled(&self, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.started_ms);
        self.block_disabled_ms
            .iter()
            .any(|[from, until]| (*from..*until).contains(&elapsed))
    }

    /// Whether a dodge may start at `now_ms` (`IfCanDodge`): after the attack, or in one of its
    /// cancel windows, or always for an attack without them.
    pub(super) fn dodge_free(&self, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.started_ms);
        elapsed >= self.length_ms
            || self.dodge_cancel_ms.as_ref().is_none_or(|windows| {
                windows
                    .iter()
                    .any(|[from, until]| (*from..*until).contains(&elapsed))
            })
    }
}

/// A player's health and attack times.
#[derive(Component, Debug, Clone, Copy)]
pub(super) struct Vitals {
    pub(super) health: Health,
    pub(super) dead_since_ms: Option<u64>,
    /// Spawn protection: `false` until the player's client is in the world. A fresh login starts
    /// `false`; the first movement the client sends ([`SimWorld::move_to`]) sets it `true`. While
    /// it is `false`, mobs cannot hit the player ([`SimWorld::mob_hits`]), so an idle character
    /// waiting at the loading screen is not killed before it spawns. A handed-off player keeps
    /// `true`.
    pub(super) spawned: bool,
    last_attack_ms: Option<u64>,
    /// The attack key as the server reads it.
    keys: AttackKeys,
    /// The counter (`u16` after the mask) of the newest input record read.
    input_counter: Option<u16>,
    /// The mob the player locked on in its newest input.
    lock_target: Option<u64>,
    /// The newest input record holds the compiled target lock ([`record_target_lock`]): the
    /// player's primary shots fire their target-lock clips ([`PrimaryShotFacts`]).
    target_locked: bool,
    /// The input record (the request's frame) of the player's last primary spread shot (not an
    /// Azoth Shrapnel Blast's) since its newest ability strike; `None` after one: the next primary
    /// shot is the ability's follow-up ([`SimWorld::start_ability_strike`]).
    last_shot_frame: Option<u16>,
    /// The player's Azoth Shrapnel Blast whose fragment started
    /// ([`SimWorld::start_ability_strike`]), while it was not cut and did not fire: the player's
    /// next spread shot is the blast's, the shot of the clip its strike picked.
    shrapnel_blast: Option<ShrapnelBlast>,
    /// The player holds the block key in the newest input record ([`InputRecord::block_held`]).
    pub(super) block_key: bool,
    /// A blocked hit took the last stamina: the block stays down until the key is let go.
    guard_broken: bool,
    /// The player held the dodge key in the newest input record.
    dodge_held: bool,
    /// When the dodge press that waits for a cancel window of the playing attack or reaction
    /// was pressed: it waits while the key stays held, and up to [`DODGE_BUFFER_MS`] after the
    /// press once the key is let go.
    dodge_waiting: Option<u64>,
    /// The quick slot key (0 to 3) the player pressed in the newest input record.
    quick_slot_held: Option<usize>,
    /// The invulnerability of its dodge roll, from and until: mob hits miss.
    invulnerable_ms: Option<(u64, u64)>,
    /// It went down to death's door then ([`nw_content::deaths_door`]): at 0 health, not dead
    /// yet.
    pub(super) deaths_door_since_ms: Option<u64>,
    /// How long its last death's door lasted, for its dead block.
    pub(super) deaths_door_ms: Option<u64>,
    /// The hit reaction that holds it ([`super::hit_reaction`]).
    pub(super) reaction: Option<PlayerReaction>,
    /// Its grit ([`super::hit_reaction::Grit`]).
    pub(super) grit: Grit,
    /// Its reaction count: the `StunBreakoutIncrement` of the hits that shook it since its last
    /// dodge ([`super::hit_reaction::ReactionCount`]).
    pub(super) reaction_count: ReactionCount,
}

impl Vitals {
    /// Whether the player's block is up: it holds the key (its newest input) and its guard did
    /// not break since it pressed it.
    pub(super) const fn blocking(&self) -> bool {
        self.block_key && !self.guard_broken
    }

    /// The entity the player locks on or homes to in its newest input.
    pub(super) const fn lock_target(&self) -> Option<u64> {
        self.lock_target
    }

    /// Stores the lock from the newest input record. `None` clears it: retail omits row 3 when
    /// the player is not locked on.
    pub(super) const fn set_lock_target(&mut self, target: Option<u64>) {
        self.lock_target = target;
    }

    pub(super) const fn new(health: Health, spawned: bool) -> Self {
        Self {
            health,
            dead_since_ms: None,
            spawned,
            last_attack_ms: None,
            keys: AttackKeys::NONE,
            input_counter: None,
            lock_target: None,
            target_locked: false,
            last_shot_frame: None,
            shrapnel_blast: None,
            block_key: false,
            guard_broken: false,
            dodge_held: false,
            dodge_waiting: None,
            quick_slot_held: None,
            invulnerable_ms: None,
            deaths_door_since_ms: None,
            deaths_door_ms: None,
            reaction: None,
            grit: Grit::FULL,
            reaction_count: ReactionCount::NONE,
        }
    }

    /// A hit reaction cleared its inputs (`ClearInput`): the attack key's charge, its combo and
    /// its buffered step are dropped, a waiting dodge too; whether the key is down stays, so a key
    /// held through the reaction is no new press after it.
    pub(super) const fn drop_attack_keys(&mut self) {
        self.keys = AttackKeys {
            down: self.keys.down,
            block_down: self.keys.block_down,
            aim_down: self.keys.aim_down,
            ..AttackKeys::NONE
        };
        self.dodge_waiting = None;
    }

    /// It is down at death's door.
    pub(super) const fn downed(&self) -> bool {
        self.deaths_door_since_ms.is_some()
    }

    /// Its death's door ends in death at `now_ms`, after `door_ms` there.
    pub(super) const fn close_deaths_door(&mut self, door_ms: u64, now_ms: u64) {
        self.deaths_door_since_ms = None;
        self.deaths_door_ms = Some(door_ms);
        self.dead_since_ms = Some(now_ms);
    }
}

/// A combo step whose charge runs ([`nw_content::player_attacks::Schedule`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Charge {
    /// The step: 0 for the stance's own.
    step: usize,
    /// The counter of the last record read since the press (at first the press record's).
    counter: u16,
    /// The frame time of the records since the press, in [`record_share`] units.
    since_press: u64,
    /// How long after the press the step's charge starts: 0, or until the instant clip after a
    /// buffered press.
    from_ms: u64,
    /// The record its step starts in: the press record, or the record after a buffered link's
    /// instant clip ([`next_charge`]).
    starts_in: u16,
    /// The key held to the charge started the charged attack; the release starts nothing more.
    charged: bool,
    /// The client named this charge in its input (row 1) and the server answers it with its
    /// charged attack at once ([`AttackKeys::name_charge`]): that attack starts in the next
    /// record.
    named: bool,
}

impl Charge {
    /// The charge of a press in the record `counter`, whose step starts in that record.
    const fn pressed(step: usize, counter: u16) -> Self {
        Self {
            step,
            counter,
            since_press: 0,
            from_ms: 0,
            starts_in: counter,
            charged: false,
            named: false,
        }
    }

    /// The charge after the record `counter` of frame time `share` ([`record_share`]): each
    /// record since the last one read counts that frame time.
    fn after_record(self, counter: u16, share: u32) -> Self {
        let records = u64::from(counter.wrapping_sub(self.counter));
        Self {
            counter,
            since_press: self
                .since_press
                .saturating_add(records.saturating_mul(u64::from(share))),
            ..self
        }
    }

    /// How long ago the press was, ms ([`share_ms`]).
    fn since_press_ms(self) -> u64 {
        share_ms(self.since_press)
    }
}

/// The last basic attack of a player: its step, kind, start and the input record it started
/// in. Its combo links count from that record ([`next_charge`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ComboState {
    step: usize,
    kind: AttackKind,
    started_ms: u64,
    record: u16,
}

/// A buffered step whose press was let go before its start ([`AttackKeys::queued_due`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QueuedStep {
    attack: KeyAttack,
    /// The input record it is due in.
    due: u16,
    /// It continues the combo.
    continues_combo: bool,
}

/// One attack the attack key starts: its combo step and kind, its start, and the press it came
/// from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyAttack {
    /// The combo step: 0 for the stance's own.
    pub step: usize,
    /// Light, heavy or charged.
    pub kind: AttackKind,
    /// When it starts.
    pub started_ms: u64,
    /// When its attack key was pressed.
    pub pressed_ms: u64,
}

/// Whether the charge of a combo step plays after a record ([`AttackKeys::charge_play`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargePlay {
    /// None plays.
    None,
    /// A melee stance's charge of combo step `step` (0 for the stance's own) has played
    /// `played_ms`: the key is down and its attack has not started.
    Plays {
        /// How long it has played, ms.
        played_ms: u64,
        /// Its combo step.
        step: usize,
    },
    /// The key was let go and its buffered attack waits for its start: what played goes on.
    Waits,
}

/// One player's attack key as the server reads it: the combo step whose charge waits for the
/// key's release, and the last basic attack, for the press that continues its combo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttackKeys {
    /// Whether a charge plays after the last record read ([`AttackKeys::read`]).
    charge_play: ChargePlay,
    charge: Option<Charge>,
    combo: Option<ComboState>,
    /// A buffered step whose press was let go before its start: it starts in its due record, or
    /// at the key's next release when a new press holds the key down then
    /// ([`AttackKeys::queued_due`]).
    queued: Option<QueuedStep>,
    /// The attack key is down: pressed or held since its last release.
    down: bool,
    /// The last record held the block key ([`InputRecord::block_held`]).
    block_down: bool,
    /// The last record held the aim key ([`InputRecord::aim_held`]).
    aim_down: bool,
    /// The key went down while the last attack played, before that attack's combo links, and is
    /// still down: it presses again when the link's instant clip comes ([`AttackKeys::record`]).
    early: bool,
    /// The next record read names a charge the server answers at once ([`Self::name_charge`]).
    named_charge: bool,
}

impl AttackKeys {
    /// No press read yet.
    pub const NONE: Self = Self {
        charge_play: ChargePlay::None,
        charge: None,
        combo: None,
        queued: None,
        down: false,
        block_down: false,
        aim_down: false,
        early: false,
        named_charge: false,
    };

    /// The next record read names, in its input row 1, a charge whose retail follow-up is its
    /// charged attack at once ([`nw_content::player_sequences::FollowUp`], not at the release):
    /// the charge that plays then starts that charged attack in the record after it. Observed
    /// (retail follow-ups: the great sword's client `1659` answered by `3995` 773 times, `3047` by
    /// `3492` 461 times, `4120` by `57` 194 times, 0 to 132 ms after it with no key; live
    /// 2026-12-03 17:19:27 UTC: the client named `1659` in record 1985, the server's own state
    /// sent `3995` one record later, the client took it over (`REPL` at 17:19:27.442) and lunged
    /// 1.6 m while the server body, whose keys waited the charge's hold, stood still).
    pub const fn name_charge(&mut self) {
        self.named_charge = true;
    }

    /// Whether `record` presses the attack key ([`nw_messages::AttackKeyBits::goes_down`]).
    pub fn pressed_in(&self, record: &InputRecord) -> bool {
        record.attack_key().goes_down(self.down)
    }

    /// Reads `record` at `record_ms`, of frame time `share` ([`record_share`]), as the sim does
    /// for a player whose key fires as `fire` says, with `stance`: a key that fires seen shots
    /// ([`KeyFire::SeenShots`]) starts no attack, and only its state is noted; else
    /// [`AttackKeys::record`].
    pub fn read(
        &mut self,
        fire: KeyFire,
        stance: Option<&Stance>,
        record: &InputRecord,
        (record_ms, share): (u64, u32),
        continues_combo: bool,
    ) -> Option<KeyAttack> {
        if fire == KeyFire::SeenShots {
            self.note_down(record);
            self.charge_play = ChargePlay::None;
            return None;
        }
        let attack = self.record(stance, record, (record_ms, share), continues_combo);
        // A melee stance's charge is a full-body action; a stance that aims draws with the
        // same key, and a magic weapon attacks on the upper body (Inferred from the client's
        // `UseUpperBodyAttacks`: the stances whose basic attack is no melee swing).
        let holds = stance.is_some_and(|stance| {
            SimWorld::swings(stance) && !(stance.aimed.is_some() && record.aim_held())
        });
        self.charge_play = match (self.charge, self.queued) {
            (Some(charge), _)
                if holds && !charge.charged && charge.since_press_ms() >= charge.from_ms =>
            {
                ChargePlay::Plays {
                    played_ms: charge.since_press_ms() - charge.from_ms,
                    step: charge.step,
                }
            }
            (None, Some(_)) => ChargePlay::Waits,
            _ => ChargePlay::None,
        };
        attack
    }

    /// Whether the charge of a combo step plays after the last record read: the body's keys
    /// hold while it does ([`TrackedBody::start_charge`]).
    pub const fn charge_play(&self) -> ChargePlay {
        self.charge_play
    }

    /// Notes the key's state after `record` ([`nw_messages::AttackKeyBits::down_after`]).
    fn note_down(&mut self, record: &InputRecord) {
        self.down = record.attack_key().down_after(self.down);
        self.block_down = record.block_held();
        self.aim_down = record.aim_held();
        self.early &= self.down;
    }

    /// Whether `record` presses the key of `right_click`: it holds the key, and the record before
    /// it did not.
    fn right_click_pressed_in(&self, record: &InputRecord, right_click: RightClick) -> bool {
        let was_down = match right_click {
            RightClick::Blocks => self.block_down,
            RightClick::Aims => self.aim_down,
        };
        right_click.held(record) && !was_down
    }

    /// The buffered step that starts in `record` at `record_ms`: at its start when the key is
    /// up, else at the release of the press that holds it down (Observed, retail newchar
    /// 2026-09-18, the tutorial sword: the second step buffered by the press of record 2156 was
    /// due in record 2163, where a new press (2162) held the key; the client named its charge
    /// start `5051` in 2163 and the server started its light `484` at the release in 2165; the
    /// third step's link counted from that light). `None` while it waits.
    ///
    /// It is due by the record count, not by the time the records come in. Observed (VM
    /// 2026-12-10 12:47:34, hatchet lights, the records came 10 to 40 ms late): the client and
    /// the runner started `Attack_Primary_C3` in record 5962; ours waited for the arrival time,
    /// the press of record 5963 then held the step to its release in 5966, and the press of 5968
    /// (200 ms into the third step, inside its 167 to 400 ms link) read as 67 ms in and started
    /// nothing. A step is due [`records_in`] its link's instant clip plus one record after the
    /// last attack's record: 10 records for 300 ms, 13 for 400, 15 for 467 (client traces), 14
    /// for 433, 17 for 533, 22 for 700, 24 for 767 and 28 for 900 (retail own ledgers).
    fn queued_due(&mut self, record: &InputRecord, record_ms: u64) -> Option<KeyAttack> {
        let queued = self.queued?;
        let counter = record.u16_after_mask;
        if counter != queued.due && !counter_is_newer(counter, queued.due) {
            return None;
        }
        let held = record.attack_held() || record.attack_pressed();
        if held && !record.attack_released() {
            return None;
        }
        self.queued = None;
        let attack = KeyAttack {
            started_ms: record_ms,
            ..queued.attack
        };
        if queued.continues_combo {
            self.combo = Some(ComboState {
                step: attack.step,
                kind: attack.kind,
                started_ms: attack.started_ms,
                record: counter,
            });
        }
        Some(attack)
    }

    /// The player's action lists started the basic attack `kind` of combo step `step` in input
    /// record `record` (read at `record_ms`), from `started_ms` on ([`RunnerAttack`]): the keys go
    /// on from that attack as from one they started. Its links count from that record, no
    /// buffered step waits, no charge plays, and a key held to a charged attack starts nothing
    /// at its release ([`AttackKeys::record`]). Gives when the key of the charge it ends was
    /// pressed: `started_ms` when no charge played.
    fn runner_started(
        &mut self,
        (step, kind): (usize, AttackKind),
        (record, record_ms): (u16, u64),
        started_ms: u64,
    ) -> u64 {
        let pressed_ms = self.charge.map_or(started_ms, |charge| {
            record_ms.saturating_sub(charge.since_press_ms())
        });
        self.combo = Some(ComboState {
            step,
            kind,
            started_ms,
            record,
        });
        self.queued = None;
        self.early = false;
        self.charge = (kind == AttackKind::Charged && self.down).then(|| Charge {
            charged: true,
            ..self.charge.unwrap_or(Charge::pressed(step, record))
        });
        self.charge_play = ChargePlay::None;
        pressed_ms
    }

    /// Reads `record` at `record_ms`, of frame time `share` ([`record_share`]), with `stance`,
    /// the stance of the weapon the attack key uses (`None`: no attack): a press starts its
    /// step's charge ([`next_charge`]), a release picks the light or heavy attack by the hold, a
    /// hold to the charge starts the charged attack ([`Stance::released`]); the hold is the frame
    /// time of the records since the press. A buffered light whose press was let go waits for
    /// the record of its start ([`AttackKeys::queued_due`]); a stance that aims, aimed in
    /// `record`, draws and shoots ([`AttackKeys::aimed_record`]). Gives the attack it starts;
    /// that attack continues the combo when `continues_combo` (the first attack of an input
    /// message: the others of it cannot hit).
    pub fn record(
        &mut self,
        stance: Option<&Stance>,
        record: &InputRecord,
        (record_ms, share): (u64, u32),
        continues_combo: bool,
    ) -> Option<KeyAttack> {
        let pressed = self.pressed_in(record);
        self.note_down(record);
        let counter = record.u16_after_mask;
        let Some(stance) = stance else {
            if record.attack_released() {
                self.charge = None;
            }
            self.queued = None;
            return None;
        };
        if stance.aimed.is_some() && record.aim_held() {
            return self.aimed_record(pressed, record, (record_ms, share), continues_combo);
        }
        if self.queued.is_some() {
            // A press while a buffered step waits for its start joins that step.
            return self.queued_due(record, record_ms);
        }
        // A key held down since its charged attack started presses again in that attack's
        // first combo link: the next step charges as a buffered press's would, and its own hold
        // starts its charged attack (Observed, held key study 2026-11-29, retail own slayer
        // states: a great sword held 6.1 s from `mb-brigands` 67.809 s started the charges and
        // charged attacks 4120, 57, 1659, 3995, 3047, 3492 and again 4120, 57, 1659, 3995, each
        // charge at its charged attack's link start plus the buffered step's delay, 1416 ms
        // after the press for 683 + 700 + 33, each charged attack 633 ms after its charge; a
        // charge the client names starts it in the next record, [`AttackKeys::name_charge`]).
        let held_past_charged = self.charge.is_some_and(|charge| charge.charged)
            && self
                .combo
                .is_some_and(|combo| combo.kind == AttackKind::Charged);
        // A key that went down before the links of the attack that plays, and stays down,
        // presses again in the same way (Observed, attack motion study 2026-12-01, retail
        // `12a_msq_13_stormbeach` own slayer states, a great sword: a tap started the light
        // `4510` at 85.974 s; the key went down again 215 ms later, before the light's first
        // link at 433 ms, and stayed down for 2.67 s; the charge `1659` came 749 ms after the
        // light, at its link's instant clip of 700 ms, then the charged attacks `3995` and
        // `3492` with the charge `3047` between them, each as in the hold above. A key let go
        // before the link starts nothing ([`next_charge`]), and so does one let go in the record
        // of the instant clip: the early key presses again one record after it, as a buffered
        // step starts ([`BUFFERED_STEP_DELAY_MS`]; retail newchar 2026-09-18, the great sword
        // taps from 224.62 s: no attack came at a tap let go 718 ms after the light).
        // A key held through the attack its press started (its light let go by the hold input's
        // gap, [`lets_go`]) presses again in the same way (Observed, live 2026-12-03 17:19:26 UTC,
        // client trace of a great sword, records 1962 to 1986: the press started the charge
        // `4120` and the light `4510` in the next record, where the hold input was off; it was
        // on again from record 1965, and the client itself played the charge `1659` at the
        // light's link instant clip plus one record, 1985, and named it in that record).
        let held_through =
            self.charge.is_none() && self.combo.is_some() && record.attack_key().held_now();
        let held_on = !pressed && self.down && (held_past_charged || self.early || held_through);
        let link_record = if self.early {
            counter.wrapping_sub(BUFFERED_STEP_DELAY_RECORDS)
        } else {
            counter
        };
        // The held key presses again only once the link's instant clip has come (a charge with
        // no buffered start): a release before it ends the hold with the charged attack alone
        // (Observed, retail sequence mining 2026-11-17, own war hammer charged attacks `587`:
        // every key let go 450 to 966 ms after the charged start was followed by no attack; a
        // key still held at the link's instant clip (1000 ms) started the next charge `5055` at
        // 998 to 1052 ms, and its release then started the light `4603`. Live 2026-11-30: a
        // release 270 ms after a war hammer's charged start queued that light and it hit 1 s
        // after the charged hit with no second press).
        let named = std::mem::take(&mut self.named_charge);
        let next = if pressed {
            next_charge(stance, self.combo, counter, counter)
        } else if held_on {
            next_charge(stance, self.combo, counter, link_record).filter(|next| next.from_ms == 0)
        } else {
            None
        };
        // A charge the client names starts in its record, as the client started it, when the
        // keys started none: the link's step inside a link, else the first. Observed (live
        // 2026-12-03 18:48:26 UTC, a great sword, record 8436): a press during the second step
        // before its links, which the keys refused; the client named the charge `55`, the own
        // state answered with the first step's charged attack `57` and the client played it, while
        // the keys started the light `Attack_Primary_C1` 9 records later: heavy on screen, a
        // light's hit and lunge on the server.
        let next = next.or_else(|| {
            (named && self.charge.is_none_or(|charge| charge.charged)).then(|| {
                next_charge(stance, self.combo, counter, counter).map_or(
                    Charge::pressed(0, counter),
                    |charge| Charge {
                        from_ms: 0,
                        starts_in: counter,
                        ..charge
                    },
                )
            })
        });
        // The early key waits only while the attack it came in plays.
        let playing = self.combo.is_some_and(|last| {
            stance
                .schedule(last.step)
                .and_then(|schedule| schedule.attack(last.kind))
                .is_some_and(|attack| {
                    records_ms(counter.wrapping_sub(last.record)) < attack.length_ms
                })
        });
        self.early = self.down
            && playing
            && match (pressed, next) {
                (true, None) => true,
                (_, Some(_)) => false,
                (false, None) => self.early,
            };
        self.charge = match next {
            Some(next) => Some(next),
            None if pressed => None,
            None => self
                .charge
                .map(|charge| charge.after_record(counter, share)),
        };
        if named {
            self.charge = self.charge.map(|charge| Charge {
                named: !charge.charged,
                ..charge
            });
        }
        let charge = self.charge?;
        let Some(schedule) = stance.schedule(charge.step) else {
            self.charge = None;
            return None;
        };
        // The hold counts from the step's start, in the frame time of the records since the
        // press.
        let since_press_ms = charge.since_press_ms();
        let held_ms = since_press_ms.saturating_sub(charge.from_ms);
        let pressed_ms = record_ms.saturating_sub(since_press_ms);
        // A buffered step starts after the press, maybe after this record.
        let step_ms = pressed_ms.saturating_add(charge.from_ms);
        let in_light = schedule
            .released(held_ms)
            .is_some_and(|(kind, _)| kind == AttackKind::Light);
        let (kind, after_ms) = if lets_go(stance.light_when_not_held, record.attack_key(), in_light)
        {
            self.charge = None;
            if charge.charged {
                return None;
            }
            schedule.released(held_ms)?
        } else if let Some(charged_at_ms) = schedule.charged_at_ms
            && !charge.charged
            && since_press_ms >= charge.from_ms
            && (held_ms >= charged_at_ms || (charge.named && held_ms > 0))
            && schedule.charged.is_some()
        {
            // The charged attack starts while the key is held (retail newchar capture: the
            // greatsword's 2071 came 998 and 1110 ms after the press, before the releases at
            // 1181 and 1633 ms), or in the record after a charge the client named
            // ([`AttackKeys::name_charge`]).
            self.charge = Some(Charge {
                charged: true,
                ..charge
            });
            let after_ms = if charge.named { held_ms } else { charged_at_ms };
            (AttackKind::Charged, after_ms)
        } else {
            return None;
        };
        let started_ms = step_ms.saturating_add(after_ms);
        let attack = KeyAttack {
            step: charge.step,
            kind,
            started_ms,
            pressed_ms,
        };
        let due = charge.starts_in.wrapping_add(records_in(after_ms));
        if kind == AttackKind::Light && counter_is_newer(due, counter) {
            self.queued = Some(QueuedStep {
                attack,
                due,
                continues_combo,
            });
            return self.queued_due(record, record_ms);
        }
        if continues_combo {
            self.combo = Some(ComboState {
                step: charge.step,
                kind,
                started_ms,
                record: counter,
            });
        }
        Some(attack)
    }

    /// Reads `record` at `record_ms` for a stance that aims, aimed in it, whose shots the
    /// player sequence table does not have (a bow and a gun fire the shots their slayer state
    /// shows: [`SimWorld::attack_input`]): a press (`pressed`, [`AttackKeys::pressed_in`])
    /// draws, and the release shoots the aimed shot at once, or when [`AIMED_SHOT_GAP_MS`] after
    /// the last shot ends; holding the key shoots nothing.
    ///
    /// Observed (4,885 retail bow shots of 42 ledgers, 2026-11-17): the arrow spawned a median
    /// 77 ms after the key's release (p10 27, p90 152 ms), a tap of 50 ms fired too, and no
    /// arrow came on a hold without a release. Live 2026-11-17: the hold's charged attack shot
    /// 0.23 s after the press with the aim then, and its 1.8 s `Bow_Gunbutt` held off the next
    /// presses, so the arrows the client showed at its releases did not exist or missed. The
    /// drawn shot of a long hold (retail: 125 m/s after 700 ms, its own damage row) is not built:
    /// the aim's charged shot reads as its plain one here (Unknown: its damage).
    fn aimed_record(
        &mut self,
        pressed: bool,
        record: &InputRecord,
        (record_ms, share): (u64, u32),
        continues_combo: bool,
    ) -> Option<KeyAttack> {
        let counter = record.u16_after_mask;
        self.charge = if pressed {
            Some(Charge::pressed(0, counter))
        } else {
            self.charge
                .map(|charge| charge.after_record(counter, share))
        };
        self.queued = None;
        if !record.attack_released() {
            return None;
        }
        let since_press_ms = self.charge.take()?.since_press_ms();
        let ready_ms = self
            .combo
            .map_or(0, |last| last.started_ms.saturating_add(AIMED_SHOT_GAP_MS));
        let attack = KeyAttack {
            step: 0,
            kind: AttackKind::Light,
            started_ms: record_ms.max(ready_ms),
            pressed_ms: record_ms.saturating_sub(since_press_ms),
        };
        if continues_combo {
            self.combo = Some(ComboState {
                step: attack.step,
                kind: attack.kind,
                started_ms: attack.started_ms,
                record: counter,
            });
        }
        Some(attack)
    }
}

/// How the attack key of a player starts its attacks, by the weapon in its hand
/// ([`SimWorld::attack_input`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFire {
    /// The basic attacks of a melee stance start where the player's action lists start them
    /// ([`RunnerAttack`]); the keys read along ([`AttackKeys::record`]), and start a shooting
    /// stance's attacks and a stance's aimed shot ([`AttackKeys::aimed_record`]).
    Attacks,
    /// A spread-shot weapon fires through its own request ([`SimWorld::spreadshot`]): the key
    /// starts no attack and the hand keeps the weapon. Only the client's own weapon keys change
    /// the hand (live 2026-12-12: a swing guessed from a late shot request took the back-bar
    /// sword in hand while the client held the blunderbuss).
    SpreadShot,
    /// A bow or a gun ([`StanceSequences::shoots`]), or a magic weapon ([`KeyFire::casts_only`]),
    /// fires the shots its script runner fires ([`super::abilities::AbilityRun::take_shots`]):
    /// the key starts no attack of its own. A staff's cast is its spell's, which the runner casts.
    /// A magic weapon also lands the melee swings its runner plays
    /// ([`super::abilities::AbilityRun::take_swings`]): the void blade's light and heavy attacks.
    SeenShots,
}

impl KeyFire {
    /// How the key fires with `held` in the hand (`None`: no weapon), by `data`.
    pub fn of(data: &CombatData, held: Option<&WeaponRow>) -> Self {
        match held {
            Some(weapon) if weapon.spread_shot => Self::SpreadShot,
            Some(weapon)
                if data
                    .player_sequences()
                    .stance(weapon.stance)
                    .is_some_and(StanceSequences::shoots)
                    || data.stance(weapon.stance).is_some_and(Self::casts_only) =>
            {
                Self::SeenShots
            }
            _ => Self::Attacks,
        }
    }

    /// Whether `stance` is a magic weapon's: it has a basic attack, none of them is a melee hit
    /// ([`SimWorld::swings`]), and it has no aimed shot (a bow or a gun aims: [`Stance::aimed`]).
    /// The fire staff, the life staff, the ice gauntlet and the void gauntlet. Their keys took their own light or heavy from the press and release times while
    /// the runner and the client played another (Observed, VM 2026-12-10, ice gauntlet: the
    /// keys made a light at the release of record 8238 and the server cast `IceMagic_Primary` at
    /// 12:48:50.298, while the runner and the client played `Ability_IceMagic_Heavy` from record
    /// 8226).
    fn casts_only(stance: &Stance) -> bool {
        stance.aimed.is_none()
            && [AttackKind::Light, AttackKind::Heavy, AttackKind::Charged]
                .into_iter()
                .any(|kind| stance.attack(kind).is_some())
            && !SimWorld::swings(stance)
    }
}

/// A basic attack of the stance that the player's action lists started: the full-body layer of
/// the script runner plays the attack's fragment ([`Stance::attack_of_fragment`]) from the input
/// record it started in. For a melee stance whose key starts its attacks ([`KeyFire::Attacks`])
/// the attack, its swing and its lunge start in that record, as the client's own does.
///
/// Observed (live 2026-12-11 21:34:20.69 UTC, a sword's held charge, client trace
/// `ownaction-body-20261211b` and the sim's `runner layers` lines): the client (own layers
/// `9:61362:593`) and the runner (plays `(0, 9, Some(593), "Attack_Heavy_Charged")`) started the
/// charged attack in record 61362; the attack keys' own timer started it in record 61368. The
/// lunge came six records late, the client's 2.27 m lunge passed the 1 m full correction and
/// snapped back. Over the play the keys' charged attacks came 2 records after the runner's in 25
/// of 33 starts and up to 6 in held chains; the client's came in the runner's record in 37 of 38
/// (`local-data/scratch-work/attack-start-lag-20261211`).
///
/// Each record is its own: every start of one message makes its own attack in its own record,
/// and the second of them is too fast ([`AttackRefusal::TooFast`]).
#[derive(Debug, Clone, Copy, PartialEq)]
struct RunnerAttack {
    /// The input record it started in.
    record: u16,
    /// The frame time of `record`, s: its fragment counts that whole frame ([`hit_start_ms`]).
    frame_s: f32,
    /// Its combo step.
    step: usize,
    /// Its kind.
    kind: AttackKind,
}

impl RunnerAttack {
    /// The basic attack of `stance` whose fragment the full-body layer started in `start`;
    /// `None` for a fragment of no basic attack.
    fn of(start: &super::slayer::BodyStart, stance: &Stance, lead: u16) -> Option<Self> {
        let (step, kind) = stance.attack_of_fragment(&start.play.fragment)?;
        Some(Self {
            record: start.counter.wrapping_sub(lead),
            frame_s: start.frame_s,
            step,
            kind,
        })
    }
}

/// The kind of a shot that the script runner fired for a key that fires seen shots
/// ([`KeyFire::SeenShots`]): the swing's kind marks an attack key's attack, whose first hit keeps
/// the attack interval ([`PlayerSwing::kind`]). The shot plays the stance's shot of the fragment
/// that fired it ([`Stance::fired_shot`]), with or without the right-click.
const RUNNER_SHOT_KIND: AttackKind = AttackKind::Light;

/// The root motion of the basic attack `attack` (its action's `AnimationDrivenMotion`,
/// [`BasicAttack::motion`]) moves `body` from `since_ms` after its start on (below 0: it starts
/// that much later): the records the body took since the start are taken again with it, over
/// `ground` with the sea at `sea_level_m`, and a movement key ends it from its next attack's
/// start on ([`BasicAttack::next_attack_from_ms`], [`TrackedBody::start_attack`]); with
/// `target`, the body its `Homing` clip takes it to ([`homing_body`]), the clip moves it there
/// instead. Gives where the attack started; `None` for an attack that leaves the motion to the
/// keys. The sim calls it for every basic attack the attack key starts
/// ([`SimWorld::attack_input`]); the replays of retail captures call it so too (`content-tool`
/// `own_replay`).
pub fn start_attack_motion(
    body: &mut TrackedBody,
    attack: &BasicAttack,
    target: Option<CharacterBody>,
    since_ms: f32,
    ground: &(impl Ground + ?Sized),
    sea_level_m: f32,
) -> Option<Position> {
    let motion = Arc::new(attack.motion.clone()?);
    #[allow(clippy::cast_precision_loss, reason = "an attack of a few seconds")]
    let keys_from_ms = attack.next_attack_from_ms() as f32;
    // The body rolls in the attack's cancel windows, as the sim's dodge
    // ([`PlayingAttack::dodge_free`]).
    #[allow(clippy::cast_precision_loss, reason = "an attack of a few seconds")]
    let dodge_windows_ms = attack.dodge_cancel_ms.as_ref().map(|windows| {
        windows
            .iter()
            .map(|[from, until]| [*from as f32, *until as f32])
            .collect()
    });
    Some(body.start_attack(
        motion,
        (keys_from_ms, dodge_windows_ms),
        target,
        since_ms,
        ground,
        sea_level_m,
    ))
}

/// How long before `now_ms` a motion that starts at `started_ms` started, ms (below 0: it starts
/// that much later).
#[allow(
    clippy::cast_precision_loss,
    reason = "a motion starts within seconds of its message"
)]
fn since_start_ms(started_ms: u64, now_ms: u64) -> f32 {
    if now_ms >= started_ms {
        (now_ms - started_ms) as f32
    } else {
        -((started_ms - now_ms) as f32)
    }
}

/// The body that the `Homing` clip of the melee attack `attack` takes a player at `from` to,
/// with the aim `aim`, among `places` ([`SimWorld::melee_facing`]: the target the attack's swing
/// turns to); `None` for an attack without the clip or with no target in its reach.
pub(super) fn homing_body(
    attack: &BasicAttack,
    from: Position,
    aim: Aim,
    places: &[(u64, Position, Capsule)],
) -> Option<CharacterBody> {
    let AttackHit::Melee { homing, .. } = &attack.hit else {
        return None;
    };
    let (at, body) = SimWorld::melee_facing(homing.as_ref(), from, aim, places)?.1?;
    Some(body.body_at(at))
}

/// [`homing_body`] among the bodies `characters`, for a player that looks along the yaw
/// `facing`: the replays of retail captures, which know a mob's place and its capsule
/// (`content-tool` `own_replay`).
pub fn homing_body_among(
    attack: &BasicAttack,
    from: Position,
    facing: Option<f32>,
    characters: &[CharacterBody],
) -> Option<CharacterBody> {
    let places: Vec<(u64, Position, Capsule)> = (0..)
        .zip(characters)
        .map(|(index, body)| {
            let at = Position {
                x: body.x,
                y: body.y,
                z: body.feet_m,
            };
            let capsule = Capsule {
                radius_m: body.radius_m,
                height_m: body.height_m,
                half_line_m: body.half_line_m,
            };
            (index, at, capsule)
        })
        .collect();
    let aim = Aim {
        facing,
        ..Aim::default()
    };
    homing_body(attack, from, aim, &places)
}

/// The least time between two aimed shots: a release before it shoots when it ends (Observed,
/// retail bow shots of 42 ledgers: shot to shot p5 531 ms, a sharp peak at 520 to 540 ms; 498
/// arrows came 250 to 700 ms after their release and about 532 ms after the shot before).
const AIMED_SHOT_GAP_MS: u64 = 530;

/// A buffered combo step starts this long after its link's instant clip: in the input record
/// after the one that reaches it (Observed, retail newchar 2026-09-18, the own slayer starts by
/// record counter: the tutorial sword's second step 17 records after the first's light, its
/// link at 533 ms = 16 records; its third 14 after the second, link 433 ms = 13; the next chain
/// 28 after the ender, link 900 ms = 27; the great sword's second step 22 records after the
/// first's light, link 700 ms = 21; its next chain 24 after the ender, link 767 ms = 23).
const BUFFERED_STEP_DELAY_MS: u16 = INPUT_RECORD_MS;
/// [`BUFFERED_STEP_DELAY_MS`] in input records.
const BUFFERED_STEP_DELAY_RECORDS: u16 = 1;

/// Whether `record` names, in its input row 1, a sequence whose retail follow-up the server
/// starts at once, not at the release ([`PlayerSequences::follow_up`]): a chained charge whose
/// charged attack starts in the next record ([`AttackKeys::name_charge`]).
pub fn names_answered_charge(sequences: &PlayerSequences, record: &InputRecord) -> bool {
    record
        .slayer_input()
        .and_then(|input| sequences.follow_up(input.sequence))
        .is_some_and(|follow_up| !follow_up.at_release)
}

/// Whether a record with the attack key bits `key` lets a charge go: the key's release, or,
/// while the charge would give its light (`in_light`) and its stance's lights come on a "not
/// held" test (`light_when_not_held`, [`Stance::light_when_not_held`]), a record that holds
/// neither the press nor the hold input ([`AttackKeyBits::held_now`]), as the client's charge
/// fragment tests it. A heavy attack waits for the release (the sword's `Attack_Heavy` comes on
/// `Attack_Primary_Released`, `player_sword.adb`).
///
/// Observed (live 2026-12-03 00:23:41 to 00:23:51 UTC, a life staff, client trace): presses
/// held 5 and 39 records whose hold input went off in the record after the press; the client
/// played its light cast (`139`) in that record each time, ours at the release input, and the
/// client took our press sequence (`933`) back and played both again at each own state.
pub(super) const fn lets_go(light_when_not_held: bool, key: AttackKeyBits, in_light: bool) -> bool {
    key.released || (light_when_not_held && in_light && !key.held_now())
}

/// The charge a press of the attack key read in the record `pressed_at` starts in `stance` after
/// the attack `combo`, the press counted in the record `link_record` (the record before
/// `pressed_at` for an early key, [`AttackKeys::record`]): while that attack plays, a press in
/// one of its links starts the link's step (at the press, or in the record after the link's
/// instant clip when buffered), and a press before its links starts nothing (retail newchar
/// capture, 2026-09-18: every light attack of a greatsword chain started at least 706 ms after
/// the one before, the instant clip of `Attack_Primary` at 700 ms, though the player pressed
/// every 170 ms); after it, or without one, the stance's first step starts at the press. The
/// time in the attack counts the records since its own ([`AttackKeys::queued_due`]), not the
/// time they came in.
fn next_charge(
    stance: &Stance,
    combo: Option<ComboState>,
    pressed_at: u16,
    link_record: u16,
) -> Option<Charge> {
    let first = Charge::pressed(0, pressed_at);
    let Some(last) = combo else {
        return Some(first);
    };
    let Some(attack) = stance
        .schedule(last.step)
        .and_then(|schedule| schedule.attack(last.kind))
    else {
        return Some(first);
    };
    let since_ms = records_ms(link_record.wrapping_sub(last.record));
    if since_ms >= attack.length_ms {
        return Some(first);
    }
    attack
        .links
        .iter()
        .find(|link| link.from_ms <= since_ms && since_ms < link.until_ms)
        .map(|link| {
            let pressed = Charge::pressed(link.step, pressed_at);
            link.starts_at_ms.map_or(pressed, |at| Charge {
                from_ms: (at + u64::from(BUFFERED_STEP_DELAY_MS)).saturating_sub(since_ms),
                starts_in: last
                    .record
                    .wrapping_add(records_in(at))
                    .wrapping_add(BUFFERED_STEP_DELAY_RECORDS),
                ..pressed
            })
        })
}

/// The 30 Hz input records in `ms`, to the nearest record (a step's due record,
/// [`AttackKeys::queued_due`]).
fn records_in(ms: u64) -> u16 {
    let records = (ms * u64::from(RECORDS_PER_SECOND) + MS_PER_SECOND / 2) / MS_PER_SECOND;
    u16::try_from(records).unwrap_or(u16::MAX)
}

/// The time of `records` 30 Hz input records, ms.
fn records_ms(records: u16) -> u64 {
    u64::from(records) * MS_PER_SECOND / u64::from(RECORDS_PER_SECOND)
}

/// A health amount as the `f32` of the wire (hit messages, the vitals block).
#[allow(clippy::cast_precision_loss, reason = "health stays far below 2^24")]
pub(super) const fn amount_of(amount: u32) -> f32 {
    amount as f32
}

/// The gap a mob's lunge leaves between its body and the player's (Inferred: every retail mob hit
/// landed 0.79 to 1.65 m from the player, middle to middle; a lunge until the bodies touched put
/// mobs in the player on screen, live 2026-09-18; this gap lands a sailor at 1.2 m and Thorpe at
/// 1.5 m, inside every creature's reach).
const LUNGE_GAP_M: f32 = 0.4;

/// Where the motion `motion` of an attack carries a player's body that started it at `start`,
/// `since_ms` after its start, facing `facing`: its offset (right and forward) turned to that
/// facing, the forward travel stopped where the body would touch the homing target's (`target`,
/// its place and body), as the client's capsule stops at a mob's.
fn lunge_place(
    motion: &AttackMotion,
    start: Position,
    facing: f32,
    since_ms: u64,
    target: Option<(Position, Capsule)>,
) -> Position {
    // An attack of a few seconds.
    #[allow(clippy::cast_precision_loss, reason = "an attack of a few seconds")]
    let [right, forward] = motion.offset_at(since_ms as f32);
    let forward = target.map_or(forward, |(at, body)| {
        let stop_m = PLAYER_CAPSULE.radius_m + body.radius_m;
        forward.min((start.horizontal_distance(body.nearest(at, start)) - stop_m).max(0.0))
    });
    // Yaw 0 faces +y; yaw grows toward -x (see `yaw_toward`).
    let (sin, cos) = facing.sin_cos();
    Position {
        x: start.x - sin * forward + cos * right,
        y: start.y + cos * forward + sin * right,
        z: start.z,
    }
}

/// The fewest input records between two spread shots of the shot attack `attack` for a client
/// whose frames are `frame_s` long: its next attack's start
/// ([`BasicAttack::next_attack_from_ms`]: the blunderbuss hip fire's `CanTransition` marker at
/// 0.76666665 s; the aimed fire's `Firearm_Shoot_Primary_UpperBody` entry leaves for
/// `Firearm_Aim_UpperBody` at the same time) in frames of `frame_s` as the script runner counts
/// them ([`frame_us`], [`clock_ms`]), each at least a 30 Hz record ([`INPUT_RECORD_MS`]): 23
/// records at 30 Hz, 15 at the 50 ms frames of a client whose input the server throttles to
/// 20 Hz ([`super::MAX_INPUT_FRAME_S`], the longest frame the runner takes). The request's frame
/// is the client's input record counter, so jitter does not count. Retail (2026-09-18 capture,
/// 56 gaps between 57 shots): the shortest gap was 23 records, on 5 shots, none shorter; the
/// ammo (two loads, then a reload) makes the longer ones. Retail (the own primary shots of 27
/// ledgers): 3 answered shots of 50 ms frames came 16, 16 and 18 records (800 to 900 ms) after
/// an answered primary shot; at 30 Hz none came under 23 records with no ability between. A
/// shot after an ability strike is the ability's follow-up, which the gap does not hold
/// ([`SimWorld::start_ability_strike`]). The frame time is the client's word, as the runner
/// takes it; a client whose frames run ahead of the server's clock counts for the anti-cheat
/// score ([`super::InputTime`], [`super::anti_cheat::Suspect::ClockAhead`]).
fn shot_records(attack: &BasicAttack, frame_s: f32) -> u64 {
    attack.next_attack_from_ms() / clock_ms(frame_us(frame_s)).max(u64::from(INPUT_RECORD_MS))
}

/// The pellets of a shot with the Nine effect (`Blunderbuss_Nine`): its radb shots have 2
/// rings of 4 sectors, the others 2 rings of 3 (`rangedattackdatabase.radb`, Observed). Retail
/// answered every eight-pellet primary shot with a Nine shot (231, 234 or 232) and every
/// six-pellet one with a shot without it (230, 233 or 239).
const EIGHT_PELLETS: usize = 8;
/// The status effect whose blunderbuss shots fire [`EIGHT_PELLETS`]: the Nine effect, which the
/// primary shot clips test ([`PrimaryShotFacts`]).
const NINE_EFFECT: &str = "Blunderbuss_Nine";

/// The facts that the conditions of a spread-shot weapon's primary shot clips test, as a shot
/// request shows them ([`SimWorld::spreadshot`]): the client fires the clip whose condition holds
/// (Observed, client build 25810808), and the answer names that clip's radb shot
/// ([`BasicAttack::ranged_attack`]). The hip fire (`Firearm_Shoot_HipFire`) and the aimed fire
/// (`Firearm_Shoot_Primary_UpperBody`, tag `Aim`) of `player_blunderbuss.adb` each hold four
/// `CAGE-RangedAttack` clips with the damage row `Blunderbuss_Primary_Attack`
/// (`Blunderbuss_Basic_Hipfire` `FUN_14183df70`, `Blunderbuss_TargetLock_Hipfire` `FUN_14183e740`,
/// `Blunderbuss_Unload_Hipfire` `FUN_14183f560`, `Blunderbuss_Unload_TargetLock_Hipfire`
/// `FUN_14183f890`, `Blunderbuss_Basic_ADS` `FUN_14183dbe0`, `Blunderbuss_TargetLock_ADS`
/// `FUN_14183e3d0`, `Blunderbuss_Unload_ADS` `FUN_14183edb0`,
/// `Blunderbuss_Unload_TargetLock_ADS` `FUN_14183f200`). Each condition tests the Nine effect,
/// the aim tag and the target lock. The eight shots differ in their disc radius and sectors only:
/// all have a 14 m range. Retail captures: the shooter's answers named 230, 233, 231 and 234;
/// other players' locked shots 239 and 232.
struct PrimaryShotFacts<'a> {
    /// The script runner's Mannequin tags. The aim key's `Firearm_ReadyWeapon` sets
    /// `AimDownSights` as it starts and clears it as it stops
    /// (`playeractions_firearms.actionlist`, Observed; the compiled shot conditions read it as
    /// tag 3), and the server's runner runs the client's firearms list, so its tags are the
    /// client's (Inferred).
    tags: &'a [String],
    /// The shot has [`EIGHT_PELLETS`]: the Nine effect.
    nine: bool,
    /// The newest input record holds the compiled target lock ([`record_target_lock`]).
    lock: bool,
}

impl CageWorld for PrimaryShotFacts<'_> {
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
        self.nine
            && test
                .effect
                .as_deref()
                .is_some_and(|effect| effect.eq_ignore_ascii_case(NINE_EFFECT))
    }

    fn target_lock(&self) -> bool {
        self.lock
    }
}

impl PrimaryShotFacts<'_> {
    /// The primary shot of `stance` that these facts fire: the hip fire ([`AttackKind::Light`])
    /// or the aimed fire ([`Stance::aimed_attack`]), with the row, the hit and the shot of its
    /// first clip whose condition holds ([`BasicAttack::pick_case`]); `None` when no clip of
    /// either holds.
    fn fired(&self, stance: &Stance) -> Option<BasicAttack> {
        [
            stance.attack(AttackKind::Light),
            stance.aimed_attack(AttackKind::Light),
        ]
        .into_iter()
        .flatten()
        .find_map(|shot| {
            let mut fired = shot.clone();
            fired
                .pick_case(|condition| condition.holds_in(self))
                .then_some(fired)
        })
    }
}

/// The action of Azoth Shrapnel Blast (`playeractions_ability_blunderbuss.actionlist`): the
/// strike of its fragment makes the player's next spread shot the blast's
/// ([`Vitals::shrapnel_blast`]).
const SHRAPNEL_BLAST_ACTION: &str = "Ability_Blunderbuss_AzothShrapnelBlast";
/// The damage row of the blast's three shot clips (`player_blunderbuss.adb`, Observed).
const SHRAPNEL_DAMAGE_ROW: &str = "Blunderbuss_Azoth_Shrapnel";

/// A player's Azoth Shrapnel Blast whose strike started and did not fire yet
/// ([`Vitals::shrapnel_blast`]): the shot of the blast clip its strike picked
/// ([`BasicAttack::pick_case`]). Observed (`player_blunderbuss.adb`, client build 25810808): the
/// blast's fragment holds three `CAGE-RangedAttack` clips with the damage row
/// [`SHRAPNEL_DAMAGE_ROW`]. `NoMods` (`FUN_141812210`: not `Blunderbuss_AzothShrapnelBlast_Mod1`)
/// fires `BlunderbussASB_Spreadshot` (radb 224, 12 m) at 0.1667 s, `ASB_Mod1` (`FUN_14183b9b0`:
/// `Blunderbuss_AzothShrapnelBlast_Mod1`, not `_Mod2`) fires `BlunderbussASB_Spreadshot_mod1`
/// (225, 16 m) at 0.2 s, and `Discord` (`FUN_141832ed0`: `Blunderbuss_AzothShrapnelBlast_Mod2`)
/// fires `BlunderbussASB_Spreadshot_mod2v2` (226, 16 m) at 0.2 s. The compiled bodies test
/// `IfAbilityActive` as `playeractions_ability_blunderbuss.actionlist` does. The weapon's ability
/// table gives the second upgrade only after the first (`BlunderbussAbilityTable`), so one clip
/// holds. Retail captures: the blasts of 9 pellets answered 226 (the shooter's 732, other
/// players' 427) and of 5 pellets 224 (5), each with the damage row [`SHRAPNEL_DAMAGE_ROW`]; no
/// answer named 225.
#[derive(Debug, Clone, Copy)]
struct ShrapnelBlast {
    /// The strike's number in the player's ability run ([`SimWorld::cut_ability_strike`]).
    strike: u64,
    /// How far its shot reaches (the radb shot's `m_maxRange`), m.
    range_m: f32,
    /// Its radb shot: the answer's config.
    config: u64,
}

/// How a mob's hit on a player lands ([`SimWorld::mob_hit_style`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct MobHitStyle {
    /// The 3601 item tag: its row's damage type.
    tag: u8,
    /// Its row's affix: the share of the hit of another type.
    affix: Option<AffixDamage>,
    /// The multiple of the pace's hit.
    damage_scale: f64,
    /// The stamina a block takes.
    block_stamina: f32,
    /// Its row, for the status effects it puts on the player ([`SimWorld::player_hit_effects_taken`]).
    row: Option<RowKey>,
    /// A projectile's hit ([`SimWorld::defend`]).
    ranged: bool,
    /// A block stops it ([`AttackRow::blockable`]).
    blockable: bool,
    /// Its row's damage category: which armor takes it off.
    category: DamageCategory,
    /// Its row's power level after the level disparity
    /// ([`nw_content::combat::CombatData::incoming_hit`]): which hit reaction it starts
    /// ([`super::hit_reaction`]).
    power_level: u32,
    /// Its row's `HitStun` after the level disparity, frames: how long its reaction stuns.
    hit_stun: u32,
    /// The grit it takes from a player whose grit is on ([`AttackRow::stagger`]).
    stagger: f32,
    /// What it adds to the reaction count of a player it shakes ([`AttackRow::stun_breakout`]).
    breakout: f32,
}

/// What a block does with a mob's hit on a player ([`SimWorld::defend`]), and how it shakes the
/// player ([`super::hit_reaction`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Blow {
    /// The stamina its block takes.
    pub stamina: f32,
    /// A projectile's hit: only a weapon with `CanBlockRanged` blocks it.
    pub ranged: bool,
    /// A block stops it at all.
    pub blockable: bool,
    /// Its power level ([`MobHitStyle::power_level`]).
    pub power_level: u32,
    /// Its stun ([`MobHitStyle::hit_stun`]).
    pub hit_stun: u32,
    /// The grit it takes ([`MobHitStyle::stagger`]).
    pub stagger: f32,
    /// What it adds to the reaction count ([`MobHitStyle::breakout`]).
    pub breakout: f32,
    /// It was a critical hit: a player's hit that rolled a crit (a mob's hit never rolls one).
    pub critical: bool,
}

impl MobHitStyle {
    /// The hit of a mob without rows the tables have: [`DEFAULT_HIT_TAG`], physical, and
    /// [`DEFAULT_BLOCK_STAMINA`] for a block.
    const PLAIN: Self = Self {
        tag: DEFAULT_HIT_TAG,
        affix: None,
        damage_scale: 1.0,
        block_stamina: DEFAULT_BLOCK_STAMINA,
        row: None,
        ranged: false,
        blockable: true,
        category: DamageCategory::Physical,
        power_level: 0,
        hit_stun: 0,
        stagger: 0.0,
        breakout: 0.0,
    };

    /// The hit of a siege area of row `row` (a barrel's `FireBarrelDropper_DoT`): its row's
    /// damage type, affix, category and coefficient (Observed: `invasion-71657c7d8159622a`
    /// 862.680 s to 864.187 s, four 3601 on the own player 0.5 s apart with item tag 9, `Fire`,
    /// the row's type).
    pub(super) fn of_area(row: &AttackRow) -> Self {
        Self {
            tag: row.damage_type.unwrap_or(DEFAULT_HIT_TAG),
            affix: row.affix,
            damage_scale: row.coefficient,
            blockable: row.blockable,
            category: row.category,
            ..Self::PLAIN
        }
    }

    /// What a block does with the hit.
    pub(super) const fn blow(self) -> Blow {
        Blow {
            stamina: self.block_stamina,
            ranged: self.ranged,
            blockable: self.blockable,
            power_level: self.power_level,
            hit_stun: self.hit_stun,
            stagger: self.stagger,
            breakout: self.breakout,
            critical: false,
        }
    }

    /// The style of the same hit by a projectile.
    pub(super) const fn fired(self) -> Self {
        Self {
            ranged: true,
            ..self
        }
    }

    /// Its row does no damage: a coefficient of 0 (the grenadier bomb's own
    /// `Drowned_Miner_Bomb`, whose explosion hurts instead, [`super::mob_shot`]).
    pub(super) fn is_harmless(&self) -> bool {
        self.damage_scale <= 0.0
    }
}

/// A mob swing that has not hit yet.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PendingMobSwing {
    /// When it hits.
    lands_ms: u64,
    /// The server time it started.
    started_ms: u64,
    swing: MobAttackIntent,
    /// The hit of its move, when the mob has moves.
    hit: Option<MoveHit>,
}

/// A mob swing whose damage window is open and that did not reach its target yet: it is judged
/// again each tick until the window closes ([`crate::mob_ai::Strike::open_until_ms`]).
#[derive(Debug, Clone)]
pub(super) struct OpenMobSwing {
    swing: MobAttackIntent,
    /// The hit of its move, when the mob has moves.
    hit: Option<MoveHit>,
    /// The server time of its first miss: a reel of the mob after it ends the swing.
    since_ms: u64,
}

/// Where a player aims an attack.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Aim {
    /// The camera yaw of the input that attacked.
    pub facing: Option<f32>,
    /// The camera pitch of that input (positive looks down).
    pub pitch: Option<f32>,
    /// The mob the player locked on (the input's target row).
    pub lock_target: Option<u64>,
    /// The point under the crosshair (the input's aim point), when one came with the attack.
    pub point: Option<Position>,
    /// The camera point of that input: a shot flies to what its look meets
    /// ([`SimWorld::crosshair_point`]).
    pub camera: Option<Position>,
}

/// A player's basic attack, or the hit of an ability's fragment, that has not landed yet.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PlayerSwing {
    attacker: ConnectionRef,
    aim: Aim,
    /// The attack key's attack; `None` for an ability's hit
    /// ([`SimWorld::start_ability_strike`]).
    kind: Option<AttackKind>,
    /// An ability's hit: its number in the player's ability run, which cuts it
    /// ([`super::abilities::AbilityEvent::StrikeCut`]).
    strike: Option<u64>,
    /// When its action stopped: it strikes nothing after this ([`SimWorld::cut_ability_strike`]).
    cut_ms: Option<u64>,
    pub(super) attack: BasicAttack,
    /// When the attack started.
    pub(super) started_ms: u64,
    /// The earliest time it lands.
    not_before_ms: u64,
    /// The targets its shapes hit, each with the damage key of the hit
    /// ([`MeleeShape::same_hit`]): a target takes one hit per key.
    hits: Vec<(String, u64)>,
    /// When its shapes were last swept.
    swept_ms: Option<u64>,
    /// Where the attacker's body stood when it started: the attack's own motion carries the
    /// swing from there ([`lunge_place`]); `None` when the body was not known.
    start: Option<Position>,
}

impl PlayerSwing {
    /// When it lands first: its damage window opens, its projectile or hit scan fires.
    fn due_ms(&self) -> u64 {
        let after_ms = match self.attack.hit {
            AttackHit::Melee { window_ms, .. } => window_ms[0],
            AttackHit::Projectile { fire_ms, .. } | AttackHit::HitScan { fire_ms, .. } => fire_ms,
        };
        self.started_ms
            .saturating_add(after_ms)
            .max(self.not_before_ms)
    }

    /// When its damage window closes (its fire time for a shot), or its action stopped.
    fn closes_ms(&self) -> u64 {
        let closes_ms = match self.attack.hit {
            AttackHit::Melee { window_ms, .. } => self
                .started_ms
                .saturating_add(window_ms[1])
                .max(self.not_before_ms),
            AttackHit::Projectile { .. } | AttackHit::HitScan { .. } => self.due_ms(),
        };
        self.cut_ms
            .map_or(closes_ms, |cut_ms| closes_ms.min(cut_ms))
    }

    /// Whether its action stopped before it landed first: it lands no more.
    fn cut_before_due(&self) -> bool {
        self.cut_ms.is_some_and(|cut_ms| cut_ms < self.due_ms())
    }

    /// Whether it is the swing of the player of `connection`.
    pub(super) fn is_of(&self, connection: &ConnectionRef) -> bool {
        self.attacker == *connection
    }

    /// Whether it began to land by `now_ms`: a hit reaction then stops it no more.
    pub(super) fn opened(&self, now_ms: u64) -> bool {
        now_ms >= self.due_ms()
    }
}

/// What a hit for another sim carries besides its amount and threat.
#[derive(Debug, Clone, Copy)]
enum RemoteBlow {
    /// A mob's hit on a player: its block stamina, reaction and grit.
    Mob(Blow),
    /// A player's hit on a mob: the stagger its grit takes there.
    Player {
        /// The hit's stagger (weapon `BaseStaggerDamage` x row `StaggerDmgModifier`).
        stagger: f32,
    },
}

/// What a due swing did.
enum Landing {
    /// It landed or missed: its results.
    Done(Vec<Result<AttackOutcome, AttackRefusal>>),
    /// Its damage window is still open: the hits of this tick.
    Waiting(Vec<Result<AttackOutcome, AttackRefusal>>),
}

/// Milliseconds per client input record (retail: 34 ms apart, median; input note).
pub const INPUT_RECORD_MS: u16 = 33;

/// The client's input records per second while its input is not throttled (frame time 0.0333 s).
const RECORDS_PER_SECOND: u16 = 30;
/// [`RECORDS_PER_SECOND`] as a rate.
const RECORDS_PER_S: f32 = RECORDS_PER_SECOND as f32;
/// Milliseconds in a second.
const MS_PER_SECOND: u64 = 1_000;
/// A 30 Hz input record in [`record_share`] units.
pub const ONE_RECORD_SHARE: u32 = 1_000;
/// The longest frame time a record counts, in [`record_share`] units: a record of the client's
/// throttled 20 Hz input (0.05 s). No retail record has a longer one, and a longer one would let
/// a client make its holds shorter than they are.
const THROTTLED_RECORD_SHARE: u32 = 1_500;

/// The frame time `frame_s` of one input record in 30 Hz records, in thousandths: 1,000 for a
/// 30 Hz record, 1,500 for a record of the throttled 20 Hz input; at most 1,500.
///
/// Observed (heavy hold study 2026-11-29, 1,220 retail ledgers): the frame time of every retail
/// record was 0.0333 s or 0.05 s (15 % of the records of a sixth of the ledgers), and retail
/// started the hold of an attack by the time held, not by the records: the hold `39` after the
/// press start `9840` came 19 records after the press in 1,848 holds of 30 Hz records (633 ms)
/// and 13 records after it in all 38 holds of 20 Hz records (650 ms), for example
/// `02-monarchs-bluffs-acf1c5c4f3afd689/12a_msq_22_destroyshrine-The-Plot-against-Prydwen`
/// 424,984 ms into the ledger (press record 10847, hold start 10860). Counted by records, a 20 Hz
/// client's hold took 950 ms, and its heavy attacks stopped.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 0..=1,500 first"
)]
pub fn record_share(frame_s: f32) -> u32 {
    let share = (frame_s * RECORDS_PER_S * ONE_RECORD_SHARE as f32).round();
    share.clamp(0.0, THROTTLED_RECORD_SHARE as f32) as u32
}

/// The time on the hold of `share` ([`record_share`] units), ms: a 30 Hz record counts
/// [`INPUT_RECORD_MS`].
pub(super) fn share_ms(share: u64) -> u64 {
    share.saturating_mul(u64::from(INPUT_RECORD_MS)) / u64::from(ONE_RECORD_SHARE)
}

/// How far behind the last record a record may come and still be an older copy; a record
/// further behind is the client's new count. The client starts its record counter again at 1
/// when it loads a level (live 2026-09-18, our run-9 capture: 11336, then 1 at the open-world
/// load), while older copies in one input trail by a few records (Inferred: 512 records, about
/// 17 s, is far beyond both).
const COUNTER_RESTART_GAP: i16 = 512;

/// Whether input counter `counter` comes after `last`: later, wrapping at `u16::MAX`, or so far
/// behind that the client counts again from the start (a level load). A record seen before a
/// restart must not hide every record after it (live 2026-09-18: no attack on the beach counted).
pub(super) const fn counter_is_newer(counter: u16, last: u16) -> bool {
    let ahead = counter.wrapping_sub(last) as i16;
    ahead > 0 || ahead < -COUNTER_RESTART_GAP
}

/// The time of input record `counter` of a message read at `now_ms` whose newest record is
/// `newest`: one record time ([`INPUT_RECORD_MS`]) before the newer one. The client sends the
/// newest record first, then older copies (swing note: counters 7290, 7289, 7288).
pub(super) fn record_ms(now_ms: u64, newest: Option<u16>, counter: u16) -> u64 {
    let behind = newest.map_or(0, |newest| newest.wrapping_sub(counter));
    now_ms.saturating_sub(u64::from(behind.saturating_mul(INPUT_RECORD_MS)))
}

/// One attack of a player on another player.
struct PvpStrike<'a> {
    /// The attacker's entity and number.
    entity: Entity,
    number: u64,
    /// The attacker's connection.
    attacker: &'a ConnectionRef,
    /// Where the attacker stands.
    from: Position,
    /// The target's number.
    target: u64,
    /// The attack's row.
    row: &'a AttackRow,
    /// The most distance the hit may reach (`None`: the attack's homing or shot checked it).
    reach_m: Option<f32>,
    /// It counts in the damage rate check ([`Pace::input`]).
    rated: bool,
}

/// The factor of a hit that no balance or style changes.
const PLAIN_DAMAGE_FACTOR: f64 = 1.0;

/// One hit a player lands: who, on what, with which weapon and attack row.
struct Strike<'a> {
    entity: Entity,
    number: u64,
    attacker: &'a ConnectionRef,
    target: u64,
    view: &'a TargetView,
    /// The weapon in the hand and its gear score; `None`: the config's weapon.
    held: Option<(WeaponRow, u32)>,
    row: &'a AttackRow,
    /// It is a ranged shot that met the target's head.
    headshot: bool,
    /// The hit volume it met ([`Pace::volume`]).
    volume: Option<MetVolume>,
    /// It counts in the damage rate check ([`Pace::input`]).
    rated: bool,
    /// Where its pull takes a mob ([`Pace::pull_to`]).
    pull_to: Option<Position>,
}

/// How [`SimWorld::hit_paced`] counts a hit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Pace {
    /// The attack interval applies (a second target of one swing is not a second attack).
    pub(super) paced: bool,
    /// It is a ranged shot that met the target's head ([`super::projectile::meets_head`]).
    pub(super) headshot: bool,
    /// It comes from the player's own attack input (a swing, a shot and its splash), and the
    /// damage rate check counts it ([`SimWorld::checked_hit`]). The server's own area hits (an
    /// ability's spell area, a placed trap) do not count: a flail Slam's strike and its spell
    /// area hit the same mob in the same millisecond, and the rate check took the two for one
    /// attack's rate (VM 2026-12-10 12:45:54.770, `above_rate` at the Slam).
    pub(super) input: bool,
    /// The hit volume of the target its shape or line met ([`SimWorld::met_volume`]); `None`
    /// for a target without volumes and for an area hit, which names the torso. Observed: the
    /// retail hits on the damned name the lowercase CRC-32 of the volume names of their slice
    /// (`Torso` 1,935 hits, `Head` 910, `Leg_L_Thigh` 476, `Leg_L_Shin` 347, ... in the 2071
    /// ledgers), and a melee hit names `Head` without the head shot flag.
    pub(super) volume: Option<MetVolume>,
    /// Where a pull of the hit's row takes a mob: the centre of the spell area that hit it
    /// ([`nw_content::player_abilities::SpellBlast`]); `None`: toward the attacker.
    pub(super) pull_to: Option<Position>,
}

impl Pace {
    /// A hit of the player's own attack input that is no head shot.
    pub(super) const fn of(paced: bool) -> Self {
        Self {
            paced,
            headshot: false,
            input: true,
            volume: None,
            pull_to: None,
        }
    }

    /// The same hit on the hit volume `volume`.
    pub(super) const fn on(self, volume: Option<MetVolume>) -> Self {
        Self { volume, ..self }
    }

    /// A hit of the server's own area (an ability's spell area, a placed trap): no attack
    /// interval, no head shot, no count in the damage rate check.
    pub(super) const fn area() -> Self {
        Self {
            paced: false,
            headshot: false,
            input: false,
            volume: None,
            pull_to: None,
        }
    }

    /// The same hit, with its pull toward `centre`.
    pub(super) const fn toward(self, centre: Position) -> Self {
        Self {
            pull_to: Some(centre),
            ..self
        }
    }
}

/// The crit chance of a hit from behind and of a head shot: a hit from behind is a crit
/// (Observed: 510 of 560 retail melee hits that could crit from behind a mob were crits); a head
/// shot does a crit's damage, marked `Headshot` and not `Crit` (Observed: no retail head shot of
/// 346 carries `Crit`; Inferred: its damage, 1.07 to 1.55 times a body shot in 6 ledgers, as a
/// crit's 1.17 to 1.62).
const CERTAIN_CRIT: f64 = 1.0;

/// What an attack sees of its target.
struct TargetView {
    position: Position,
    dead: bool,
    returning: bool,
    /// Its level, for its armor.
    level: u32,
    /// The crc32 of its vitals id, for the share of each damage type its row takes.
    vitals: Option<u32>,
    /// The sim of a ghost target; `None` when the target is here.
    owner: Option<BusId>,
}

impl SimWorld {
    /// The player of `attacker` attacks `target` with its weapon's attack `damage_id`.
    ///
    /// # Errors
    ///
    /// Returns [`AttackRefusal`] when a check refuses the attack; nothing changes then.
    pub fn attack(
        &mut self,
        attacker: &ConnectionRef,
        target: u64,
        damage_id: &str,
        now_ms: u64,
    ) -> Result<AttackOutcome, AttackRefusal> {
        let reach_m = self.combat.attack_reach_m + self.combat.reach_margin_m;
        self.hit(attacker, target, damage_id, Some(reach_m), now_ms)
    }

    /// The player of `attacker` hits `target` with its weapon's attack `damage_id`: `reach_m`
    /// caps the distance (`None`: the attack's homing or shot checked it); the attack interval
    /// since its last hit applies.
    pub(super) fn hit(
        &mut self,
        attacker: &ConnectionRef,
        target: u64,
        damage_id: &str,
        reach_m: Option<f32>,
        now_ms: u64,
    ) -> Result<AttackOutcome, AttackRefusal> {
        self.hit_paced(attacker, target, damage_id, reach_m, Pace::of(true), now_ms)
    }

    /// Whether player `other` is a foe of player `entity`: the two fight each other in a duel
    /// ([`super::duel`]), or they are foes in open-world PvP: both hold the PvP flag (`PvP_Flag`
    /// toggles 2525), they are of two different factions, and they are not in one group; or
    /// both hold the free-for-all flag ([`super::faction::FfaWatch`]) and are not in one group,
    /// whatever their factions.
    /// Inferred from the game's rule: the flag opens a player to the two other factions only,
    /// the free-for-all zone opens it to every player, and a group's members never hurt each
    /// other; no retail capture holds a refused hit to read the rule from. In an arena match only
    /// the match's rule holds ([`super::arena_match`]: two teams, in a round; Inferred).
    pub(super) fn pvp_foes(&self, entity: Entity, other: Entity) -> bool {
        let number = |entity: Entity| self.world.get::<Player>(entity).map(|player| player.number);
        let pair = number(entity).zip(number(other));
        if pair.is_some_and(|(first, second)| first != second && self.duels.fighting(first, second))
        {
            return true;
        }
        if pair.is_some_and(|(first, second)| self.duels.counting_down(first, second)) {
            return false;
        }
        if self.in_arena_match() {
            return number(entity)
                .zip(number(other))
                .is_some_and(|(first, second)| self.arena_foes(first, second));
        }
        // In a war's instance only the war's rule holds ([`super::war_fight`]: two sides).
        if let Some(foes) = self.war_foes(entity, other) {
            return foes;
        }
        // In an Outpost Rush match only its rule holds ([`super::outpost_rush`]: two teams).
        if let Some(foes) = self.outpost_rush_foes(entity, other) {
            return foes;
        }
        let side = |entity: Entity| {
            self.world.get::<Player>(entity).map(|player| {
                (
                    player.pvp_flagged.then_some(player.faction.faction),
                    player.ffa.flagged(),
                    player.social.group_entity_number(),
                )
            })
        };
        let (
            Some((faction, free_for_all, group)),
            Some((other_faction, other_free_for_all, other_group)),
        ) = (side(entity), side(other))
        else {
            return false;
        };
        let flagged_foes = faction
            .zip(other_faction)
            .is_some_and(|(faction, other_faction)| faction != other_faction);
        entity != other
            && (flagged_foes || (free_for_all && other_free_for_all))
            && (group.is_none() || group != other_group)
    }

    /// The PvP foes of player `entity` ([`SimWorld::pvp_foes`]) that an attack can meet, alive or
    /// on death's door, by their numbers, with their bodies.
    pub(super) fn foe_places(&mut self, entity: Entity) -> Vec<(u64, Position, Capsule)> {
        let mut query = self.world.query::<(Entity, &Player, &Body, &Vitals)>();
        let candidates: Vec<(Entity, u64, Position)> = query
            .iter(&self.world)
            .filter(|(_, _, _, vitals)| !vitals.health.is_dead() || vitals.downed())
            .map(|(other, player, body, _)| (other, player.number, body.motion.position()))
            .collect();
        candidates
            .into_iter()
            .filter(|(other, _, _)| self.pvp_foes(entity, *other))
            .map(|(_, number, at)| (number, at, PLAYER_CAPSULE))
            .collect()
    }

    /// Everything an attack of player `entity` can meet: the mobs ([`SimWorld::target_places`])
    /// and its PvP foes ([`SimWorld::foe_places`]), in a war the siege structures of the
    /// other side ([`SimWorld::structure_places`]), and the PvP camps of its PvP foes
    /// ([`SimWorld::camp_places`]). A mob with a hit box (a damageable
    /// structure, [`crate::mobs::HitBox`]) stands as the point of its box nearest the player
    /// ([`crate::mobs::HitBox::stand_in`]), so a homing turns and a lunge goes to its face; a
    /// swing and a shot then test the box itself ([`SimWorld::sweep`], [`SimWorld::shot_places`]).
    pub(super) fn attack_places(&mut self, entity: Entity) -> Vec<(u64, Position, Capsule)> {
        let mut places = self.target_places();
        if let Some(from) = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
        {
            for (mob, at, body) in &mut places {
                if let Some(hit_box) = self.mobs.hit_box(*mob) {
                    (*at, *body) = hit_box.stand_in(from);
                }
            }
        }
        places.extend(self.foe_places(entity));
        places.extend(self.structure_places(entity));
        places.extend(self.object_places());
        places.extend(self.camp_places(entity));
        places
    }

    /// Where the target `target` of an attack is: a mob (here or a ghost) or a player.
    pub(super) fn target_at(&mut self, target: u64) -> Option<Position> {
        if spawn_index(target).is_some() {
            return self
                .mob_states()
                .find(|(mob, _, _)| *mob == target)
                .map(|(_, at, _)| at);
        }
        let entity = self.player_by_number(target)?;
        Some(self.world.get::<Body>(entity)?.motion.position())
    }

    /// A hit on another player, a PvP foe of the attacker ([`SimWorld::pvp_foes`]; any other
    /// player is no target). The damage rolls as a hit on a mob does ([`player_hit`]: the
    /// weapon's base damage, the row's coefficient and the crit), times the open-world PvP
    /// balance of the weapon's class ([`nw_content::combat::CombatData::pvp_damage_factor`]) and
    /// the attacker's status effects; the target's worn armor takes its share against the
    /// attacker's weapon ([`SimWorld::worn_armor_share`]), its status effects their share.
    /// The target's block and dodge meet it as they meet a creature's hit ([`SimWorld::defend`]:
    /// a dodged or wholly blocked hit is a miss), then it lands as any hit on a player does
    /// ([`SimWorld::apply_hit_with`]: 3601 to the target, its death and recap), shakes the
    /// target ([`super::hit_reaction`]), and the attacker gets its 2071.
    fn pvp_hit(&mut self, pvp: PvpStrike<'_>, now_ms: u64) -> Result<AttackOutcome, AttackRefusal> {
        let PvpStrike {
            entity,
            number,
            attacker,
            from,
            target,
            row,
            reach_m,
            rated,
        } = pvp;
        let target_entity = self
            .player_by_number(target)
            .ok_or(AttackRefusal::UnknownTarget)?;
        if !self.pvp_foes(entity, target_entity) {
            return Err(AttackRefusal::UnknownTarget);
        }
        let at = self
            .world
            .get::<Body>(target_entity)
            .ok_or(AttackRefusal::UnknownTarget)?
            .motion
            .position();
        if reach_m.is_some_and(|reach_m| at.horizontal_distance(from) > reach_m) {
            return Err(self.out_of_reach(entity, now_ms));
        }
        if self
            .world
            .get::<Vitals>(target_entity)
            .is_none_or(|vitals| vitals.health.is_dead() && !vitals.downed())
        {
            return Err(AttackRefusal::TargetDead);
        }
        let (weapon, pvp_factor, gear_score) = self
            .world
            .get::<Player>(entity)
            .and_then(|player| {
                player
                    .gear
                    .as_ref()?
                    .main_weapon()
                    .map(|(item, gear_score)| (item.to_owned(), gear_score))
            })
            .and_then(|(item, gear_score)| {
                let data = &self.combat.data;
                Some((
                    *data.weapon_of_item(&item)?,
                    data.pvp_damage_factor(&item),
                    Some(gear_score),
                ))
            })
            .unwrap_or((self.bare_hands(entity), PLAIN_DAMAGE_FACTOR, None));
        let (crit_chance, crit_multiplier) = self.player_crit(entity, &weapon);
        let attack = PlayerAttack {
            base_damage: weapon.base_damage * gear_score.map_or(1.0, weapon_damage_scale),
            coefficient: row.coefficient,
            scaling: self.damage_scaling(entity, &weapon),
            can_crit: row.can_crit,
            crit_chance,
            crit_multiplier,
        };
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.last_attack_ms = Some(now_ms);
        }
        let armor_share = rent_share(
            self.worn_armor_share(target, number, row.category),
            self.player_armor_scale(target_entity, row.category),
            row.category,
        );
        let tag = row.damage_type.unwrap_or(HIT_TAG);
        // The attacker's passives the hit fires add to the sum of its modifiers (a crit fires
        // its own); the target's passives that a hit taken fires lower it.
        let row_key = RowKey::of(&row.table, &row.damage_id);
        // A backstab from behind the foe's facing crits and fires its passives, as on a mob.
        let facing = self
            .world
            .get::<Player>(target_entity)
            .and_then(|player| player.facing.yaw);
        let aim = HitAim {
            headshot: false,
            behind: row.backstab && self.stands_behind(entity, facing, at),
        };
        let hit_triggers: Vec<Trigger> = std::iter::once(Trigger::Hit)
            .chain(aim.triggers())
            .collect();
        let mods = self.passive_hit_mods(entity, target, &hit_triggers, Some(row_key), now_ms);
        let attack = PlayerAttack {
            crit_chance: if aim.behind {
                CERTAIN_CRIT
            } else {
                (attack.crit_chance + mods.crit_chance).clamp(0.0, 1.0)
            },
            crit_multiplier: attack.crit_multiplier + mods.crit_damage,
            ..attack
        };
        let crit = attack.rolls_crit(&mut self.dice);
        let crit_mods = if crit {
            self.passive_hit_mods(entity, target, &[Trigger::Crit], Some(row_key), now_ms)
        } else {
            HitMods::default()
        };
        let modifier = self.equip_load_damage(entity)
            + mods.dealt_share_for(aim)
            + crit_mods.dealt_share_for(aim);
        let mut hit = player_hit(&attack, crit, modifier, armor_share);
        let taken_triggers: Vec<Trigger> = std::iter::once(Trigger::HitTaken)
            .chain(crit.then_some(Trigger::CritTaken))
            .collect();
        let taken = self
            .passive_hit_mods(
                target_entity,
                number,
                &taken_triggers,
                Some(row_key),
                now_ms,
            )
            .taken_scale();
        let scale = pvp_factor * taken * self.player_hit_scale(entity, target, tag);
        // A hit of a few thousand points.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a scaled hit stays a few thousand points"
        )]
        {
            hit.amount = (f64::from(hit.amount) * scale).round() as u32;
        }
        // The ceiling and the damage rate of a hit on a mob hold for a hit on a player too: a
        // weapon's and an ability's ([`SimWorld::checked_hit`]).
        hit.amount = self.checked_hit(
            entity,
            target,
            (&attack, self.combat.min_attack_interval_ms),
            (hit.amount, rated),
            now_ms,
        );
        let stability = self.hand_weapon(target_entity).block_stability;
        // A player's hit on a player shakes it by the row's base `PowerLevel` and `HitStun`
        // (Inferred: the client reads the base column for a target that is no creature, as it
        // does for a creature's hit on a player; no PvP reaction was captured), and its block
        // takes the attacker weapon's block stamina as a creature's hit does.
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a block stamina of a few dozen points and a stagger of a few hundred"
        )]
        let style = MobHitStyle {
            tag,
            affix: row.affix,
            damage_scale: PLAIN_DAMAGE_FACTOR,
            block_stamina: row.block_stamina(&weapon, stability) as f32,
            row: Some(row_key),
            ranged: false,
            blockable: row.blockable,
            category: row.category,
            power_level: row.power_level,
            hit_stun: row.hit_stun,
            stagger: row.stagger(&weapon) as f32,
            breakout: row.stun_breakout as f32,
        };
        let Some((amount, guard)) = self.defend(
            target_entity,
            (target, number),
            (hit.amount, Some(row_key)),
            style.blow(),
            now_ms,
        ) else {
            return Ok(AttackOutcome::Missed);
        };
        hit.amount = amount;
        let outcome = self
            .apply_hit_with(target, number, hit.amount, 0, now_ms, Some(&style))
            .ok_or(AttackRefusal::TargetDead)?;
        self.player_hit_effects_taken(target_entity, number, Some(row_key), hit.amount);
        self.shake(
            target_entity,
            number,
            (
                Blow {
                    critical: crit,
                    ..style.blow()
                },
                guard,
            ),
            Some(&outcome),
            now_ms,
        );
        let killed = matches!(outcome, AttackOutcome::Killed { .. });
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.combat.hit(now_ms, killed);
        }
        self.duel_hit(number, target);
        let triggers: Vec<Trigger> = [
            Some(Trigger::Hit),
            hit.crit.then_some(Trigger::Crit),
            killed.then_some(Trigger::Kill),
            killed.then_some(Trigger::Executed),
        ]
        .into_iter()
        .flatten()
        .collect();
        self.run_passives(
            (entity, target),
            &triggers,
            (Some(row_key), hit.amount),
            now_ms,
        );
        self.run_passives(
            (target_entity, number),
            &taken_triggers,
            (Some(row_key), hit.amount),
            now_ms,
        );
        let item = DamageItem {
            tag,
            amount: amount_of(hit.amount),
            scale: (1.0 - armor_share) as f32,
        };
        self.send_reliable(
            attacker.clone(),
            &ServerMessage::DamageDealt(DamageDealtMsg::melee(
                number, target, item, hit.crit, killed,
            )),
        );
        Ok(outcome)
    }

    /// As [`SimWorld::hit`]; the attack interval applies only when `pace` is paced (a second
    /// target of one swing is not a second attack), and a head shot does a crit's damage.
    pub(super) fn hit_paced(
        &mut self,
        attacker: &ConnectionRef,
        target: u64,
        damage_id: &str,
        reach_m: Option<f32>,
        pace: Pace,
        now_ms: u64,
    ) -> Result<AttackOutcome, AttackRefusal> {
        let paced = pace.paced;
        let entity = *self
            .by_connection
            .get(attacker)
            .ok_or(AttackRefusal::NotInWorld)?;
        let number = self
            .world
            .get::<Player>(entity)
            .ok_or(AttackRefusal::NotInWorld)?
            .number;
        let position = self
            .world
            .get::<Body>(entity)
            .ok_or(AttackRefusal::NotInWorld)?
            .motion
            .position();
        let vitals = *self
            .world
            .get::<Vitals>(entity)
            .ok_or(AttackRefusal::NotInWorld)?;
        if vitals.health.is_dead() {
            return Err(AttackRefusal::Dead);
        }
        if let Some(outcome) = self.structure_hit(entity, number, target, damage_id) {
            return outcome;
        }
        if let Some(outcome) = self.object_hit(attacker, number, target, damage_id, now_ms) {
            return outcome;
        }
        if let Some(outcome) = self.camp_hit((entity, number, attacker), target, damage_id, now_ms)
        {
            return outcome;
        }
        if self
            .mobs
            .tree(target)
            .is_some_and(|mind| mind.spares(number))
        {
            return Err(AttackRefusal::OwnSide);
        }
        if spawn_index(target).is_none() {
            let row = self
                .combat
                .data
                .attack(damage_id)
                .ok_or(AttackRefusal::NotWeaponAttack)?
                .clone();
            if paced {
                self.check_pace(entity, &vitals, now_ms)?;
            }
            let pvp = PvpStrike {
                entity,
                number,
                attacker,
                from: position,
                target,
                row: &row,
                reach_m,
                rated: pace.input,
            };
            return self.pvp_hit(pvp, now_ms);
        }
        let view = self
            .target_view(target)
            .ok_or(AttackRefusal::UnknownTarget)?;
        if view.dead {
            return Err(AttackRefusal::TargetDead);
        }
        if view.returning {
            return Err(AttackRefusal::Returning);
        }
        let row = self
            .combat
            .data
            .attack(damage_id)
            .ok_or(AttackRefusal::NotWeaponAttack)?
            .clone();
        if reach_m.is_some_and(|reach_m| view.position.horizontal_distance(position) > reach_m) {
            return Err(self.out_of_reach(entity, now_ms));
        }
        if paced {
            self.check_pace(entity, &vitals, now_ms)?;
        }
        // The weapon in the hand, else the config's; its gear score sets the armor share.
        let held = self.held_weapon(entity);
        let outcome = self.strike(
            Strike {
                entity,
                number,
                attacker,
                target,
                view: &view,
                held,
                row: &row,
                headshot: pace.headshot,
                volume: pace.volume,
                rated: pace.input,
                pull_to: pace.pull_to,
            },
            now_ms,
            |amount, crit, killed, scale| {
                let item = DamageItem {
                    tag: row.damage_type.unwrap_or(HIT_TAG),
                    amount,
                    scale,
                };
                DamageDealtMsg::melee(number, target, item, crit, killed)
            },
        )?;
        Ok(outcome)
    }

    /// The refusal of an attack of player `entity` at `now_ms` on a target out of reach, counted
    /// for its flag score.
    fn out_of_reach(&mut self, entity: Entity, now_ms: u64) -> AttackRefusal {
        self.note_suspect(
            entity,
            Suspect::AttackOutOfReach,
            || serde_json::Value::Null,
            now_ms,
        );
        AttackRefusal::OutOfReach
    }

    /// Refuses an attack of player `entity` at `now_ms` that comes sooner than the attack
    /// interval after the last one of `vitals`, and counts the refusal for its flag score.
    fn check_pace(
        &mut self,
        entity: Entity,
        vitals: &Vitals,
        now_ms: u64,
    ) -> Result<(), AttackRefusal> {
        let too_fast = vitals
            .last_attack_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < self.combat.min_attack_interval_ms);
        if !too_fast {
            return Ok(());
        }
        self.note_suspect(
            entity,
            Suspect::AttackTooFast,
            || serde_json::Value::Null,
            now_ms,
        );
        Err(AttackRefusal::TooFast)
    }

    /// Lands one hit of `strike` at `now_ms`: rolls the damage of its weapon (else the config's)
    /// and row against the target's level, applies it here or sends it to the target's sim, and
    /// tells the attacker with the message `dealt` makes of the amount, the crit, the kill and the
    /// share of the damage the armor let through. A mob that absorbs hits (Thorpe in his
    /// intermission) takes none. A mob of this sim whose block is up stops a blockable hit from
    /// its front ([`SimWorld::mob_blocks`]): its `BlockDamageMitigation` share of the hit goes
    /// (all of it in every retail row), the hit takes stamina from its guard, and the attacker
    /// gets the hit marked `Resisted` (retail: 3,315 of 4,586 such hits, 0 damage).
    fn strike(
        &mut self,
        strike: Strike<'_>,
        now_ms: u64,
        dealt: impl Fn(f32, bool, bool, f32) -> DamageDealtMsg,
    ) -> Result<AttackOutcome, AttackRefusal> {
        let Strike {
            entity,
            number,
            attacker,
            target,
            view,
            held,
            row,
            headshot,
            volume,
            rated,
            pull_to,
        } = strike;
        let weapon = held.map_or_else(|| self.bare_hands(entity), |(weapon, _)| weapon);
        let plain_share = held
            .zip(self.combat.data.level(view.level))
            .map_or(self.combat.armor_share, |((_, gear_score), level)| {
                armor_share(mob_armor(level, row.category), gear_score)
            });
        // The mob's rend effects lower its armor (`PhysicalArmor`, `ElementalArmor`).
        let rend = self.mob_effects.get(&target).map_or(1.0, |effects| {
            effects.armor_scale(
                &self.content.status_effects,
                row.category != DamageCategory::Elemental,
            )
        });
        let armor_share = rent_share(plain_share, rend, row.category);
        let tag = row.damage_type.unwrap_or(HIT_TAG);
        // The mob's vitals row takes more or less of the damage type (`WKN*`, `ABS*`).
        let vitals_share = view
            .vitals
            .and_then(|vitals| self.combat.data.mob_type(vitals))
            .map_or(1.0, |kind| kind.taken_share(tag));
        let row_key = RowKey::of(&row.table, &row.damage_id);
        let aim = HitAim {
            headshot: headshot && row.headshot,
            behind: row.backstab
                && self.stands_behind(entity, self.mobs.facing(target), view.position),
        };
        // The passives that the hit fires change its crit before the roll.
        let hit_triggers: Vec<Trigger> = std::iter::once(Trigger::Hit)
            .chain(aim.triggers())
            .collect();
        let mods = self.passive_hit_mods(entity, target, &hit_triggers, Some(row_key), now_ms);
        let (crit_chance, crit_multiplier) = self.player_crit(entity, &weapon);
        let (crit_chance, crit_multiplier) = (
            if aim.headshot || aim.behind {
                CERTAIN_CRIT
            } else {
                crit_chance + mods.crit_chance
            },
            crit_multiplier + mods.crit_damage,
        );
        let attack = PlayerAttack {
            base_damage: weapon.base_damage
                * held.map_or(1.0, |(_, gear_score)| weapon_damage_scale(gear_score)),
            coefficient: row.coefficient,
            scaling: self.damage_scaling(entity, &weapon),
            can_crit: row.can_crit,
            crit_chance,
            crit_multiplier,
        };
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.last_attack_ms = Some(now_ms);
        }
        if view.owner.is_none() && self.mobs.absorbing(target, now_ms) {
            if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                player.combat.hit(now_ms, false);
            }
            self.send_reliable(
                attacker.clone(),
                &ServerMessage::DamageDealt(DamageDealtMsg::absorbed(number, target)),
            );
            self.send_reliable(
                attacker.clone(),
                &ServerMessage::CombatEffect(CombatEffectMsg::DisplayImmuneText {
                    header: FacetHeader::of(nw_messages::facet::component::DAMAGE_RECEIVER, target),
                    attacker: facet_entity(number),
                }),
            );
            return Ok(AttackOutcome::Hit { target, amount: 0 });
        }
        let rolled_crit = attack.rolls_crit(&mut self.dice);
        // A head shot does a crit's damage without being a crit.
        let crit = rolled_crit && !aim.headshot;
        // The passives the hit fires add to the sum of its modifiers (a crit fires its own),
        // with the share of the attacker's equip load.
        let crit_mods = if crit {
            self.passive_hit_mods(entity, target, &[Trigger::Crit], Some(row_key), now_ms)
        } else {
            HitMods::default()
        };
        let modifier = self.equip_load_damage(entity)
            + mods.dealt_share_for(aim)
            + crit_mods.dealt_share_for(aim);
        let mut hit = player_hit(&attack, rolled_crit, modifier, armor_share);
        hit.crit = crit;
        let block = (view.owner.is_none() && row.blockable)
            .then(|| self.mob_blocks(entity, target))
            .flatten();
        let guard = block.and_then(|_| {
            // A few dozen stamina points.
            let loss = row.block_stamina(&weapon, NO_BLOCK_STABILITY) as f32;
            self.mobs.guard_hit(target, loss, now_ms)
        });
        if let Some(blocked) = block {
            tracing::debug!(
                mob = target,
                attacker = number,
                mitigation = blocked.mitigation,
                guard = ?guard,
                "mob block takes the hit"
            );
        }
        // A hit the block did not take lowers the stamina of a mob whose grit is on; a mob of
        // another sim takes it there ([`Hit::stagger_milli`]).
        // Stagger of about a hundred points.
        #[allow(
            clippy::cast_possible_truncation,
            reason = "stagger of about a hundred"
        )]
        let stagger = row.stagger(&weapon) as f32;
        if block.is_none() && view.owner.is_none() {
            self.grit_hit(target, number, stagger, now_ms);
        }
        // The status effects of the player and of the mob scale the hit (`Dmg*`, `Abs*`), and so
        // do the abilities the mob's effects equip.
        let mob_taken = if view.owner.is_none() {
            self.mob_taken_scale((target, entity), Some(row_key), now_ms)
        } else {
            1.0
        };
        let effects_scale = self.player_hit_scale(entity, target, tag) * mob_taken;
        let through = block.map_or(1.0, |guard| f64::from(1.0 - guard.mitigation));
        // A hit of a few thousand points.
        hit.amount =
            (f64::from(hit.amount) * vitals_share * effects_scale * through).round() as u32;
        hit.amount = self.checked_hit(
            entity,
            target,
            (&attack, self.combat.min_attack_interval_ms),
            (hit.amount, rated),
            now_ms,
        );
        let threat = row.threat.saturating_add(u64::from(hit.amount));
        let outcome = match &view.owner {
            None => self
                .apply_hit(target, number, hit.amount, threat, now_ms)
                .ok_or(AttackRefusal::TargetDead)?,
            Some(owner) => AttackOutcome::Remote(self.remote_hit(
                owner.clone(),
                (target, number),
                (hit.amount, threat),
                RemoteBlow::Player { stagger },
            )),
        };
        let killed = matches!(outcome, AttackOutcome::Killed { .. });
        // The hit fills the attacker's heart rune: the row's `AttackRuneCharge`, or
        // `AttackBlockedRuneCharge` when the mob's block takes it.
        let points = if block.is_some() {
            row.rune_charge.attack_blocked
        } else {
            row.rune_charge.attack
        };
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            // A charge of some points.
            #[allow(clippy::cast_possible_truncation, reason = "charge points up to 100")]
            player.abilities.charge.gain(points as f32);
        }
        if matches!(outcome, AttackOutcome::Hit { .. }) {
            if let Some(from) = self
                .world
                .get::<Body>(entity)
                .map(|body| body.motion.position())
            {
                let creature_type = self
                    .mobs
                    .vitals_of(target)
                    .and_then(|vitals| self.content.kill_rewards.creature_type(vitals));
                self.mob_timelines.hurt(
                    target,
                    from,
                    limiter_chain_count(creature_type),
                    row.creature_hit_stun,
                );
            }
            if view.owner.is_none() && block.is_none() {
                self.run_mob_hit_taken((target, entity), (Some(row_key), hit.amount), now_ms);
                self.player_hit_effects(target, number, row_key, hit.amount);
            }
            if view.owner.is_none() {
                let pull_m = row.pull.of_hit(block.is_some(), hit.crit);
                self.pull_mob(entity, target, pull_m, pull_to);
            }
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.combat.hit(now_ms, killed);
        }
        let triggers: Vec<Trigger> = [
            Some(Trigger::Hit),
            hit.crit.then_some(Trigger::Crit),
            killed.then_some(Trigger::Kill),
            killed.then_some(Trigger::Executed),
            block.map(|_| Trigger::BlockedHit),
            (guard == Some(GuardHit::Broken)).then_some(Trigger::TargetBlockBreak),
        ]
        .into_iter()
        .flatten()
        .chain(aim.triggers())
        .collect();
        self.run_passives(
            (entity, target),
            &triggers,
            (Some(row_key), hit.amount),
            now_ms,
        );
        let message = dealt(
            amount_of(hit.amount),
            hit.crit,
            killed,
            ((1.0 - armor_share) * vitals_share) as f32,
        );
        let message = if block.is_some() {
            message.resisted()
        } else {
            message
        };
        let message = if aim.headshot {
            message.headshot()
        } else {
            message
        };
        // A head shot names the volume it met only when that volume is a head shot one.
        let message = match volume {
            Some(volume) if !aim.headshot || volume.headshot => message.on_volume(volume.name_crc),
            _ => message,
        };
        self.send_reliable(attacker.clone(), &ServerMessage::DamageDealt(message));
        Ok(outcome)
    }

    /// Mob `mob` of this sim goes up to `metres` over the floor toward `centre`, the centre of
    /// the spell area that pulled it, and stops there; with no `centre`, toward player `entity`
    /// that pulled it, and stops where its body meets the player's
    /// ([`nw_content::combat::PullRow`]). Inferred: a pull does not carry a mob through its
    /// puller (Reap's pulls end a metre or less in front of the player from the far end of its
    /// pull capsule), and an area's pull gathers its mobs at its centre (the Gravity Well
    /// vortex's `GreatAxe_GravityWell_Vortex`, 7 m in a 4 m area).
    fn pull_mob(&mut self, entity: Entity, mob: u64, metres: f64, centre: Option<Position>) {
        if metres <= 0.0 {
            return;
        }
        let Some(at) = self.mobs.get(mob).map(|state| state.position) else {
            return;
        };
        let (to, room_m) = match centre {
            Some(centre) => (centre, at.horizontal_distance(centre)),
            None => {
                let Some(to) = self
                    .world
                    .get::<Body>(entity)
                    .map(|body| body.motion.position())
                else {
                    return;
                };
                let capsule = self.mobs.capsule(mob);
                let touch_m = PLAYER_CAPSULE.radius_m + capsule.radius_m;
                let near = capsule.nearest(self.mobs.body_centre(mob, at), to);
                (to, near.horizontal_distance(to) - touch_m)
            }
        };
        // A pull of a few metres.
        #[allow(clippy::cast_possible_truncation, reason = "a pull of a few metres")]
        let pull_m = (metres as f32).min(room_m);
        if pull_m <= 0.0 {
            return;
        }
        let landed = self.mobs.pull(mob, to, pull_m, &*self.mob_ground);
        tracing::debug!(mob, metres = pull_m, ?landed, "mob pulled");
    }

    /// Whether player `entity` stands behind a body at `at` facing `facing` ([`HitSide::of`];
    /// an Unknown facing, as of a mob of another sim: not from behind).
    fn stands_behind(&self, entity: Entity, facing: Option<f32>, at: Position) -> bool {
        self.world
            .get::<Body>(entity)
            .is_some_and(|body| HitSide::of(at, facing, body.motion.position()) == HitSide::Back)
    }

    /// The guard stamina of mob `mob` of this sim in whole segments of its guard's max
    /// ([`nw_messages::stamina_segments`]), when it has a guard: its card and its states carry
    /// it as ALC child 44, from which the client draws the guard bar.
    pub(super) fn guard_segments(&self, mob: u64) -> Option<u8> {
        let guard = self.mobs.guard(mob)?;
        let stamina = self.mobs.guard_stamina(mob)?;
        Some(nw_messages::stamina_segments(stamina, guard.stamina_max))
    }

    /// The guard of mob `mob` of this sim when its block is up and stops some of a hit
    /// ([`MobGuard::blocks`]), and player `entity` stands in front of it (Inferred: the half in
    /// front of its facing; retail let 1,243 hits through raised mob blocks, and which side
    /// they came from is Unknown).
    fn mob_blocks(&self, entity: Entity, mob: u64) -> Option<MobGuard> {
        if !self.mobs.blocking(mob) {
            return None;
        }
        let guard = self.mobs.guard(mob).filter(MobGuard::blocks)?;
        let from = self.world.get::<Body>(entity)?.motion.position();
        let at = self.mobs.get(mob)?.position;
        let yaw = self.mobs.facing(mob)?;
        let (forward_x, forward_y) = (-yaw.sin(), yaw.cos());
        let in_front = forward_x * (from.x - at.x) + forward_y * (from.y - at.y) >= 0.0;
        in_front.then_some(guard)
    }

    /// The player of `shooter` fires the spread shot `request` at `now_ms` with the spread-shot
    /// weapon it wears (ranged note): the answer goes to the shooter at once, then each pellet that
    /// hit a living mob in range lands as one hit. Retail trusts the targets the client names. The
    /// answer names the radb shot of the clip the client fired ([`BasicAttack::ranged_attack`]):
    /// an Azoth Shrapnel Blast's while its strike plays, as its strike picked it by the upgrades
    /// the player holds ([`Vitals::shrapnel_blast`]); else the primary shot clip's whose
    /// condition holds ([`PrimaryShotFacts`]: the Nine effect by the pellets, the aim by the
    /// script runner's tags, the target lock by the newest input). The pellets reach as far as
    /// that clip's shot.
    pub fn spreadshot(
        &mut self,
        shooter: &ConnectionRef,
        request: &SpreadshotRequestMsg,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let refused = |refusal| vec![Err(refusal)];
        let Some(entity) = self.by_connection.get(shooter).copied() else {
            return refused(AttackRefusal::NotInWorld);
        };
        let (Some(player), Some(body), Some(vitals)) = (
            self.world.get::<Player>(entity),
            self.world.get::<Body>(entity),
            self.world.get::<Vitals>(entity),
        ) else {
            return refused(AttackRefusal::NotInWorld);
        };
        if vitals.health.is_dead() {
            return refused(AttackRefusal::Dead);
        }
        let last_shot_frame = vitals.last_shot_frame;
        let target_locked = vitals.target_locked;
        let shrapnel_blast = vitals.shrapnel_blast;
        let number = player.number;
        let position = body.motion.position();
        let data = Arc::clone(&self.combat.data);
        let Some(player) = self.world.get::<Player>(entity) else {
            return refused(AttackRefusal::NotInWorld);
        };
        let held = player.gear.as_ref().and_then(|gear| {
            let (item, gear_score) = gear.main_weapon()?;
            let weapon = *data.weapon_of_item(item)?;
            weapon.spread_shot.then_some((weapon, gear_score))
        });
        // The client's frame time as the script runner took it: the gap counts its frames.
        let frame_s = player.slayer.newest_frame_s();
        let Some(held) = held else {
            return refused(AttackRefusal::NotWeaponAttack);
        };
        // The fired clip's damage row, range and radb shot (the answer's config), and the fewest
        // records from the primary shot before. A blast: its clips' row and the shot of the clip
        // its strike picked ([`Vitals::shrapnel_blast`]); its ability's cooldown spaces the
        // blasts, and the primary shot's gap does not hold it (retail: 291 of 700 blasts came
        // less than 23 records after a primary shot, the soonest 5). A primary shot: the clip
        // whose condition holds for the request's facts ([`PrimaryShotFacts`]; the plain hip
        // clip fires `BlunderbussPrimaryFire_Spread`, 14 m, with `Blunderbuss_Primary_Attack`),
        // and the hip fire's next attack's start in the client's frames ([`shot_records`]).
        let shot = match shrapnel_blast {
            Some(blast) => data
                .attack(SHRAPNEL_DAMAGE_ROW)
                .map(|row| (row, blast.range_m, blast.config, None)),
            None => data.stance(held.0.stance).and_then(|stance| {
                let facts = PrimaryShotFacts {
                    tags: player.slayer.cage_tags(),
                    nine: request.pellets.len() == EIGHT_PELLETS,
                    lock: target_locked,
                };
                let fired = facts.fired(stance)?;
                let AttackHit::HitScan { range_m, .. } = fired.hit else {
                    return None;
                };
                Some((
                    data.attack(&fired.damage_row)?,
                    range_m,
                    fired.ranged_attack?,
                    Some(shot_records(stance.attack(AttackKind::Light)?, frame_s)),
                ))
            }),
        };
        let Some((row, range_m, config, fewest_records)) = shot else {
            return refused(AttackRefusal::NotWeaponAttack);
        };
        if let Some(fewest) = fewest_records
            && last_shot_frame
                .is_some_and(|last| u64::from(request.frame.wrapping_sub(last)) < fewest)
        {
            self.note_suspect(
                entity,
                Suspect::AttackTooFast,
                || serde_json::Value::Null,
                now_ms,
            );
            return refused(AttackRefusal::TooFast);
        }
        let fired = self
            .world
            .get_mut::<Player>(entity)
            .and_then(|mut player| Some(player.gear.as_mut()?.fire(now_ms)))
            .unwrap_or(false);
        if !fired {
            return refused(AttackRefusal::NoAmmo);
        }
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            // The blast fired its one shot; the next primary shot counts from a primary shot.
            if shrapnel_blast.is_some() {
                vitals.shrapnel_blast = None;
            } else {
                vitals.last_shot_frame = Some(request.frame);
            }
        }
        // The shooter and every player that sees it get the shot (Observed: retail's 2570 is in
        // 104 ledgers, its request 2719 in 25: the others are remote shooters' shots). The server
        // makes no projectile entity for a spread shot: a primary shot's radb shots are hit
        // scans; whether retail makes entities for a blast's (`m_isHitScan` 0) is Unknown.
        let processed = ServerMessage::SpreadshotProcessed(SpreadshotProcessedMsg {
            request: request.clone(),
            damage: lowercase_crc32(&row.damage_id),
            config,
        });
        let viewers: Vec<ConnectionRef> = self
            .players_within(position, self.settings.interest_radius_m)
            .into_iter()
            .filter_map(|viewer| Some(self.world.get::<Player>(viewer)?.connection.clone()))
            .filter(|connection| connection != shooter)
            .collect();
        self.send_reliable(shooter.clone(), &processed);
        for viewer in viewers {
            self.send_reliable(viewer, &processed);
        }
        let mut results =
            self.pellets_on_objects(shooter, request, (&row.damage_id, range_m), now_ms);
        let on_mobs: Vec<Result<AttackOutcome, AttackRefusal>> = request
            .pellet_targets()
            .into_iter()
            .map(|target| {
                if spawn_index(target).is_none() {
                    return Err(AttackRefusal::UnknownTarget);
                }
                let view = self
                    .target_view(target)
                    .ok_or(AttackRefusal::UnknownTarget)?;
                if view.dead {
                    return Err(AttackRefusal::TargetDead);
                }
                if view.returning {
                    return Err(AttackRefusal::Returning);
                }
                if view.position.horizontal_distance(position) > range_m {
                    return Err(self.out_of_reach(entity, now_ms));
                }
                self.strike(
                    Strike {
                        entity,
                        number,
                        attacker: shooter,
                        target,
                        view: &view,
                        held: Some(held),
                        row,
                        headshot: false,
                        volume: None,
                        rated: true,
                        pull_to: None,
                    },
                    now_ms,
                    |amount, crit, killed, scale| {
                        DamageDealtMsg::pellet(number, target, amount, scale, crit, killed)
                    },
                )
            })
            .collect();
        results.extend(on_mobs);
        results
    }

    /// The hit and death messages since the last call.
    pub fn take_messages(&mut self) -> Vec<Outgoing> {
        std::mem::take(&mut self.combat_messages)
    }

    /// Queues `message` for `connection`, reliable on the message channel.
    pub(super) fn send_reliable(&mut self, connection: ConnectionRef, message: &ServerMessage) {
        match message.envelope() {
            Ok(envelope) => self.combat_messages.push(Outgoing {
                connection,
                channel: MESSAGE_CHANNEL,
                reliable: true,
                envelopes: vec![envelope],
            }),
            Err(error) => tracing::error!(%error, "combat message not encoded"),
        }
    }

    /// Uses the quick slot items whose press is due at `now_ms`, at server time `server_ms` (ms
    /// since 2000-01-01).
    pub(super) fn drink_due(&mut self, now_ms: u64, server_ms: u64) {
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.drinks)
            .into_iter()
            .partition(|(_, _, at)| now_ms >= *at);
        self.drinks = later;
        for (number, quick_slot, _) in due {
            self.drink(number, quick_slot, now_ms, server_ms);
        }
    }

    /// The player `number` uses the item of its quick slot `quick_slot` (a paperdoll slot,
    /// [`slot::QUICK_SLOTS`]) at `now_ms`. A healing potion is
    /// drunk unless the slot is empty, holds a disabled item (`javelin.disabled-item-classes`),
    /// or the item's cooldown runs (xp-potion-exit note, section 2.5): one less in the slot, the
    /// cooldown, the heal (`health` + `health share` x max, at most to the max) and the heal's
    /// visual script, without a heal number (retail `newchar-linux-2026-09-12`: the 608 at
    /// 517.215 s and the health 548.35 to 865.59 at 517.231 s, no 4298 in the whole ledger; a
    /// 4298 tells a healer of another player). Another consumable (food: live 2026-10-29, the
    /// light ration gave no buff from the quick slot) is used as from the bag
    /// ([`SimWorld::consume`]).
    fn drink(&mut self, number: u64, quick_slot: u32, now_ms: u64, server_ms: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let worn = self
            .world
            .get::<Player>(entity)
            .and_then(|player| player.gear.as_ref()?.worn_item(quick_slot))
            .map(str::to_owned);
        // Food and other consumables that do not heal at once take effect as a use from the bag.
        if let Some(item) = worn
            && self.combat.data.heal_of_item(&item).is_none()
        {
            self.consume(
                entity,
                number,
                &item,
                super::item_calls::UsedFrom::Worn(quick_slot),
                now_ms,
            );
            return;
        }
        let data = Arc::clone(&self.combat.data);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let player = &mut *player;
        let Some(gear) = player.gear.as_mut() else {
            tracing::debug!(player = number, "drink: no gear");
            return;
        };
        let Some(item) = gear.worn_item(quick_slot).map(str::to_owned) else {
            tracing::debug!(
                player = number,
                quick_slot,
                "drink: the quick slot is empty"
            );
            return;
        };
        if self.content.is_item_disabled(&item) {
            tracing::debug!(player = number, item, "drink: the item's class is disabled");
            return;
        }
        let Some(heal) = data.heal_of_item(&item) else {
            tracing::debug!(player = number, item, "drink: the item does not heal");
            return;
        };
        let now_us = server_ms.saturating_mul(US_PER_MS);
        let cooldown = Some((heal.cooldown_id.as_str(), heal.cooldown_s));
        let held = super::item_calls::held_of_cooldown(
            &self.content.item_rules,
            Some(&*gear),
            &heal.cooldown_id,
        );
        if !super::item_calls::start_cooldown(&mut player.cooldowns, &item, cooldown, &held, now_us)
        {
            tracing::debug!(player = number, item, "drink: the cooldown runs");
            return;
        }
        gear.use_one(quick_slot, ItemReason::Use);
        player.cooldowns_changed = true;
        let connection = player.connection.clone();
        // The held `HealMod`s and `ConsumableHealMod`s scale the potion (disease: less).
        let heal_scale = player
            .status_effects
            .heal_scale(&self.content.status_effects, true);
        let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
            return;
        };
        let max = f64::from(vitals.health.max());
        // The heal fits a `u32`: it is below the max health and a flat amount.
        let amount = ((heal.health + heal.health_share * max) * heal_scale).round() as u32;
        let healed = vitals.health.heal(amount);
        tracing::debug!(player = number, item, amount, healed, "drink");
        self.send_reliable(
            connection,
            &ServerMessage::AdjustFxScripts(AdjustFxScriptsMsg::on(number, HEAL_SCRIPT)),
        );
        self.run_own_passives(
            entity,
            (Trigger::UsedConsumable, EventCause::used(&item)),
            now_ms,
        );
    }

    /// The dead player of `connection` lives again with full health, when `min_respawn_ms` have
    /// passed since its death (M6-B spec section 8.2), at a respawn place, never where it died
    /// (respawn note, 2026-09-18: retail moved its three open-world deaths 305 to 541 m): in the
    /// tutorial at the start of its newest fight ([`Tutorial::respawn_at`]); in the open world
    /// at the respawn point `point` its client chose, else at the known point nearest its death
    /// ([`nw_content::respawn_points`]). In the open world a public point farther than
    /// [`RESPAWN_REACH_M`] from the death place is not taken: the player comes back at the point
    /// nearest its death, and the try counts for its flag score. No mob keeps it as a target, a respawn point is walked
    /// floor, and the body falls from its new place to the floor it finds (in the tutorial after
    /// the move into the water: into the sea). Gives where it came back.
    ///
    /// # Errors
    ///
    /// Returns [`RespawnRefusal`] when there is no player, it is alive, or it died too recently.
    pub fn request_respawn(
        &mut self,
        connection: &ConnectionRef,
        point: Option<u64>,
        now_ms: u64,
    ) -> Result<Position, RespawnRefusal> {
        if self.in_arena_match() {
            return Err(RespawnRefusal::InArenaMatch);
        }
        let min_ms = self.combat.min_respawn_ms;
        let entity = self
            .by_connection
            .get(connection)
            .copied()
            .ok_or(RespawnRefusal::NotInWorld)?;
        let vitals = self
            .world
            .get::<Vitals>(entity)
            .ok_or(RespawnRefusal::NotInWorld)?;
        let since = vitals.dead_since_ms.ok_or(RespawnRefusal::NotDead)?;
        if now_ms.saturating_sub(since) < min_ms {
            return Err(RespawnRefusal::TooSoon);
        }
        // In a war's instance the dead respawn at their side's place at a wave
        // ([`super::war_fight`]); in an Outpost Rush match at their team's spot
        // ([`super::outpost_rush`]).
        let war_place = match self.outpost_rush_respawn(entity) {
            Some(spot) => Some(spot),
            None => self.war_respawn(entity, now_ms)?,
        };
        let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
            return Err(RespawnRefusal::NotInWorld);
        };
        vitals.health.refill();
        vitals.dead_since_ms = None;
        let number = self
            .world
            .get::<Player>(entity)
            .map(|player| player.number)
            .ok_or(RespawnRefusal::NotInWorld)?;
        let died_at = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
            .ok_or(RespawnRefusal::NotInWorld)?;
        let to = if let Some(at) = war_place {
            at
        } else if self.is_tutorial() {
            self.tutorials
                .get(&number)
                .map_or(TUTORIAL_START, Tutorial::respawn_at)
        } else if let Some(at) = self.dungeon_respawn(entity) {
            at
        } else {
            // A point no capture shows is a capital of the level: an inn or a respawn camp the
            // player bound (travel study: retail's 1938 named the bound ids).
            let public = point.and_then(|point| {
                respawn_point(point).or_else(|| self.content.travel.spawn_point(point))
            });
            let out_of_reach = !self.instance_sim
                && public.is_some_and(|[x, y, _]| {
                    died_at.horizontal_distance(Position { x, y, z: died_at.z }) > RESPAWN_REACH_M
                });
            if out_of_reach {
                self.note_suspect(
                    entity,
                    Suspect::FarRespawn,
                    || serde_json::json!({ "point": point, "at": public }),
                    now_ms,
                );
            }
            let at = public
                .filter(|_| !out_of_reach)
                .or_else(|| {
                    point
                        .filter(|_| public.is_none())
                        .and_then(|point| self.own_spawn_point(entity, point, died_at))
                })
                .unwrap_or_else(|| nearest_respawn_point([died_at.x, died_at.y, died_at.z]));
            let at = Position {
                x: at[0],
                y: at[1],
                z: at[2],
            };
            // A respawn point stands on a floor. The tutorial's respawn places are not all
            // floors: the one after the move into the water is in the air over the sea.
            self.walked_floor.walked(at);
            at
        };
        self.mobs.forget(number);
        self.scripted_swings.retain(|swing| swing.target != number);
        self.place_player(entity, to, None, Placement::Drop, now_ms);
        Ok(to)
    }

    /// Keeps whether the player holds block, starts a dodge roll on a new press of the dodge key
    /// and a quick slot use on a new press of a quick slot key (the first, newest record), then
    /// reads the attacks (a press and its release) in the records of `records` not read before,
    /// oldest first, with the stance of the weapon the attack key uses: a release picks the light or
    /// heavy attack by the hold, a hold to the charge starts the charged attack
    /// ([`Stance::released`]); a bow or a gun fires the shots its script runner fired
    /// ([`super::abilities::AbilityRun::take_shots`]), not attacks of its keys. The first
    /// attack starts ([`SimWorld::player_swings_due`] lands it; the script runner's cast lands
    /// a shot that the spell of its action is:
    /// [`nw_sim_core::cage_runner::CageRunner::is_spell_shot`]); the others of the same message
    /// are [`AttackRefusal::TooFast`], which this returns.
    /// The counter of the newest record carries over to the next message. Nothing for a
    /// connection without a player. A charge that plays after the newest record holds the
    /// body's movement keys ([`SimWorld::hold_body_in_charge`]).
    pub fn attack_input(
        &mut self,
        connection: &ConnectionRef,
        records: &[InputRecord],
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let outcomes = self.read_attack_input(connection, records, now_ms);
        self.hold_body_in_charge(connection, now_ms);
        outcomes
    }

    /// The body of the player of `connection` stands in the charge its attack key plays
    /// ([`AttackKeys::charge_play`], [`TrackedBody::start_charge`]) from the charge's start on,
    /// and its keys move it again once no charge plays.
    fn hold_body_in_charge(&mut self, connection: &ConnectionRef, now_ms: u64) {
        let Some(entity) = self.by_connection.get(connection).copied() else {
            return;
        };
        let Some(charge_play) = self
            .world
            .get::<Vitals>(entity)
            .map(|vitals| vitals.keys.charge_play())
        else {
            return;
        };
        let Some(at) = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
        else {
            return;
        };
        let root = match charge_play {
            ChargePlay::Plays { step, .. } => {
                let data = Arc::clone(&self.combat.data);
                let (_, stance) = self.key_stance(&data, entity);
                stance
                    .and_then(|stance| stance.step_charge_motion(step))
                    .cloned()
            }
            ChargePlay::None | ChargePlay::Waits => None,
        };
        let characters = self.character_bodies_near(at);
        let level = Arc::clone(&self.ground);
        let sea_level_m = self.settings.ocean_level_m;
        let moved_to = {
            let Some(mut player) = self.world.get_mut::<Player>(entity) else {
                return;
            };
            match charge_play {
                ChargePlay::None => player.tracked.end_charge(),
                ChargePlay::Waits => {}
                ChargePlay::Plays { played_ms, .. } => {
                    let with_solids = player
                        .solids
                        .clone()
                        .map(|solids| LevelGround::new(&*level, solids));
                    let level: &dyn Ground = match &with_solids {
                        Some(ground) => ground,
                        None => &*level,
                    };
                    let ground = AmongCharacters {
                        ground: level,
                        characters: &characters,
                        player_height_m: player.tracked.capsule_shape().height_m(),
                    };
                    #[allow(clippy::cast_precision_loss, reason = "a charge of a few seconds")]
                    let since_ms = played_ms as f32;
                    player
                        .tracked
                        .start_charge(root.as_ref(), since_ms, &ground, sea_level_m);
                }
            }
            player.tracked.position()
        };
        if moved_to != at
            && let Err(refusal) = self.move_to(connection, moved_to, now_ms)
        {
            tracing::debug!(?refusal, "charge hold move refused");
        }
    }
    /// How the attack key of `entity` fires and the stance it attacks with: the stance of the
    /// weapon in the hand (none for a spread-shot weapon, whose shots come through their own
    /// request, [`KeyFire::SpreadShot`]), else of the bare hands; the stance's variant of a
    /// stance effect the player holds.
    fn key_stance<'d>(
        &self,
        data: &'d CombatData,
        entity: Entity,
    ) -> (KeyFire, Option<&'d Stance>) {
        let held = self.held_weapon(entity).map(|(weapon, _)| weapon);
        let fire = KeyFire::of(data, held.as_ref());
        let stance = if fire == KeyFire::SpreadShot {
            None
        } else {
            held.map_or_else(
                || self.bare_stance(data, entity),
                |weapon| data.stance(weapon.stance),
            )
        };
        // A stance effect the player holds (the great sword's `Greatsword_Stance_Offense`)
        // gives the stance's variant: its own attacks and charge times.
        let stance = stance.map(|stance| {
            let effects = self
                .world
                .get::<Player>(entity)
                .map(|player| &player.status_effects);
            stance.with_effects(|effect| {
                effects.is_some_and(|effects| effects.holds(lowercase_crc32(effect)))
            })
        });
        (fire, stance)
    }

    /// Reads the attack keys of one input message ([`SimWorld::attack_input`]).
    fn read_attack_input(
        &mut self,
        connection: &ConnectionRef,
        records: &[InputRecord],
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let Some(entity) = self.by_connection.get(connection).copied() else {
            return Vec::new();
        };
        let Some(number) = self.world.get::<Player>(entity).map(|player| player.number) else {
            return Vec::new();
        };
        // The shots and swings the runner fired since the last message
        // ([`super::abilities::FiredShot`]) and the fragments its full-body layer started
        // ([`RunnerAttack`]), taken every message: a start whose record this message does not
        // read (an attack key held by the fishing pole or a song) makes no attack later.
        let (fired, swung, body_starts) = self
            .world
            .get_mut::<Player>(entity)
            .map(|mut player| {
                (
                    player.abilities.take_shots(),
                    player.abilities.take_swings(),
                    player.slayer.take_body_starts(),
                )
            })
            .unwrap_or_default();
        let swimming = self.world.get::<Body>(entity).is_some_and(|body| {
            body.motion.position().z <= self.settings.ocean_level_m + SWIM_HEIGHT_M
        });
        self.end_free_reaction(entity, now_ms);
        if let Some(newest) = records.first() {
            self.stamina_input(entity, number, newest, swimming, now_ms);
        }
        if !self.player_control(entity).may_fight() {
            tracing::debug!(player = number, "attack keys while stunned");
            if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity)
                && vitals.reaction.is_some()
            {
                // A hit reaction's records start nothing, and they are not read again once it
                // lets the keys go (Observed, newchar 2026-09-18: the presses of records 7688
                // and 7693 in the great sword's `2960` started nothing; the press in its end
                // record 7699 started the press start).
                for record in records.iter().rev() {
                    vitals.keys.note_down(record);
                }
                vitals.input_counter = records
                    .first()
                    .map(|newest| newest.u16_after_mask)
                    .or(vitals.input_counter);
                vitals.drop_attack_keys();
            }
            return Vec::new();
        }
        let data = Arc::clone(&self.combat.data);
        let (fire, stance) = self.key_stance(&data, entity);
        let held = self.held_weapon(entity).map(|(weapon, _)| weapon);
        let spread = fire == KeyFire::SpreadShot;
        let shoots_as_seen = fire == KeyFire::SeenShots;
        let right_click = RightClick::of(self.hand_stance(entity));
        let ability_owns_attack = self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.slayer.cage_state().plays_ability_step());
        // A melee stance's basic attacks start where the action lists started them
        // ([`RunnerAttack`]). A stance that shoots its basic attacks keeps the keys' start
        // ([`AttackKeys::record`]): the pistol's attacks name no fragment
        // ([`Stance::attack_of_fragment`]), and no lunge waits on a shot.
        let runner_starts = fire == KeyFire::Attacks && stance.is_some_and(Self::swings);
        // The basic attacks the action lists started: the records of this message ran them
        // ([`SimWorld::move_from_input`]).
        let lead = self.settings.own_state_lead;
        let runner_attacks: Vec<RunnerAttack> = stance
            .filter(|_| runner_starts)
            .map(|stance| {
                body_starts
                    .iter()
                    .filter_map(|start| RunnerAttack::of(start, stance, lead))
                    .collect()
            })
            .unwrap_or_default();
        let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
            return Vec::new();
        };
        // The client sends the newest record first, then older copies with fewer fields (swing
        // note: counters 7290, 7289, 7288); each record counts once, oldest first, at its own
        // time: one record time before the newer one. An attack is a press and its release, or a
        // hold to the charge, of a combo step.
        let mut attacks: Vec<KeyAttack> = Vec::new();
        // A new press of the attack key, which draws a sheathed weapon (`Gear::draw_to_attack`).
        let mut attack_pressed = false;
        // A new press of the right-click of the weapon to draw (the block key, or the aim key of
        // a weapon that aims: [`RightClick::of`]), which draws a sheathed weapon as the attack key
        // does. Observed in 400 retail ledgers: of 1,052 block presses with every main-hand
        // option sheathed, 487 started the weapon's block or aim within 0.8 s (median 36 ms), and
        // the aims drew the weapon (median 34 ms). Ours started nothing, and the other players
        // saw no block (live 2026-11-18). The other key draws nothing: live 2026-12-16, with
        // block bound apart from aim, the aim key drew a sheathed sword and shield with no
        // block action, so the hand held no weapon stance and the next block played the wrong
        // animation.
        let mut right_click_pressed = false;
        let newest_counter = records.first().map(|record| record.u16_after_mask);
        let record_ms_of = |counter: u16| record_ms(now_ms, newest_counter, counter);
        // A record without a frame time has the newer record's ([`crate::camera::record_views`]).
        let views = crate::camera::record_views(records);
        for (record, view) in records.iter().zip(views).rev() {
            let counter = record.u16_after_mask;
            if vitals
                .input_counter
                .is_some_and(|last| !counter_is_newer(counter, last))
            {
                continue;
            }
            vitals.input_counter = Some(counter);
            let pressed = vitals.keys.pressed_in(record);
            attack_pressed |= pressed;
            right_click_pressed |= vitals.keys.right_click_pressed_in(record, right_click);
            let record_ms = record_ms_of(counter);
            let share = record_share(view.frame_s());
            if ability_owns_attack {
                // An active weapon ability owns the attack key (e.g. left-click confirming
                // Sacred Ground, Light's Embrace, or Ice Storm): do not start a basic attack
                // charge from the confirm click (live 2026-12-04 `live-20261204h` 22:11:06 and
                // 22:11:31 UTC: confirm clicks also fired `LifeStaff_PrimaryAttackC1` / `L1=933`).
                vitals.keys.note_down(record);
                vitals.drop_attack_keys();
                continue;
            }
            if names_answered_charge(data.player_sequences(), record) {
                vitals.keys.name_charge();
            }
            let key_attack =
                vitals
                    .keys
                    .read(fire, stance, record, (record_ms, share), attacks.is_empty());
            // A stance that aims, aimed in the record, shoots its aimed shot by the keys
            // ([`AttackKeys::aimed_record`]): no fragment of the lists names an aimed shot
            // ([`Stance::attack_of_fragment`]).
            let aimed = stance.is_some_and(|stance| stance.aimed.is_some()) && record.aim_held();
            let attack = if runner_starts && !aimed {
                // The stance's attack starts in the record its action lists started it in, and
                // counts that record's whole frame ([`RunnerAttack`], [`hit_start_ms`]).
                runner_attacks
                    .iter()
                    .find(|attack| attack.record == counter)
                    .map(|attack| {
                        let started_ms =
                            hit_start_ms(record_ms, clock_ms(frame_us(attack.frame_s)));
                        let pressed_ms = vitals.keys.runner_started(
                            (attack.step, attack.kind),
                            (counter, record_ms),
                            started_ms,
                        );
                        tracing::debug!(
                            player = number,
                            counter,
                            step = attack.step,
                            kind = ?attack.kind,
                            started_ms,
                            "runner starts attack"
                        );
                        KeyAttack {
                            step: attack.step,
                            kind: attack.kind,
                            started_ms,
                            pressed_ms,
                        }
                    })
            } else {
                // A key attack's fragment starts in this record (an aimed shot that waits for its
                // gap, [`AIMED_SHOT_GAP_MS`], at its own later start) and counts the whole frame
                // of its start record, as the runner's fragments do: its windows count from the
                // start of that frame ([`hit_start_ms`]; retail basic melee hits, findings 6.17
                // of `2026-12-03-cage-engine.md`).
                key_attack.map(|attack| KeyAttack {
                    started_ms: hit_start_ms(
                        attack.started_ms.max(record_ms),
                        clock_ms(frame_us(view.frame_s())),
                    ),
                    ..attack
                })
            };
            match attack {
                Some(attack) => attacks.push(attack),
                // A press or release that starts nothing: a press before the links of the attack
                // that plays, or a release with no charge (live 2026-11-12: light attacks of some
                // players started no swing, and the log could not show why).
                None if !shoots_as_seen && (pressed || record.attack_released()) => {
                    tracing::debug!(
                        player = number,
                        counter,
                        pressed,
                        released = record.attack_released(),
                        stance = stance.is_some(),
                        keys = ?vitals.keys,
                        "attack key starts no attack"
                    )
                }
                None => {}
            }
        }
        // The shots the runner fired start at their fragment's start: the time of the record
        // whose fragment fired them less the fragment's own time then ([`hit_start_ms`]). Each
        // plays the stance's shot of the fragment that fired it ([`Stance::fired_shot`]), else
        // that fragment's own hit ([`super::abilities::FiredShot::attack`]). A magic weapon's
        // stance has no melee row, so the melee swings its runner plays land here too (a Discord
        // report: only the void blade's first light attack hit). A bow's or a gun's melee swing
        // (`Bow_Gunbutt`, `Firearm_Gunbutt`) is left out: retail plays neither. The bow's action
        // never activates (`Not True`), the gun's only with no ammo while weapons need ammo
        // (`javelin.enable-ammoless-weapons` is on, [`super::abilities::CLIENT_SETTINGS_ON`]),
        // and no player of 1,252 retail ledgers started either sequence (2502, 3522, 4984) in
        // any slayer slot (sweep 2026-12-17).
        let fired = match fire {
            KeyFire::SeenShots if stance.is_some_and(KeyFire::casts_only) => {
                fired.into_iter().chain(swung).collect()
            }
            KeyFire::SeenShots => fired,
            KeyFire::Attacks | KeyFire::SpreadShot => Vec::new(),
        };
        for shot in &fired {
            let started_ms = hit_start_ms(
                record_ms_of(shot.record.wrapping_sub(self.settings.own_state_lead)),
                shot.fragment_elapsed_ms,
            );
            attacks.push(KeyAttack {
                step: 0,
                kind: RUNNER_SHOT_KIND,
                started_ms,
                pressed_ms: started_ms,
            });
        }
        let fired_attack = fired.into_iter().next().map(|shot| {
            stance
                .and_then(|stance| stance.fired_shot(&shot.attack))
                .unwrap_or(*shot.attack)
        });
        let lock_target = records.first().and_then(InputRecord::lock_target);
        if std::mem::replace(&mut vitals.lock_target, lock_target) != lock_target {
            tracing::info!(player = number, target = ?lock_target, "lock target");
        }
        // The runner reads the newest record's flags so too (`super::cage`: a left-out field of
        // the first record holds the cleared record's zero).
        vitals.target_locked = records
            .first()
            .is_some_and(|newest| record_target_lock(newest.bit_0.unwrap_or_default()));
        let time_ns = unix_ns(self.server_ms);
        if let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
        {
            if attack_pressed && gear.draw_to_attack(time_ns) {
                tracing::debug!(player = number, "weapon drawn to attack");
            } else if right_click_pressed && gear.draw_to_attack(time_ns) {
                tracing::debug!(player = number, "weapon drawn to block or aim");
            }
        }
        // Every attack of one message has the same receive time, so only the first can hit: the
        // others are too fast, and a client cannot make the loop search for targets per record.
        let Some(&KeyAttack {
            step,
            kind,
            started_ms,
            ..
        }) = attacks.first()
        else {
            return Vec::new();
        };
        if spread {
            // A spread-shot weapon's key fires through the shot request alone
            // ([`KeyFire::SpreadShot`]); the hand keeps the weapon.
            return Vec::new();
        }
        // With the aim key held, a stance that aims plays its aimed shot
        // ([`Stance::played`]); a seen shot ([`KeyFire::SeenShots`]) is the one its runner fired.
        let aiming = records.first().is_some_and(InputRecord::aim_held);
        let Some(attack) = fired_attack.or_else(|| {
            stance
                .and_then(|stance| stance.played(step, kind, aiming))
                .cloned()
        }) else {
            tracing::debug!(
                player = number,
                step,
                ?kind,
                "attack of a stance without it"
            );
            return vec![Err(AttackRefusal::NotWeaponAttack)];
        };
        if !spread && held.is_some_and(|weapon| weapon.max_loaded_ammo > 0) {
            // A weapon with loaded shots that fires through the server's attack (`MaxLoadedAmmo`
            // of a musket) takes one; with none loaded the attack is the client's reload, as
            // the spread-shot weapon's above.
            let fired = self
                .world
                .get_mut::<Player>(entity)
                .and_then(|mut player| Some(player.gear.as_mut()?.fire(now_ms)))
                .unwrap_or(false);
            if !fired {
                tracing::debug!(player = number, "attack with an empty weapon");
                return Vec::new();
            }
        }
        let (view, point, camera) = self
            .world
            .get::<Player>(entity)
            .map_or((None, None, None), |player| {
                (player.view, fresh_aim(player.aim, now_ms), player.camera)
            });
        let newest_view = records.first().and_then(|newest| newest.bit_6);
        let mut attack = attack;
        self.keep_held_shapes(entity, &mut attack);
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.attack_playing = Some(PlayingAttack::of(&attack, started_ms));
        }
        // The attack's root motion moves the body; its swing sweeps from where it started.
        let aim = Aim {
            facing: newest_view
                .map(|[yaw, _]| yaw)
                .or(view.map(|view| view.yaw)),
            pitch: newest_view
                .map(|[_, pitch]| pitch)
                .or(view.map(|view| view.pitch)),
            lock_target,
            point,
            camera,
        };
        let moved_from =
            self.start_body_attack(connection, entity, (&attack, aim), started_ms, now_ms);
        let start = moved_from.or_else(|| {
            self.world
                .get::<Body>(entity)
                .map(|body| body.motion.position())
        });
        let swing = PlayerSwing {
            attacker: connection.clone(),
            aim,
            kind: Some(kind),
            attack,
            started_ms,
            not_before_ms: now_ms,
            hits: Vec::new(),
            swept_ms: None,
            strike: None,
            cut_ms: None,
            start,
        };
        // The shot of a staff's cast is its spell's: the script runner casts the spell and the
        // spell's flight lands the hit. Observed (retail, own casts): one damaging hit per cast
        // on a target for 155 of 158 fire staff light casts, 199 of 230 heavy casts and 1,850 of
        // 1,927 life staff light casts. Ours landed this shot and the spell's; the pacing refused
        // the second as too fast and noted the player as an `AttackTooFast` suspect at every
        // cast (a false suspect: [`Suspect::AttackTooFast`]).
        if !self.cage_runner.is_spell_shot(&swing.attack) {
            self.player_swings.push(swing);
        }
        attacks[1..]
            .iter()
            .map(|_| Err(AttackRefusal::TooFast))
            .collect()
    }

    /// The root motion of the basic attack `attack`, started at `started_ms`, moves the body of
    /// player `entity` of `connection` from the records of the input message read at `now_ms` on
    /// ([`start_attack_motion`]): its moves of that message are taken again with the motion,
    /// over the ground its body moves on (the level with the solids shown to it, the mobs'
    /// capsules), and the server's place takes the body's new place. With the aim `aim`, the
    /// attack's `Homing` clip takes the body to its target instead
    /// ([`homing_body`], [`nw_sim_core::TrackedBody::start_attack`]). Gives where the attack
    /// started; `None` for an attack that leaves the motion to the keys.
    ///
    /// Observed (attack motion study 2026-11-21, fresh 1 s key-only windows of the retail
    /// newchar tutorial and 11 open world ledgers): retail's place went a median 0.84 m in a
    /// standing swing's second, where the keys alone left the body standing; with the motion
    /// the keys-only body erred by 0.55/1.90 m (median/90th percentile) in the tutorial's
    /// standing swings against 0.72/2.08 m, by 0.77/2.29 against 1.25/3.68 m in its moving
    /// ones, and in the open world by 0.72/1.81 against 0.80/2.23 and 0.55/1.31 against
    /// 0.56/1.61 m.
    fn start_body_attack(
        &mut self,
        connection: &ConnectionRef,
        entity: Entity,
        (attack, aim): (&BasicAttack, Aim),
        started_ms: u64,
        now_ms: u64,
    ) -> Option<Position> {
        attack.motion.as_ref()?;
        let at = self.world.get::<Body>(entity)?.motion.position();
        let target = homing_body(attack, at, aim, &self.attack_places(entity));
        let since_ms = since_start_ms(started_ms, now_ms);
        self.start_tracked_motion(
            connection,
            entity,
            now_ms,
            |tracked, ground, sea_level_m| {
                start_attack_motion(tracked, attack, target, since_ms, ground, sea_level_m)
            },
        )
    }

    /// Starts a motion of player `entity`'s tracked body with `start`, over its ground (the
    /// level with the player's solids, among the characters near it) with the sea's level, then
    /// moves the player to where the body went at `now_ms`. Gives what `start` gives: where the
    /// motion started.
    fn start_tracked_motion(
        &mut self,
        connection: &ConnectionRef,
        entity: Entity,
        now_ms: u64,
        start: impl FnOnce(&mut TrackedBody, &dyn Ground, f32) -> Option<Position>,
    ) -> Option<Position> {
        let at = self.world.get::<Body>(entity)?.motion.position();
        let characters = self.character_bodies_near(at);
        let level = Arc::clone(&self.ground);
        let sea_level_m = self.settings.ocean_level_m;
        let (started, moved_to) = {
            let mut player = self.world.get_mut::<Player>(entity)?;
            let with_solids = player
                .solids
                .clone()
                .map(|solids| LevelGround::new(&*level, solids));
            let level: &dyn Ground = match &with_solids {
                Some(ground) => ground,
                None => &*level,
            };
            let ground = AmongCharacters {
                ground: level,
                characters: &characters,
                player_height_m: player.tracked.capsule_shape().height_m(),
            };
            let started = start(&mut player.tracked, &ground, sea_level_m)?;
            (started, player.tracked.position())
        };
        if moved_to != at
            && let Err(refusal) = self.move_to(connection, moved_to, now_ms)
        {
            tracing::debug!(?refusal, "attack motion move refused");
        }
        Some(started)
    }

    /// Whether `stance` has a melee basic attack.
    fn swings(stance: &Stance) -> bool {
        [AttackKind::Light, AttackKind::Heavy, AttackKind::Charged]
            .into_iter()
            .filter_map(|kind| stance.attack(kind))
            .any(|attack| matches!(attack.hit, AttackHit::Melee { .. }))
    }

    /// Lands the player attacks due at `now_ms` ([`SimWorld::land`]), then the projectiles that
    /// got to their mob ([`SimWorld::projectile_flights_due`]). A melee attack waits through its
    /// damage window for a target.
    pub(super) fn player_swings_due(
        &mut self,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let mut results = Vec::new();
        let mut later = Vec::new();
        for mut swing in std::mem::take(&mut self.player_swings) {
            if swing.cut_before_due() {
                continue;
            }
            if now_ms < swing.due_ms() {
                later.push(swing);
                continue;
            }
            match self.land(&mut swing, now_ms) {
                Landing::Done(landed) => results.extend(landed),
                Landing::Waiting(landed) => {
                    results.extend(landed);
                    later.push(swing);
                }
            }
        }
        self.player_swings = later;
        self.tick_shot_entities(now_ms);
        results.extend(self.projectile_flights_due(now_ms));
        results
    }

    /// The hit `attack` of the fragment of an ability action that player `entity` started at
    /// `started_ms` (its fragment's start, [`nw_sim_core::cage_runner::hit_start_ms`];
    /// [`super::abilities::AbilityEvent::Strike`]) lands as a basic attack's does
    /// ([`SimWorld::player_swings_due`]): its shapes sweep through its damage window on the
    /// player's body, turned by its homing toward a target in reach, else along the player's
    /// view; a shot fires along the view at its fire time. The fragment's root motion moves the
    /// player's body from the next input record on (an ability's dash or leap carried the client
    /// metres with no movement key, and a body of the keys alone stayed behind). `strike` is its
    /// number in the player's ability run, which cuts it when its action stops
    /// ([`SimWorld::cut_ability_strike`]). The client fires an Azoth Shrapnel Blast's clip as a
    /// spread shot request: the blast's strike makes the player's next spread shot the blast's,
    /// the shot of the clip it picked, its radb shot and its range ([`Vitals::shrapnel_blast`]),
    /// and lands no hit of its own. Observed (the shooter's own 2071 hits within 1 s of 738
    /// retail blasts, 21 ledgers): pellet hits (flag `0x0001`), as many as the pellets that hit
    /// on 450 blasts; of the others, status effect ticks (flag `0x0200`) and 10 hits, fewer per
    /// shot than the 65 after 3,189 primary shots. The client sends the
    /// shot of an ability's hit scan as a primary spread shot request too, and its strike lands
    /// no hit either: `Ability_Blunderbuss_ClawShot_Attack`, the cage's only ability hit scan,
    /// which the Splitting Grenade and the Net Shot go on to. Observed (the shooter's own 2071
    /// hits within 1 s of the 346 primary shots after a grenade or a net shot, 27 retail
    /// ledgers): pellet hits and status effect ticks, and 9 other hits after 6 shots, as few as
    /// the 59 after 25 of the 2,843 other primary shots.
    ///
    /// The strike frees the player's next primary shot from the primary fire's gap
    /// ([`shot_records`]): the ability's fragment takes the weapon from the primary fire (the
    /// blunderbuss's hip and aimed fire go on to its abilities at 100 ms), and the next primary
    /// shot is its follow-up's (`Ability_Blunderbuss_SplittingGrenade` and
    /// `Ability_Blunderbuss_NetShot` go on to `Ability_Blunderbuss_ClawShot_Attack` at 500 ms,
    /// whose shot the client sends as a primary spread shot request). Observed (the own primary
    /// shots of 27 retail ledgers): of the 26 answered shots less than 23 records after a primary
    /// shot, 20 had a Splitting Grenade between, the soonest 19 records (633 ms) after it; none
    /// of the 5 short ones that retail did not answer had an ability between.
    pub(super) fn start_ability_strike(
        &mut self,
        entity: Entity,
        (strike, attack, steer_until_ms): (u64, BasicAttack, f32),
        started_ms: u64,
        now_ms: u64,
    ) {
        let blast = attack.action.eq_ignore_ascii_case(SHRAPNEL_BLAST_ACTION);
        // The client sends the shot of the strike as a spread shot request: its pellets hit.
        let spread_shot = blast || matches!(attack.hit, AttackHit::HitScan { .. });
        if !spread_shot && self.spread_weapon_shot(entity, &attack) {
            self.take_projectile_shot(entity, now_ms);
        }
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            if blast
                && let AttackHit::Projectile { range_m, .. } | AttackHit::HitScan { range_m, .. } =
                    attack.hit
                && let Some(config) = attack.ranged_attack
            {
                vitals.shrapnel_blast = Some(ShrapnelBlast {
                    strike,
                    range_m,
                    config,
                });
            }
            vitals.last_shot_frame = None;
        }
        let lock_target = self
            .world
            .get::<Vitals>(entity)
            .and_then(Vitals::lock_target);
        let start = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position());
        let Some(player) = self.world.get::<Player>(entity) else {
            return;
        };
        let swing = PlayerSwing {
            attacker: player.connection.clone(),
            aim: Aim {
                facing: player.view.map(|view| view.yaw),
                pitch: player.view.map(|view| view.pitch),
                lock_target,
                point: fresh_aim(player.aim, started_ms),
                camera: player.camera,
            },
            kind: None,
            attack,
            started_ms,
            not_before_ms: started_ms,
            hits: Vec::new(),
            swept_ms: None,
            strike: Some(strike),
            cut_ms: None,
            start,
        };
        tracing::info!(
            target: PLAY_TARGET,
            player = player.number,
            action = swing.attack.action,
            damage_row = swing.attack.damage_row,
            "ability strike"
        );
        let motion = swing.attack.motion.clone().map(Arc::new);
        // An attack's time is a few seconds of milliseconds.
        #[allow(clippy::cast_precision_loss)]
        let keys_from_ms = swing.attack.next_attack_from_ms() as f32;
        let connection = swing.attacker.clone();
        if !spread_shot {
            self.player_swings.push(swing);
        }
        // The fragment's root motion moves the body from the fragment's start, with the records
        // since then taken again ([`nw_sim_core::TrackedBody::start_steered_motion`]).
        if let Some(motion) = motion {
            let since_ms = since_start_ms(started_ms, now_ms);
            self.start_tracked_motion(&connection, entity, now_ms, |tracked, ground, sea| {
                Some(tracked.start_steered_motion(
                    motion,
                    (keys_from_ms, steer_until_ms),
                    since_ms,
                    ground,
                    sea,
                ))
            });
        }
    }

    /// Whether `attack` is a shot of the stance of the spread-shot weapon in the hand of player
    /// `entity` ([`Stance::fired_shot`]) that its client fires as a projectile, not as a spread
    /// shot request: the Mortar Shot's aimed fire (`Firearm_Shoot_Primary_UpperBody` under
    /// `TEMP_WeaponMaster`, row `Blunderbuss_ZeroDamage_Mortar`).
    fn spread_weapon_shot(&self, entity: Entity, attack: &BasicAttack) -> bool {
        self.held_weapon(entity)
            .is_some_and(|(weapon, _)| weapon.spread_shot)
            && self
                .hand_stance(entity)
                .is_some_and(|stance| stance.fired_shot(attack).is_some())
            && matches!(attack.hit, AttackHit::Projectile { .. })
    }

    /// The projectile shot of the spread-shot weapon in the hand of player `entity` takes one of
    /// its loaded shots at `now_ms`, as the shot of a spread shot request does
    /// ([`SimWorld::spreadshot`]). Its key path fires nothing for such a weapon. Observed
    /// (`playeractions_ability_blunderbuss.actionlist`, build 25810808): the Mortar Shot loads 3
    /// shots and its mode `Ability_Blunderbuss_MortarShot_Active` ends at `IfAmmoLoaded` 0;
    /// live 2026-12-13 04:21:03 to 04:21:17, the client left the mode after its third shot
    /// while the server, whose mortar shots took none, kept it to its 15 s timer.
    fn take_projectile_shot(&mut self, entity: Entity, now_ms: u64) {
        let fired = self
            .world
            .get_mut::<Player>(entity)
            .and_then(|mut player| Some(player.gear.as_mut()?.fire(now_ms)))
            .unwrap_or(false);
        if !fired {
            tracing::debug!(?entity, "projectile shot of an empty weapon");
        }
    }

    /// The ability strike `strike` of player `entity` (every one of the player's ability strikes
    /// when `None`) stops at `now_ms`: its windows that open later strike nothing, and one that is
    /// open sweeps up to `now_ms` only. Its action stopped or moved on to another fragment
    /// ([`super::abilities::AbilityEvent::StrikeCut`]: the channel's end, its key, too little
    /// mana), or the player dodged or took a hit reaction (Inferred: the client's dodge and
    /// reaction actions take the full body from the ability's action, as they take it from an
    /// attack). Observed (capture `20261003-132318-223`, Flame Thrower pressed at 254.015 s):
    /// seven hits from 254.7 to 257.7 s and none after, while the fragment's damage clips go on
    /// to 24.8 s. A cut Azoth Shrapnel Blast fires no blast clip ([`Vitals::shrapnel_blast`]).
    pub(super) fn cut_ability_strike(&mut self, entity: Entity, strike: Option<u64>, now_ms: u64) {
        let Some(connection) = self
            .world
            .get::<Player>(entity)
            .map(|player| player.connection.clone())
        else {
            return;
        };
        for swing in &mut self.player_swings {
            if swing.is_of(&connection)
                && swing.strike.is_some()
                && strike.is_none_or(|strike| swing.strike == Some(strike))
            {
                swing.cut_ms = Some(swing.cut_ms.map_or(now_ms, |cut_ms| cut_ms.min(now_ms)));
            }
        }
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity)
            && vitals
                .shrapnel_blast
                .is_some_and(|blast| strike.is_none_or(|strike| strike == blast.strike))
        {
            vitals.shrapnel_blast = None;
        }
    }

    /// The stance of the weapon in the hand of player `entity`, else of its bare hands
    /// ([`SimWorld::bare_stance`]).
    pub(super) fn hand_stance(&self, entity: Entity) -> Option<&Stance> {
        let data = &self.combat.data;
        self.held_weapon(entity).map_or_else(
            || self.bare_stance(data, entity),
            |(weapon, _)| data.stance(weapon.stance),
        )
    }

    /// When the use of the item in quick slot `quick_slot` of player `entity` takes effect after
    /// its press: at the use of the item's `MannequinTag` in `stance` (a potion at `Potion`, 333
    /// ms; food at `Eat`, 1,000 ms), a mount food at [`MOUNT_FOOD_USE_MS`]. `None` for an empty
    /// slot or an item that no use plays.
    fn quick_slot_use_ms(
        &self,
        entity: Entity,
        quick_slot: u32,
        stance: Option<&Stance>,
    ) -> Option<u64> {
        let player = self.world.get::<Player>(entity)?;
        let item = player.gear.as_ref()?.worn_item(quick_slot)?;
        let consumable = self.content.item_rules.consumable(item)?;
        if consumable.mount_only {
            return Some(MOUNT_FOOD_USE_MS);
        }
        stance?.use_effect_ms(consumable.use_tag.as_deref()?)
    }

    /// The block, dodge and quick slot keys of the newest input record `newest` of player
    /// `number`: a release of block starts its stamina's regen delay again; a new press of dodge
    /// starts a roll, or a dash when `swimming`, if its stamina allows it, and a roll keeps mob
    /// hits off in its stance's invulnerability window; a new press of a quick slot key uses the
    /// slot's item when its use takes effect ([`SimWorld::quick_slot_use_ms`]).
    fn stamina_input(
        &mut self,
        entity: Entity,
        number: u64,
        newest: &InputRecord,
        swimming: bool,
        now_ms: u64,
    ) {
        let stance = self.hand_stance(entity).cloned();
        let dodge_free = self
            .world
            .get::<Player>(entity)
            .and_then(|player| player.attack_playing.as_ref())
            .is_none_or(|playing| playing.dodge_free(now_ms));
        let quick_key = newest.quick_slot_key();
        let quick_use = quick_key.and_then(|key| {
            let quick_slot = slot::QUICK_SLOTS[key];
            Some((
                quick_slot,
                self.quick_slot_use_ms(entity, quick_slot, stance.as_ref())?,
            ))
        });
        // A stun keeps the block down and the dodge back; a root or tether only the dodge.
        let control = self.player_control(entity);
        let effect_control = self.effect_control(entity);
        let may_block = self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.stamina.may_block());
        let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
            return;
        };
        // The right-click of a weapon that aims (a bow, a gun) is its aim, no block (Observed: in
        // 398 retail ledgers other players' aim starts came with the block flag in 380 of 20,372,
        // their block starts in 14,914 of 21,959; live 2026-11-17 a bow's aim sent the block and
        // the other player saw no aim). A drawn blunderbuss's own aim key (27 retail ledgers):
        // 1,046 of 1,118 downs started its aim within 1 s, 70 nothing and 2 a block (a swap to a
        // staff); no block started with it drawn.
        let aims = stance.as_ref().is_some_and(|stance| stance.aimed.is_some());
        let block_key = newest.block_held() && control.may_fight() && !aims && may_block;
        let block_released = vitals.block_key && !block_key;
        if block_key != vitals.block_key {
            tracing::debug!(player = number, block_key, "block key");
        }
        vitals.block_key = block_key;
        if block_released {
            vitals.guard_broken = false;
        }
        let dodge = newest.dodging();
        vitals.dodge_waiting = if dodge && !vitals.dodge_held {
            Some(now_ms)
        } else {
            vitals
                .dodge_waiting
                .filter(|pressed_ms| dodge || now_ms <= pressed_ms.saturating_add(DODGE_BUFFER_MS))
        };
        vitals.dodge_held = dodge;
        // `Dodge_Stunlock`: a hit reaction lets the dodge go once the reaction count reached its
        // breakout, unless an effect keeps the dodge back.
        let breaks_out = vitals.reaction.is_some()
            && vitals.reaction_count.dodge_breaks_out()
            && effect_control.may_dodge();
        let dodge_pressed =
            vitals.dodge_waiting.is_some() && dodge_free && (control.may_dodge() || breaks_out);
        if dodge_pressed {
            vitals.dodge_waiting = None;
            // The dodge's `ResetReactionCount`.
            vitals.reaction_count = ReactionCount::NONE;
            if breaks_out {
                vitals.reaction = None;
            }
        } else if vitals.dodge_waiting.is_some() {
            tracing::debug!(player = number, "dodge waits for a cancel window");
        }
        // A hit reaction clears the quick slot inputs (`ClearInput` `Use_Quickslot_1` to 4).
        if quick_key != vitals.quick_slot_held
            && vitals.reaction.is_none()
            && let Some((quick_slot, use_ms)) = quick_use
        {
            self.drinks
                .push((number, quick_slot, now_ms.saturating_add(use_ms)));
        }
        vitals.quick_slot_held = quick_key;
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if breaks_out && dodge_pressed {
            player.tracked.break_reaction();
            tracing::debug!(player = number, "dodge broke the hit reaction out");
        }
        player.stamina.hold_block(block_key);
        if block_released {
            player.stamina.block_released();
        }
        let kind = if swimming {
            Dodge::SwimDash
        } else {
            Dodge::Roll
        };
        let dodged = dodge_pressed && player.stamina.dodge(kind, now_ms);
        if dodged {
            // The dodge takes the body from an ability's action: its strike stops.
            self.cut_ability_strike(entity, None, now_ms);
            // The dodge clears the attack inputs (`Dodge`'s `ClearInput` of `attack_primary` and
            // `attack_primary_hold` on enter, `playeractions_dodge.actionlist`): a buffered step
            // does not start after it. Observed (live 2026-12-03 17:23:49 UTC, a sword, record
            // 9842): the light that presses during `Attack_Primary_C3` buffered started three
            // records into a back dodge; its lunge took the body 1.5 m forward of the client's,
            // which rolled back.
            if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
                vitals.drop_attack_keys();
            }
        }
        if dodged
            && kind == Dodge::Roll
            && let Some([from_ms, until_ms]) =
                stance.and_then(|stance| stance.dodge_invulnerable_ms)
            && let Some(mut vitals) = self.world.get_mut::<Vitals>(entity)
        {
            vitals.invulnerable_ms = Some((
                now_ms.saturating_add(from_ms),
                now_ms.saturating_add(until_ms),
            ));
        }
    }

    /// Runs the stamina of every player one tick at `now_ms`.
    pub(super) fn tick_stamina(&mut self, now_ms: u64) {
        let rules = &self.content.status_effects;
        let mut query = self.world.query::<&mut Player>();
        for mut player in query.iter_mut(&mut self.world) {
            // A multiple near 1.
            let regen_scale = player.status_effects.stamina_regen_scale(rules) as f32;
            player.stamina.tick(now_ms, regen_scale);
        }
    }

    /// Moves every player's hands on to `now_ms` at server time `server_ms`: a new weapon in a
    /// main-hand option gets its shots, a drawn weapon reaches the hand, an empty one is loaded.
    pub(super) fn tick_hands(&mut self, now_ms: u64, server_ms: u64) {
        let data = Arc::clone(&self.combat.data);
        let weapon_of = |item: &str| {
            let weapon = data.weapon_of_item(item)?;
            Some((weapon.max_loaded_ammo, weapon.reload_ms))
        };
        let mut query = self.world.query::<&mut Player>();
        for mut player in query.iter_mut(&mut self.world) {
            if let Some(gear) = player.gear.as_mut() {
                gear.arm(weapon_of, unix_ns(server_ms));
                gear.tick_hands(now_ms, unix_ns(server_ms));
            }
        }
    }

    /// How long the sheathe action of the weapon in the hand of player `entity` takes to put it
    /// away ([`Stance::sheathe_ms`]); `None` when the weapon or its stance's marker is not known.
    fn sheathe_ms(&self, entity: Entity) -> Option<u64> {
        let (weapon, _) = self.held_weapon(entity)?;
        self.combat.data.stance(weapon.stance)?.sheathe_ms
    }

    /// Player `entity` stands at `at` at `now_ms`: in deep water (its body at the swim floor, as
    /// [`nw_sim_core::character`] swims) the sheathe action starts and puts the drawn weapon away
    /// (`playeractions_sheathe.actionlist`: `Sheathe_MainHand_*_UB` starts on `IfWaterDepth`
    /// `Deep`, the depth at which `playeractions_swim.actionlist` starts the swim).
    pub(super) fn sheathe_in_deep_water(&mut self, entity: Entity, at: Position, now_ms: u64) {
        if at.z > swim_floor(self.settings.ocean_level_m) {
            return;
        }
        let Some(after_ms) = self.sheathe_ms(entity) else {
            return;
        };
        if let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
            && gear.sheathe(now_ms, after_ms)
        {
            tracing::debug!(
                player = player.number,
                after_ms,
                "weapon sheathed in deep water"
            );
        }
    }

    /// The weapon in the hand of the player `entity` with its gear score, when its row is known.
    /// How the player `entity` blocks a projectile: with the shield worn with its weapon in the
    /// hand when that has `CanBlockRanged`, else with that weapon (Inferred: a shield's block is
    /// the shield's); `None` when neither blocks one.
    fn ranged_block_of(&self, entity: Entity) -> Option<RangedBlock> {
        let gear = self.world.get::<Player>(entity)?.gear.as_ref()?;
        let block = |item: &str| self.combat.data.weapon_of_item(item)?.ranged_block;
        gear.off_hand_weapon()
            .and_then(block)
            .or_else(|| gear.main_weapon().and_then(|(item, _)| block(item)))
    }

    pub(super) fn held_weapon(&self, entity: Entity) -> Option<(WeaponRow, u32)> {
        let (item, gear_score) = self
            .world
            .get::<Player>(entity)?
            .gear
            .as_ref()?
            .main_weapon()?;
        Some((*self.combat.data.weapon_of_item(item)?, gear_score))
    }

    /// Whether player `entity` fights with its bare hands when it holds no weapon: its gear is
    /// loaded and the tables hold the `Unarmed` row; else it fights with the configured weapon.
    fn fights_bare_handed(&self, entity: Entity) -> bool {
        self.combat.data.unarmed_weapon().is_some()
            && self
                .world
                .get::<Player>(entity)
                .is_some_and(|player| player.gear.is_some())
    }

    /// The weapon row of player `entity` when it holds no weapon: its bare hands (`Unarmed`),
    /// else the configured weapon ([`SimWorld::fights_bare_handed`]).
    pub(super) fn bare_hands(&self, entity: Entity) -> WeaponRow {
        let data = &self.combat.data;
        match data.unarmed_weapon() {
            Some(unarmed) if self.fights_bare_handed(entity) => *unarmed,
            _ => *data.weapon(),
        }
    }

    /// The stance of player `entity` when it holds no weapon: the stance of no weapon, else the
    /// configured weapon's ([`SimWorld::fights_bare_handed`]).
    fn bare_stance<'d>(&self, data: &'d CombatData, entity: Entity) -> Option<&'d Stance> {
        if self.fights_bare_handed(entity) {
            data.unarmed_stance()
        } else {
            data.stance(data.weapon().stance)
        }
    }

    /// The weapon row of the hand of player `entity`: the weapon it holds, else its bare hands
    /// ([`SimWorld::bare_hands`]).
    pub(super) fn hand_weapon(&self, entity: Entity) -> WeaponRow {
        self.held_weapon(entity)
            .map_or_else(|| self.bare_hands(entity), |(weapon, _)| weapon)
    }

    /// Every living, not returning mob, here or a ghost, with its body, centred
    /// ([`crate::mobs::Mobs::body_centre`]) at each place where it stood in the look-back
    /// ([`super::mob_trail`]): the client shows it a little behind the server.
    pub(super) fn target_places(&mut self) -> Vec<(u64, Position, Capsule)> {
        let candidates: Vec<(u64, Position, Capsule)> = self
            .mob_states()
            .filter(|(_, _, state)| state.health > 0 && !state.returning)
            .map(|(mob, at, _)| (mob, at, self.mobs.capsule(mob)))
            .collect();
        let places: Vec<(u64, Position, Capsule)> = candidates
            .iter()
            .flat_map(|(mob, at, body)| {
                std::iter::once(*at)
                    .chain(self.mob_trails.recent(*mob))
                    .map(move |place| (*mob, place, *body))
            })
            .collect();
        places
            .into_iter()
            .map(|(mob, place, body)| (mob, self.mobs.body_centre(mob, place), body))
            .collect()
    }

    /// The capsules of the living mobs (here or ghosts) within [`CHARACTER_SEARCH_M`] of `at`
    /// on the ground plane, each around its body's middle ([`crate::mobs::Mobs::body_centre`]):
    /// the player's body does not walk, lunge or follow its camera through
    /// one ([`nw_sim_core::AmongCharacters`]). Observed: the client's capsule stops at a mob's
    /// (`AICharacterCollider_*` filters block the player's, `default.collisionfilters`), and in
    /// the live run of 2026-11-12 (16:52:28 to 16:52:35) the server's body went through the
    /// standing pistoleer to 0.14 m of its centre and stayed 0.5 m beyond it, so the light
    /// swings along the client's view swept the air behind the mob.
    pub(super) fn character_bodies_near(&mut self, at: Position) -> Vec<CharacterBody> {
        // The mobs of [`Self::mob_states`] in its order: the ghosts, then the awake mobs near
        // `at` from the place grid (not every awake mob).
        let mut living: Vec<(u64, Position)> = self
            .ghost_mob_states()
            .filter(|(_, _, state)| state.health > 0)
            .map(|(mob, place, _)| (mob, place))
            .collect();
        living.extend(self.mobs.living_awake_near(at));
        living
            .into_iter()
            .filter(|(_, place)| place.horizontal_distance(at) < CHARACTER_SEARCH_M)
            .map(|(mob, place)| {
                self.mobs
                    .capsule(mob)
                    .body_at(self.mobs.body_centre(mob, place))
            })
            .collect()
    }

    /// The target of the homing `homing` of a player at `from` with the aim `aim` among `places`:
    /// the locked target when it is in reach, else the best one in reach at the aim's yaw
    /// ([`homing_score`]); `None` when none is.
    fn homing_target(
        homing: &Homing,
        from: Position,
        aim: Aim,
        places: &[(u64, Position, Capsule)],
    ) -> Option<u64> {
        let best = |facing: Option<f32>, wanted: Option<u64>| {
            places
                .iter()
                .filter(|(mob, _, _)| wanted.is_none_or(|wanted| wanted == *mob))
                .filter_map(|(mob, at, body)| {
                    Some((homing_score(homing, from, facing, *at, *body)?, *mob))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, mob)| mob)
        };
        aim.lock_target
            .and_then(|lock| best(None, Some(lock)))
            .or_else(|| best(Some(aim.facing?), None))
    }

    /// Lands `swing` at `now_ms`, when it is due. A melee attack sweeps its shapes from their
    /// poses of its last sweep to their poses now ([`SimWorld::sweep`]); it misses when its window
    /// closes without a hit. A shot flies, or hits at once, along the aim ([`SimWorld::cast`]).
    fn land(&mut self, swing: &mut PlayerSwing, now_ms: u64) -> Landing {
        let done = |refusal| Landing::Done(vec![Err(refusal)]);
        let Some(entity) = self.by_connection.get(&swing.attacker).copied() else {
            return done(AttackRefusal::NotInWorld);
        };
        if self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| vitals.health.is_dead())
        {
            return done(AttackRefusal::Dead);
        }
        let Some(position) = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
        else {
            return done(AttackRefusal::NotInWorld);
        };
        let places = self.attack_places(entity);
        match swing.attack.hit.clone() {
            AttackHit::Melee { homing, shapes, .. } => {
                let landed = self.sweep(swing, homing.as_ref(), &shapes, position, &places, now_ms);
                if now_ms < swing.closes_ms() {
                    Landing::Waiting(landed)
                } else if swing.hits.is_empty() {
                    Landing::Done(vec![Ok(AttackOutcome::Missed)])
                } else {
                    Landing::Done(landed)
                }
            }
            AttackHit::Projectile {
                range_m,
                radius_m,
                flight,
                ..
            } => self.fire(
                swing,
                Shot::projectile(range_m, radius_m, flight),
                position,
                &places,
                now_ms,
            ),
            AttackHit::HitScan { range_m, .. } => {
                self.fire(swing, Shot::hit_scan(range_m), position, &places, now_ms)
            }
        }
    }

    /// The yaw a player at `from` faces in a melee attack with `aim`: toward the target of the
    /// attack's homing when one is in its reach (the clip turns the attacker,
    /// `ApplyRotationDuringCameraLock` toward a locked one), else the aim's; with the homing
    /// target's place and body.
    fn melee_facing(
        homing: Option<&Homing>,
        from: Position,
        aim: Aim,
        places: &[(u64, Position, Capsule)],
    ) -> Option<(f32, Option<(Position, Capsule)>)> {
        let target = homing
            .and_then(|homing| Self::homing_target(homing, from, aim, places))
            .and_then(|target| places.iter().find(|(mob, _, _)| *mob == target))
            .map(|(_, at, body)| (*at, *body));
        target
            .map(|(at, _)| yaw_toward(from, at))
            .or(aim.facing)
            .map(|facing| (facing, target))
    }

    /// Sweeps the shapes of `swing` (a melee attack of homing `homing`) at `now_ms`: each shape
    /// whose window meets the time since the last sweep goes from its pose then to its pose now,
    /// facing [`SimWorld::melee_facing`], on the body at `position` and at the place the attack's
    /// own motion carried the body to from its start ([`lunge_place`]), and hits every target of
    /// `places` it touches that no shape of the same damage key hit yet ([`MeleeShape::same_hit`]:
    /// one hit per key and target, so a dagger's or the rapier's two-key light attack hits twice,
    /// Flame Thrower each 0.5 s and Wind Chill each 0.2 s); while a window is open, a target whose
    /// body overlaps the attacker's at either place is touched whatever the facing. The first hit
    /// of a swing keeps the attack interval; the others of the same swing do not. A cut swing
    /// sweeps up to its cut only ([`SimWorld::cut_ability_strike`]).
    ///
    /// Observed (retail melee hits of 1,195 ledgers, 2026-11-17): sword light hits landed a
    /// median 1.14 m from the mob, after the lunge moved the body 1.5 to 2.9 m in from up to
    /// 4.6 m; 38 of 539 sword light hits within 1 m had the mob more than 90° off the server's
    /// facing. The server's body here does not play the attack's root motion: a swing on it
    /// alone missed mobs 2.2 to 3.7 m straight ahead (live 2026-11-17).
    fn sweep(
        &mut self,
        swing: &mut PlayerSwing,
        homing: Option<&Homing>,
        shapes: &[MeleeShape],
        position: Position,
        places: &[(u64, Position, Capsule)],
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let to_ms = swing
            .cut_ms
            .map_or(now_ms, |cut_ms| now_ms.min(cut_ms))
            .saturating_sub(swing.started_ms);
        let from_ms = swing
            .swept_ms
            .map_or(0, |swept| swept.saturating_sub(swing.started_ms));
        swing.swept_ms = Some(now_ms);
        let Some((facing, target)) = Self::melee_facing(homing, position, swing.aim, places) else {
            tracing::debug!(
                attacker = ?swing.attacker,
                action = swing.attack.action,
                lock = ?swing.aim.lock_target,
                "player swing without a facing: no homing target and no view yaw"
            );
            return Vec::new();
        };
        let lunged = swing
            .start
            .zip(swing.attack.motion.as_ref())
            .map(|(start, motion)| lunge_place(motion, start, facing, to_ms, target));
        let bodies: Vec<Position> = std::iter::once(position).chain(lunged).collect();
        // Each mob touched, with the damage key and the row of the first shape of that key that
        // touched it: a clip's own row, else the attack's.
        let mut touched: Vec<(u64, &str, &str, Option<MetVolume>)> = Vec::new();
        for shape in shapes {
            let [open_ms, close_ms] = shape.window_ms;
            if to_ms < open_ms || from_ms > close_ms {
                continue;
            }
            let (Some(from), Some(to)) = (
                shape.pose_at(from_ms.max(open_ms)),
                shape.pose_at(to_ms.min(close_ms)),
            ) else {
                continue;
            };
            let row = shape
                .damage_row
                .as_deref()
                .unwrap_or(&swing.attack.damage_row);
            for own in &bodies {
                let frame = body_frame(*own, facing);
                let swept = SweptShape {
                    shape: shape.shape,
                    from: frame.then_local(&from),
                    to: frame.then_local(&to),
                };
                for (mob, at, body) in places {
                    if !swing
                        .hits
                        .iter()
                        .any(|(key, hit)| hit == mob && shape.same_hit(key))
                        && !touched
                            .iter()
                            .any(|(hit, key, _, _)| hit == mob && shape.same_hit(key))
                        && (bodies_overlap(*own, PLAYER_CAPSULE, *at, *body)
                            || self.mobs.hit_box(*mob).map_or_else(
                                || swept.touches(*at, *body),
                                |hit_box| swept.touches_box(&hit_box),
                            ))
                    {
                        let volume = self.met_volume(*mob, *at, |volume| swept.gap_to(volume));
                        touched.push((*mob, &shape.damage_key, row, volume));
                    }
                }
            }
        }
        tracing::debug!(
            attacker = ?swing.attacker,
            x = position.x,
            y = position.y,
            z = position.z,
            lunged = ?lunged.map(|at| (at.x, at.y)),
            facing,
            kind = ?swing.kind,
            action = swing.attack.action,
            ?touched,
            targets = places.len(),
            "player swing"
        );
        let touched: Vec<(u64, String, String, Option<MetVolume>)> = touched
            .into_iter()
            .map(|(mob, key, row, volume)| (mob, key.to_owned(), row.to_owned(), volume))
            .collect();
        touched
            .into_iter()
            .map(|(target, key, damage_id, volume)| {
                // A swing keeps no attack interval: the script runner started its attack at
                // the time the lists allow, and an ability's action passed the ability engine's
                // tests. The sword's light combo hits 367 ms apart (C1 hits at 333 ms, links to
                // C2 at 533 ms, C2 hits 167 ms in); the interval refused its C2.
                swing.hits.push((key, target));
                self.hit_paced(
                    &swing.attacker,
                    target,
                    &damage_id,
                    None,
                    Pace::of(false).on(volume),
                    now_ms,
                )
            })
            .collect()
    }

    /// The hit volume of mob `mob` standing at `at` that `gap` finds nearest
    /// ([`nearest_volume`]); `None` for a mob without hit volumes.
    pub(super) fn met_volume(
        &self,
        mob: u64,
        at: Position,
        gap: impl Fn(&PlacedVolume) -> f32,
    ) -> Option<MetVolume> {
        let (volumes, facing, scale) = self.mobs.hit_volumes(mob)?;
        nearest_volume(&placed_volumes(volumes, at, facing, scale), gap)
    }

    /// Fires `shot` of `swing` from `position` along its aim ([`SimWorld::shot_aim`]) at
    /// `now_ms`.
    fn fire(
        &mut self,
        swing: &PlayerSwing,
        shot: Shot,
        position: Position,
        places: &[(u64, Position, Capsule)],
        now_ms: u64,
    ) -> Landing {
        let Some(line) = self.shot_aim(&shot, (position, swing.aim), places) else {
            return Landing::Done(vec![Err(AttackRefusal::NoAim)]);
        };
        Landing::Done(self.cast(
            &swing.attacker,
            (shot, ShotHit::plain(swing.attack.damage_row.as_str())),
            (position, line),
            places,
            now_ms,
        ))
    }

    /// What an attack sees of the mob `target`: here, or a ghost of its owner.
    fn target_view(&mut self, target: u64) -> Option<TargetView> {
        if let Some(mob) = self.mobs.get(target) {
            let view = TargetView {
                position: mob.position,
                dead: mob.health.is_dead(),
                returning: mob.returning(self.mobs.ai()),
                level: 0,
                vitals: None,
                owner: None,
            };
            return Some(TargetView {
                level: self.mobs.level(target).unwrap_or_default(),
                vitals: self.mobs.vitals_of(target),
                ..view
            });
        }
        let (owner, ghost) = self.ghost(target)?;
        let state = ghost.mob?;
        Some(TargetView {
            position: ghost.position,
            dead: state.health == 0,
            returning: state.returning,
            level: state.level,
            vitals: Some(state.vitals_id),
            owner: Some(owner.clone()),
        })
    }

    /// A hit of `amount` with `threat` from `attacker` for `owner`, the sim of `target`; a mob's
    /// hit on a player carries the stamina its block takes and whether it is a projectile's, a
    /// player's hit on a mob its stagger for the mob's grit.
    fn remote_hit(
        &self,
        owner: BusId,
        (target, attacker): (u64, u64),
        (amount, threat): (u32, u64),
        blow: RemoteBlow,
    ) -> RemoteHit {
        let (mob_blow, player_stagger) = match blow {
            RemoteBlow::Mob(blow) => (Some(blow), 0.0),
            RemoteBlow::Player { stagger } => (None, stagger),
        };
        RemoteHit {
            owner,
            hit: Hit {
                target,
                attacker,
                attacker_sim: self.me.id.clone(),
                amount,
                threat,
                block_stamina_milli: mob_blow.map(|blow| Hit::milli_of(blow.stamina)),
                ranged: mob_blow.is_some_and(|blow| blow.ranged),
                unblockable: mob_blow.is_some_and(|blow| !blow.blockable),
                power_level: mob_blow.map_or(0, |blow| blow.power_level),
                hit_stun: mob_blow.map_or(0, |blow| blow.hit_stun),
                stagger_milli: Hit::milli_of(mob_blow.map_or(player_stagger, |blow| blow.stagger)),
                breakout_milli: mob_blow.map_or(0, |blow| Hit::milli_of(blow.breakout)),
            },
        }
    }

    /// A player's hit `hit` from another sim lands on `hit.target` here at `now_ms`: the grit
    /// of a mob takes its stagger ([`Hit::stagger`]; the attacker's sim runs no block for a mob
    /// of another sim), then the hit applies ([`SimWorld::apply_hit`]).
    pub fn remote_player_hit(&mut self, hit: &Hit, now_ms: u64) -> Option<AttackOutcome> {
        let stagger = hit.stagger();
        if stagger > 0.0 && self.mobs.get(hit.target).is_some() {
            self.grit_hit(hit.target, hit.attacker, stagger, now_ms);
        }
        self.apply_hit(hit.target, hit.attacker, hit.amount, hit.threat, now_ms)
    }

    /// Applies a hit of `amount` with `threat` from `attacker` on `target`, a mob or a player of
    /// this sim. Returns `None` when the target is not here, is dead, (a mob) is returning, or
    /// (a player) is frozen for a handoff, whose offer already carries its health.
    pub fn apply_hit(
        &mut self,
        target: u64,
        attacker: u64,
        amount: u32,
        threat: u64,
        now_ms: u64,
    ) -> Option<AttackOutcome> {
        self.apply_hit_with(target, attacker, amount, threat, now_ms, None)
    }

    /// Applies the hit of a siege area of `style` ([`MobHitStyle::of_area`]; `None`: a row the
    /// tables lack) and of `health` (the slice's base damage times the row's coefficient) from
    /// `source` on `target`. A player of this sim takes it less its worn armor's share against
    /// the hit's category, and its 3601 carries the hit's type and the share kept (Observed:
    /// `invasion-71657c7d8159622a` 862.680 s, item `9:1125.1355:0.707632` = 1,200 x 1.325 x
    /// 0.707632); a mob takes it whole (Inferred: no capture shows a siege area on a mob).
    pub(super) fn area_hit(
        &mut self,
        target: u64,
        source: u64,
        health: f64,
        style: Option<&MobHitStyle>,
        now_ms: u64,
    ) -> Option<AttackOutcome> {
        let kept = if self.player_by_number(target).is_some() {
            let category = style.map_or(DamageCategory::Physical, |style| style.category);
            1.0 - self.worn_armor_share(target, source, category)
        } else {
            1.0
        };
        // A hit of a few thousand points.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a hit of thousands"
        )]
        let amount = (health * kept).round().max(0.0) as u32;
        self.apply_hit_with(target, source, amount, 0, now_ms, style)
    }

    /// Mob `mob`, killed by player `killer`, counts for the kill tasks of the quests of each
    /// player the kill credits ([`SimWorld::kill_credit_takers`]; `TaskKillContribution`; the
    /// tutorial counts its kills in its encounter); a player of another sim gets it with the
    /// kill's [`nw_bus::KillCredit`] ([`SimWorld::remote_kill_credit`]).
    fn quest_kill(&mut self, mob: u64, killer: u64, now_ms: u64) {
        let content = Arc::clone(&self.content);
        let Some((vitals_id, categories)) = self
            .mobs
            .vitals_of(mob)
            .and_then(|vitals| content.kill_types.of(vitals))
        else {
            return;
        };
        let spawn_categories = content
            .kill_types
            .spawn_categories(self.mobs.category_of(mob));
        let kill = Event::Killed {
            vitals_id,
            categories,
            spawn_categories: &spawn_categories,
        };
        for taker in self.kill_credit_takers(mob, killer) {
            self.quest_event(taker, kill, now_ms);
        }
    }

    /// [`SimWorld::apply_hit`] of a mob hit of `style`: a player's 3601 carries its damage type
    /// and its affix's part as a second item (else [`DEFAULT_HIT_TAG`]).
    fn apply_hit_with(
        &mut self,
        target: u64,
        attacker: u64,
        amount: u32,
        threat: u64,
        now_ms: u64,
        style: Option<&MobHitStyle>,
    ) -> Option<AttackOutcome> {
        if spawn_index(target).is_some() {
            let [x, y, z] = self.attacker_position(attacker);
            if !self
                .mobs
                .hurt(target, attacker, Position { x, y, z }, threat, now_ms)
            {
                return None;
            }
            // A scripted boss's rules, then the mob's health floor ([`super::health_floors`]).
            let amount = self.boss_hit_amount(target, attacker, amount, now_ms);
            let amount = self.floored_hit(target, attacker, amount);
            let damage = self.mobs.get_mut(target)?.health.take(amount);
            self.note_mob_damage(target, attacker, amount);
            self.outpost_rush_hit(target, attacker, amount);
            tracing::debug!(
                mob = target,
                attacker,
                amount,
                left = self.mobs.health(target),
                "mob hurt"
            );
            let outcome = match damage {
                Damage::Killed => {
                    self.mobs.died(target, now_ms);
                    AttackOutcome::Killed { target }
                }
                Damage::Hurt | Damage::AlreadyDead => AttackOutcome::Hit { target, amount },
            };
            if damage != Damage::AlreadyDead {
                self.wear_weapon(attacker);
            }
            if matches!(outcome, AttackOutcome::Killed { .. }) {
                self.drop_loot(target, attacker, now_ms);
                self.quest_kill(target, attacker, now_ms);
                self.note_kill(target, attacker);
                self.reward_kill(target, attacker);
            }
            return Some(outcome);
        }
        let entity = self.player_by_number(target)?;
        let player = self.world.get::<Player>(entity)?;
        if player.frozen || self.is_god(entity) {
            return None;
        }
        let connection = player.connection.clone();
        let attacker_at = self.attacker_position(attacker);
        let category = style.map_or(DamageCategory::Physical, |style| style.category);
        let kept = 1.0 - self.worn_armor_share(target, attacker, category);
        // A share of a hit: f32 holds it.
        let scale = self.mobs.hit_scale(attacker, kept as f32);
        // The player's status effects take their share of the hit (`Abs*`).
        let tag = style.map_or(DEFAULT_HIT_TAG, |style| style.tag);
        let amount = self.player_absorbs(entity, tag, amount);
        self.player_hit_taken(entity);
        let goes_down = self.goes_down(entity, attacker);
        let door = &self.content.deaths_door;
        let delay_ms = door.delay_ms;
        let mut vitals = self.world.get_mut::<Vitals>(entity)?;
        let max_health = amount_of(vitals.health.max());
        let finishes = vitals.downed();
        let damage = match vitals.deaths_door_since_ms {
            // A downed player takes no hit in the door's delay; after it a hit kills it.
            Some(since) if now_ms < since.saturating_add(delay_ms) => return None,
            Some(since) => {
                vitals.close_deaths_door(now_ms.saturating_sub(since), now_ms);
                Damage::Killed
            }
            None => vitals.health.take(amount),
        };
        if damage == Damage::AlreadyDead {
            return None;
        }
        let downs = damage == Damage::Killed && !finishes && goes_down;
        if downs {
            vitals.deaths_door_since_ms = Some(now_ms);
            tracing::debug!(player = target, attacker, "player at death's door");
        } else if damage == Damage::Killed {
            vitals.dead_since_ms = Some(now_ms);
        }
        // A hit is combat: it ends the road boost on the frame of the hit
        // (`Traversal_Road_Sprint_Speed_Boost_CombatRemoval` `IfDamaged`). Death's door ends the
        // effects with `RemoveOnDeathsDoor` (1,573 rows: burns, slows, stuns).
        let rules = &self.content.status_effects;
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.tracked.enter_combat();
            player.combat.hit_taken(now_ms);
            if downs {
                player.status_effects.deaths_door(rules);
            }
        }
        // A hit ends a summon and takes mount stamina; a death ends the ride ([`super::mount`]).
        self.mount_hit(
            entity,
            amount_of(amount),
            max_health,
            damage == Damage::Killed,
            now_ms,
        );
        self.outpost_rush_hit(target, attacker, amount);
        let total = amount_of(amount);
        let affix = style.and_then(|style| style.affix);
        // A share of a hit: f32 holds it.
        let affix_share = affix.map_or(0.0, |affix| affix.share as f32);
        let melee = MeleeDamage {
            attacker,
            amount: total * (1.0 - affix_share),
            max_health,
            attacker_at,
            tag: style.map_or(DEFAULT_HIT_TAG, |style| style.tag),
            scale,
            fire: affix.map(|affix| (affix.damage_type, total * affix_share)),
        };
        self.send_reliable(
            connection.clone(),
            &ServerMessage::OnDamage(OnDamageMsg::melee(target, &melee)),
        );
        if damage == Damage::Hurt || downs {
            return Some(AttackOutcome::Hit { target, amount });
        }
        self.player_died(entity, target, attacker, connection);
        Some(AttackOutcome::Killed { target })
    }

    /// Whether player `entity` killed by `attacker` goes down to death's door first: the sim's
    /// game mode allows it and the attacker is not too many levels above
    /// ([`nw_content::deaths_door::DeathsDoorRules::takes`]).
    fn goes_down(&mut self, entity: Entity, attacker: u64) -> bool {
        let attacker_player = self.player_by_number(attacker);
        let progression = &self.content.progression;
        let level_of_player = |entity: Entity| {
            self.world
                .get::<Player>(entity)
                .map(|player| progression.level_of(player.experience))
        };
        let attacker_level = self
            .mobs
            .level(attacker)
            .or_else(|| attacker_player.and_then(level_of_player));
        let gap = attacker_level
            .zip(level_of_player(entity))
            .map(|(attacker, own)| i64::from(attacker) - i64::from(own));
        let mode = self.instance_run.as_ref().map(|run| run.game_mode());
        // The loser of a duel goes down; it does not die (Observed: retail `duel_capture`).
        let duel = self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| self.duels.fighting(player.number, attacker));
        duel || self.content.deaths_door.takes(mode, gap)
    }

    /// Player `entity` (`target`) died to `attacker`: its mobs forget it, its quests count the
    /// death, its worn items wear, its weapon goes away, its departure is saved and its client
    /// gets its death recap.
    pub(super) fn player_died(
        &mut self,
        entity: Entity,
        target: u64,
        attacker: u64,
        connection: ConnectionRef,
    ) {
        self.mobs.forget(target);
        if let Some(player) = self.world.get::<Player>(entity) {
            let at = player.tracked.position();
            tracing::info!(
                target: PLAY_TARGET,
                player = target,
                attacker,
                x = at.x,
                y = at.y,
                z = at.z,
                "died"
            );
        }
        self.meta_event(entity, super::meta_achievements::MetaEvent::Died);
        let now_ms = self.last_now_ms;
        self.ffa_died(entity, now_ms);
        self.quest_event(target, crate::objectives::Event::Died, now_ms);
        // A death wears the worn items (durability loss, [`super::repair`]); a player killer
        // makes it a PvP death.
        let by_player =
            spawn_index(attacker).is_none() && self.player_by_number(attacker).is_some();
        self.wear_at_death(entity, by_player);
        // A player's kill of a player counts for the killer's quests as game event
        // `PlayerKill` (Inferred: the only use of that id in the game data is the event of
        // `C10A_Q6_KillPlayers`, "Kill Players in the Citadel", no row of `GameEventData` has
        // it, and no retail capture of that quest exists).
        if by_player {
            self.quest_event(
                attacker,
                crate::objectives::Event::GameEvent(PLAYER_KILL_EVENT),
                now_ms,
            );
        }
        // A death puts the drawn weapon away (retail: 161 put-aways at the 4299).
        let time_ns = unix_ns(self.server_ms);
        if let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
        {
            gear.put_away(time_ns);
        }
        if let Some(departure) = self.departure(entity) {
            self.deaths.push(departure);
        }
        self.send_reliable(
            connection,
            &ServerMessage::DeathRecap(DeathRecapMsg::of(target)),
        );
        self.arena_death(target, attacker);
    }

    /// Where `attacker` stands: a mob or a player, here or as a ghost; the origin when it is
    /// none of them (retail always names the creature's position in a hit on a player).
    pub(super) fn attacker_position(&mut self, attacker: u64) -> [f32; 3] {
        self.attacker_at(attacker)
            .map_or([0.0; 3], |at| [at.x, at.y, at.z])
    }

    /// Where `attacker` (a mob, a player of this sim, a ghost or a start object that hits) is;
    /// `None` when it is not known here.
    pub(super) fn attacker_at(&mut self, attacker: u64) -> Option<Position> {
        match self.mobs.get(attacker) {
            Some(mob) => Some(mob.position),
            None => self
                .player_by_number(attacker)
                .and_then(|entity| self.world.get::<Body>(entity))
                .map(|body| body.motion.position())
                .or_else(|| self.ghost(attacker).map(|(_, ghost)| ghost.position))
                .or_else(|| self.hit_source(attacker).map(|(_, at)| at)),
        }
    }

    /// A player's unblocked hit of stagger `stagger` from `attacker` lands on mob `target` of
    /// this sim at `now_ms`: the mob's grit takes it ([`Mobs::grit_hit`]), and its stagger
    /// faces the side the attacker stands on.
    pub(super) fn grit_hit(&mut self, target: u64, attacker: u64, stagger: f32, now_ms: u64) {
        let from = self.attacker_at(attacker);
        self.mobs.grit_hit(target, stagger, from, now_ms);
    }

    /// The player with entity number `number`.
    pub(super) fn player_by_number(&mut self, number: u64) -> Option<Entity> {
        let mut query = self.world.query::<(Entity, &Player)>();
        query
            .iter(&self.world)
            .find(|(_, player)| player.number == number)
            .map(|(entity, _)| entity)
    }

    /// Starts the swings `started` at `now_ms`, server time `server_ms` (their animation) and
    /// gives the swings that hit now: each lands its mob's hit delay after its start (retail: the
    /// hit came a fixed time after the attack started, per creature; creature-animation note,
    /// section 5.1).
    pub(super) fn swings_landing(
        &mut self,
        started: Vec<MobAttackIntent>,
        now_ms: u64,
        server_ms: u64,
    ) -> Vec<(MobAttackIntent, Option<MoveHit>)> {
        for swing in started {
            let pending = |lands_after_ms: u64, hit| PendingMobSwing {
                lands_ms: now_ms.saturating_add(lands_after_ms),
                started_ms: server_ms,
                swing: swing.clone(),
                hit,
            };
            match (swing.mob_move, &swing.strike) {
                (Some(mob_move), _) => {
                    self.mob_timelines
                        .play(swing.mob, mob_move.fragment, mob_move.length_ms);
                    for hit in mob_move.hits {
                        self.swings.push(pending(hit.at_ms, Some(*hit)));
                    }
                }
                // A damage window hits when it comes; its tree plays the attack.
                (None, Some(_)) => self.swings.push(pending(0, None)),
                (None, None) => {
                    self.mob_timelines.attacked(swing.mob);
                    self.swings
                        .push(pending(self.mobs.hit_delay_ms(swing.mob), None));
                }
            }
        }
        let (landing, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.swings)
            .into_iter()
            .partition(|pending| now_ms >= pending.lands_ms);
        self.swings = later;
        landing
            .into_iter()
            // A mob that died or reeled from a player's hit before its swing landed does not hit.
            .filter(|pending| {
                self.mobs
                    .health(pending.swing.mob)
                    .is_some_and(|health| health > 0)
                    && !self
                        .mob_timelines
                        .reeled_since(pending.swing.mob, pending.started_ms)
            })
            .map(|pending| (pending.swing, pending.hit))
            .collect()
    }

    /// Whether the swing `intent` of a mob at `at` reaches its target's body at `body`. A mob
    /// with a reach (its damage window's, or its pace's) lunges first (a damage window's reach
    /// has no lunge: its `Homing` clips moved the body in, `crate::mob_homing`), when the target is within
    /// its lunge turn of where it aimed: toward the body, up to its longest lunge, to where it
    /// stops or the bodies touch; then its wedge must touch the body (collision note: every
    /// retail mob hit landed 0.79 to 1.65 m from the player). A paced mob without one hits
    /// within its gait's swing start plus [`crate::mobs::SWING_HIT_MARGIN_M`].
    fn mob_swing_reaches(
        &mut self,
        intent: &MobAttackIntent,
        at: Position,
        body: Position,
    ) -> bool {
        let capsule = self.mobs.capsule(intent.mob);
        // A damage window's shape reaches from the front of the body (`mob_ai::window_reach`);
        // the wedge's reach starts at the body's middle.
        let reach = intent
            .strike
            .as_ref()
            .map(|strike| MobReach {
                reach_m: strike.reach.reach_m + capsule.radius_m,
                ..strike.reach
            })
            .or_else(|| self.mobs.reach(intent.mob));
        let Some(reach) = reach else {
            return self
                .mobs
                .hit_reach_m(intent.mob)
                .is_some_and(|reach_m| body.horizontal_distance(at) <= reach_m);
        };
        let aim = yaw_toward(at, intent.target_at);
        let toward = yaw_toward(at, body);
        let (from, facing) = if turn(aim, toward).abs() <= reach.lunge_turn_rad {
            let stop_m = capsule.radius_m + PLAYER_CAPSULE.radius_m + LUNGE_GAP_M;
            let near = capsule.nearest(self.mobs.body_centre(intent.mob, at), body);
            let lunge_m = (body.horizontal_distance(near) - stop_m).clamp(0.0, reach.lunge_max_m);
            let from = self
                .mobs
                .lunge_over(intent.mob, body, lunge_m, &*self.mob_ground)
                .unwrap_or(at);
            (from, toward)
        } else {
            (at, aim)
        };
        Wedge {
            from: self.mobs.centre_facing(intent.mob, from, Some(facing)),
            own: self.mobs.capsule_facing(intent.mob, Some(facing)),
            facing,
            reach_m: reach.reach_m,
            half_arc_rad: MOB_SWING_HALF_ARC_RAD,
        }
        .touches(body, PLAYER_CAPSULE)
    }

    /// What the held effects of player `entity` keep it from doing (`Stunned`, `NoDodge`,
    /// `Silenced`), and its hit reaction: until the reaction's free point it can neither
    /// attack, block, dodge nor use an ability (`player.grid`, `From="Reaction"`: the attacks,
    /// the dodge, the block and the uses start at `CanTransition`).
    pub(super) fn player_control(&self, entity: Entity) -> Control {
        let effects = self.effect_control(entity);
        let reacting = self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| vitals.reaction.is_some());
        effects.with(Control {
            stunned: reacting,
            ..Control::default()
        })
    }

    /// What the held effects of player `entity` alone keep it from doing.
    fn effect_control(&self, entity: Entity) -> Control {
        self.world
            .get::<Player>(entity)
            .map_or_else(Control::default, |player| {
                player.status_effects.control(&self.content.status_effects)
            })
    }

    /// The crit chance and multiplier of player `entity`'s hits with `weapon`: the weapon's, plus
    /// its held effects' `CritChanceModifier` and `CritDamageModifier`.
    fn player_crit(&self, entity: Entity, weapon: &WeaponRow) -> (f64, f64) {
        let (chance, damage) = self
            .world
            .get::<Player>(entity)
            .map_or((0.0, 0.0), |player| {
                player
                    .status_effects
                    .crit_mods(&self.content.status_effects)
            });
        (
            (weapon.crit_chance + chance).clamp(0.0, 1.0),
            weapon.crit_multiplier + damage,
        )
    }

    /// `W` of a hit of player `entity` with `weapon`: the multiple of the weapon's damage from
    /// the player's level and from each attribute the weapon scales with
    /// ([`nw_content::attribute_damage::AttributeDamage::scaling`]). An attribute counts with
    /// the points its held effects add (food). Unknown: attribute points of worn gear are not
    /// counted (the sim does not read them).
    pub(super) fn damage_scaling(&self, entity: Entity, weapon: &WeaponRow) -> f64 {
        self.level_and_attributes(entity)
            .map_or(PLAIN_DAMAGE_FACTOR, |(level, values)| {
                self.content
                    .attribute_damage
                    .scaling(level, values, weapon.scaling)
            })
    }

    /// The level (from 1, as the damage and heal rules count it) and the attribute values (by
    /// attribute id, with the points its held effects add: food) of player `entity`.
    pub(super) fn level_and_attributes(
        &self,
        entity: Entity,
    ) -> Option<(u32, [u32; ATTRIBUTE_COUNT])> {
        let content = &self.content;
        let player = self.world.get::<Player>(entity)?;
        // The progression counts levels from 0; the damage rule from 1.
        let level = content.progression.level_of(player.experience) + 1;
        let mut values = [0; ATTRIBUTE_COUNT];
        for (index, value) in values.iter_mut().enumerate() {
            let id = u32::try_from(index).unwrap_or(u32::MAX);
            *value = player
                .attributes
                .value(&content.progression.points, id)
                .saturating_add(
                    player
                        .status_effects
                        .attribute_bonus(&content.status_effects, index),
                );
        }
        Some((level, values))
    }

    /// The share the equip load of player `entity` adds to the damage of its hits
    /// (`EquipLoadDamageMult*`: light 0.15, medium 0, heavy -0.15 in build 25810808).
    fn equip_load_damage(&self, entity: Entity) -> f64 {
        self.world
            .get::<Player>(entity)
            .and_then(|player| player.status_effects.equip_load())
            .map_or(0.0, |load| self.content.equip_load_damage(load))
    }

    /// The multiple of player `entity`'s armor against a hit of `category` from its held effects
    /// (`PhysicalArmor`, `ElementalArmor`).
    fn player_armor_scale(&self, entity: Entity, category: DamageCategory) -> f64 {
        self.world.get::<Player>(entity).map_or(1.0, |player| {
            player.status_effects.armor_scale(
                &self.content.status_effects,
                category != DamageCategory::Elemental,
            )
        })
    }

    /// The share of a hit of `category` by `attacker` that the worn armor of player `number`
    /// takes off ([`armor_share`] of [`SimWorld::player_armor`] against
    /// [`SimWorld::attacker_gear_score`]).
    pub(super) fn worn_armor_share(
        &mut self,
        number: u64,
        attacker: u64,
        category: DamageCategory,
    ) -> f64 {
        armor_share(
            self.player_armor(number, category),
            self.attacker_gear_score(attacker),
        )
    }

    /// The gear score of `attacker` that a defender's armor mitigates: a mob's level row's
    /// `GearScore` (`VitalsLevelData`), a player's weapon in the hand; else (a player of another
    /// sim, a player with no weapon) the weakest weapon gear score, `Min Possible Weapon Gear
    /// Score` (Inferred).
    fn attacker_gear_score(&mut self, attacker: u64) -> u32 {
        let mob = self
            .mobs
            .level(attacker)
            .or_else(|| self.encounter_objects.defended_level(attacker))
            .and_then(|level| self.combat.data.level(level))
            .map(|row| row.gear_score);
        let player = self.player_by_number(attacker).and_then(|entity| {
            let (_, gear_score) = self
                .world
                .get::<Player>(entity)?
                .gear
                .as_ref()?
                .main_weapon()?;
            Some(gear_score)
        });
        mob.or(player)
            .unwrap_or(nw_sim_core::combat::MIN_WEAPON_GEAR_SCORE)
    }

    /// The armor rating of player `number` against a hit of `category`: over its worn armor
    /// items, each item's share of a set (`ArmorRatingScaleFactor`) times its set's physical or
    /// elemental scale factor times the rating of its gear score ([`armor_rating`];
    /// `ArmorItemDefinitions`). Inferred: the pieces add. Retail check: the four starter pieces
    /// of gear score 75 (the helmet comes later) against a level 1 sailor (gear score 50) keep
    /// 0.6091 of a hit; retail kept 0.6006 (live capture 2026-09-12, 3601 scale), 1.4 % apart.
    /// A player of another sim (a ghost) rates by the items that show on it, at their base gear
    /// score (Inferred: a ghost carries no gear score).
    fn player_armor(&mut self, number: u64, category: DamageCategory) -> f64 {
        let entity = self.player_by_number(number);
        let worn: Vec<(&str, u32)> =
            match entity.and_then(|entity| self.world.get::<Player>(entity)?.gear.as_ref()) {
                Some(gear) => {
                    let visible = gear.visible_items();
                    ARMOR_SLOTS
                        .iter()
                        .filter_map(|slot_id| {
                            let gear_score = visible
                                .iter()
                                .find(|item| item.slot == *slot_id)?
                                .item?
                                .gear_score;
                            Some((gear.worn_item(*slot_id)?, gear_score))
                        })
                        .collect()
                }
                None => self
                    .ghost(number)
                    .and_then(|(_, ghost)| ghost.player)
                    .map(|player| {
                        player
                            .items
                            .iter()
                            .flatten()
                            .filter(|item| ARMOR_SLOTS.contains(&u32::from(item.slot)))
                            .filter_map(|item| {
                                let kit = self.content.kits.item_at(item.item_index)?;
                                Some((kit.item_id.as_str(), kit.gear_score))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            };
        worn.into_iter()
            .filter_map(|(item, gear_score)| {
                let armor = self.combat.data.armor_of_item(item)?;
                let scale = if category == DamageCategory::Elemental {
                    armor.elemental_scale
                } else {
                    armor.physical_scale
                };
                Some(armor.rating_share * scale * armor_rating(gear_score))
            })
            .sum()
    }

    /// How the hit `intent` of a mob, of the move hit `move_hit` when it has one, lands on the
    /// player `defender`, from its damage rows: the row's damage type and affix, its multiple, and
    /// the stamina a block takes ([`AttackRow::block_stamina`], with the weapon's `BlockStability`
    /// of a defender of this sim, else of the config's weapon: a player of another sim blocks
    /// there). The row is the damage window's (its multiple is the row's coefficient,
    /// [`crate::mobs::ROW_CARRIES_ATTACK`]), or a paced mob's move row over its attack row (which
    /// the pace's attack factor fits), times its second phase's multiple. A mob without rows the
    /// tables have hits with [`DEFAULT_HIT_TAG`] and takes [`DEFAULT_BLOCK_STAMINA`].
    fn mob_hit_style(
        &self,
        intent: &MobAttackIntent,
        move_hit: Option<MoveHit>,
        defender: Option<Entity>,
    ) -> MobHitStyle {
        let data = &self.combat.data;
        let plain = MobHitStyle::PLAIN;
        // The mob's empower buffs raise what a block takes (`StaminaDamageModifier`).
        // A multiple near 1.
        let empower = self.mob_effects.get(&intent.mob).map_or(1.0, |effects| {
            effects.block_stamina_scale(&self.content.status_effects) as f32
        });
        let stability = defender.map_or(data.weapon().block_stability, |defender| {
            self.hand_weapon(defender).block_stability
        });
        if let Some(strike) = &intent.strike {
            let Some(row) = data.mob_attack(&strike.table, &strike.row) else {
                tracing::warn!(mob = intent.mob, ?strike, "mob damage row missing");
                return plain;
            };
            let weapon = strike
                .weapon
                .as_deref()
                .and_then(|weapon| data.weapon_of_item(weapon));
            let incoming = self.incoming_hit(intent.mob, defender, row);
            let block_stamina = weapon
                // A few dozen stamina points.
                .map_or(DEFAULT_BLOCK_STAMINA, |weapon| {
                    row.block_stamina(weapon, stability) as f32
                });
            return MobHitStyle {
                tag: row.damage_type.unwrap_or(DEFAULT_HIT_TAG),
                affix: row.affix,
                damage_scale: row.coefficient,
                block_stamina: block_stamina * empower,
                row: Some(RowKey::of(&row.table, &row.damage_id)),
                ranged: false,
                blockable: row.blockable,
                category: row.category,
                power_level: incoming.power_level,
                hit_stun: incoming.hit_stun,
                // A stagger of a few hundred.
                stagger: weapon.map_or(0.0, |weapon| row.stagger(weapon) as f32),
                // A count of a few hits.
                breakout: row.stun_breakout as f32,
            };
        }
        let mob = intent.mob;
        let Some(attack) = self.mobs.attack(mob) else {
            return plain;
        };
        let attack_row = data.table_attack(attack.table, attack.row);
        let row = match move_hit {
            Some(hit) => data.table_attack(attack.table, hit.row),
            None => attack_row,
        };
        let weapon = data.weapon_of_item(attack.weapon);
        let (Some(row), Some(attack_row), Some(weapon)) = (row, attack_row, weapon) else {
            tracing::warn!(mob, ?attack, "mob attack rows missing");
            return plain;
        };
        let phase_mult = self
            .mobs
            .phase_two(mob)
            .map_or(1.0, |phase| phase.damage_mult);
        let incoming = self.incoming_hit(mob, defender, row);
        MobHitStyle {
            tag: row.damage_type.unwrap_or(DEFAULT_HIT_TAG),
            affix: row.affix,
            damage_scale: row.coefficient / attack_row.coefficient * phase_mult,
            // A few dozen stamina points.
            block_stamina: row.block_stamina(weapon, stability) as f32 * empower,
            row: Some(RowKey::of(&row.table, &row.damage_id)),
            ranged: false,
            blockable: row.blockable,
            category: row.category,
            power_level: incoming.power_level,
            hit_stun: incoming.hit_stun,
            // A stagger of a few hundred.
            stagger: row.stagger(weapon) as f32,
            // A count of a few hits.
            breakout: row.stun_breakout as f32,
        }
    }

    /// How mob `mob`'s hit of `row` shakes player `defender` (`None`: a player ghost, whose
    /// level this sim does not have: the row's own): the row's `PowerLevel` and `HitStun`,
    /// shifted by the levels the mob stands above the player
    /// ([`nw_content::combat::CombatData::incoming_hit`]).
    fn incoming_hit(&self, mob: u64, defender: Option<Entity>, row: &AttackRow) -> IncomingHit {
        let progression = &self.content.progression;
        let disparity = defender
            .and_then(|defender| self.world.get::<Player>(defender))
            .map(|player| progression.level_of(player.experience))
            .zip(self.mobs.level(mob))
            .map_or(0, |(own, mob)| i64::from(mob) - i64::from(own));
        self.combat.data.incoming_hit(row, disparity)
    }

    /// How the player `entity` (number `target`) takes the hit of `amount` of `attacker` (a mob,
    /// or a player's PvP hit) whose block takes the stamina of `blow`: the health it takes and
    /// how its block met the hit, or `None` when it takes none.
    ///
    /// - A player whose client has not spawned into the world yet takes no hit (spawn
    ///   protection: it would die at the loading screen otherwise).
    /// - A swing into a dodge roll misses: retail sends no hit message then.
    /// - A held block with stamina takes the hit's block stamina and no health; in the tutorial
    ///   retail sends 2218 `blocked` 1 with no 3601, in the open world only the stamina change
    ///   (newchar-retail 1353915: `cur` 100 to 86.8, no 2218, no 3601).
    /// - The blocked hit that takes the last stamina breaks the guard: it takes half its health
    ///   and the block ends until the key is let go (newchar-retail 422387: `cur` 24.265 to 0,
    ///   2218 `blocked` 1 and a 3601 of 17.025, the same attack unblocked 34.05; `isBlockActive`
    ///   0 at 422423 while the key stayed held).
    /// - In the tutorial every other hit comes with 2218 `blocked` 0; retail sent no 2218 in the
    ///   open world (0 of 34 hits in general-other-01, none in newchar-retail after 764894).
    /// - A projectile's hit (`blow`'s flag) is blocked only by a weapon with `CanBlockRanged`
    ///   ([`SimWorld::ranged_block_of`]): its block takes the block stamina times
    ///   `RangedBlockStaminaDamageScaling`, and `RangedBlockHealthDamageScaling` of the health
    ///   passes it (Inferred from the data: no retail ranged block was captured).
    /// - A block fires the player's `OnBlockedHitTaken` passives, a guard break its
    ///   `OnBlockBreak` ones ([`super::passives`]); the hit's row `row` is known for a mob of
    ///   this sim.
    /// - A held block that takes the whole hit plays its hit reaction here
    ///   ([`super::hit_reaction`]: the upper-body shake); a hit that passes plays it where it
    ///   lands ([`SimWorld::shake`]).
    fn defend(
        &mut self,
        entity: Entity,
        (target, attacker): (u64, u64),
        (amount, row): (u32, Option<RowKey>),
        blow: Blow,
        now_ms: u64,
    ) -> Option<(u32, Option<Guard>)> {
        let vitals = *self.world.get::<Vitals>(entity)?;
        if !vitals.spawned {
            return None;
        }
        if vitals
            .invulnerable_ms
            .is_some_and(|(from, until)| from <= now_ms && now_ms < until)
        {
            tracing::debug!(attacker, target, "hit on a player missed: dodge");
            self.run_passives(
                (entity, attacker),
                &[Trigger::HitTakenWhileInvulnerable],
                (row, 0),
                now_ms,
            );
            return None;
        }
        let tutorial = self.is_tutorial();
        let ranged_block = blow.ranged.then(|| self.ranged_block_of(entity));
        let (can_block, block_stamina, passes) = match ranged_block {
            None => (blow.blockable, blow.stamina, 0.0),
            Some(None) => (false, blow.stamina, 1.0),
            Some(Some(block)) => (
                blow.blockable,
                // A few dozen stamina points.
                blow.stamina * block.stamina_scale as f32,
                block.health_scale,
            ),
        };
        let mut player = self.world.get_mut::<Player>(entity)?;
        let block_up = !player
            .attack_playing
            .as_ref()
            .is_some_and(|playing| playing.block_disabled(now_ms));
        let guard = (can_block && vitals.blocking() && block_up && player.stamina.current() > 0.0)
            .then(|| player.stamina.blocked_hit(block_stamina));
        let stamina = player.stamina.current();
        let connection = player.connection.clone();
        tracing::debug!(
            attacker,
            target,
            block_key = vitals.block_key,
            guard_broken = vitals.guard_broken,
            ?guard,
            stamina,
            amount,
            "hit on a player"
        );
        if tutorial {
            self.send_reliable(
                connection,
                &ServerMessage::MeleeHit(MeleeHitMsg::on(target, guard.is_some())),
            );
        }
        let passed = match guard {
            // A hit of a few hundred points.
            Some(Guard::Held) => {
                Some((f64::from(amount) * passes).round() as u32).filter(|passed| *passed > 0)
            }
            Some(Guard::Broken) => {
                self.world.get_mut::<Vitals>(entity)?.guard_broken = true;
                Some(amount / BROKEN_GUARD_DAMAGE_DIVISOR)
            }
            None => Some(amount),
        };
        if guard.is_some() {
            self.outpost_rush_blocked(target, amount.saturating_sub(passed.unwrap_or(0)));
        }
        let trigger = match guard {
            Some(Guard::Held) => Some(Trigger::BlockedHitTaken),
            Some(Guard::Broken) => Some(Trigger::BlockBreak),
            None => None,
        };
        if let Some(trigger) = trigger {
            self.run_passives(
                (entity, attacker),
                &[trigger],
                (row, passed.unwrap_or(0)),
                now_ms,
            );
        }
        // The hit fills the player's heart rune: its row's `HitRuneCharge`, or
        // `HitBlockedRuneCharge` for a block that held.
        if let Some(row) = row {
            let charge = self.combat.data.rune_charge(row);
            let points = if matches!(guard, Some(Guard::Held)) {
                charge.hit_blocked
            } else {
                charge.hit
            };
            if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                // A charge of some points.
                #[allow(clippy::cast_possible_truncation, reason = "charge points up to 100")]
                player.abilities.charge.gain(points as f32);
            }
        }
        if passed.is_none() {
            // A block that took the whole hit lands nothing, and still shakes the upper body
            // (Observed, newchar 2026-09-18: `22=20` after the blocked 2218 at 414.090 s).
            self.react_to_hit(entity, attacker, blow, guard, now_ms);
        }
        passed.map(|amount| (amount, guard))
    }

    /// The hit reaction of the hit of `attacker` (a mob or a player) that `outcome` landed on
    /// player `entity` with `blow` and `guard` ([`super::hit_reaction`]): a hit that left the
    /// player alive shakes it.
    fn shake(
        &mut self,
        entity: Entity,
        attacker: u64,
        (blow, guard): (Blow, Option<Guard>),
        outcome: Option<&AttackOutcome>,
        now_ms: u64,
    ) {
        if matches!(outcome, Some(AttackOutcome::Hit { .. })) {
            self.react_to_hit(entity, attacker, blow, guard, now_ms);
        }
    }

    /// A mob hit from another sim on player `target` of this one, with `blow` (its block stamina
    /// and whether it is a projectile's): it takes its block and dodge here, where the player's
    /// state is, then lands. Returns `None` when it takes no health
    /// (see [`SimWorld::defend`]) or the player is not here.
    pub fn remote_mob_hit(
        &mut self,
        target: u64,
        attacker: u64,
        amount: u32,
        blow: Blow,
        now_ms: u64,
    ) -> Option<AttackOutcome> {
        let entity = self.player_by_number(target)?;
        let (amount, guard) =
            self.defend(entity, (target, attacker), (amount, None), blow, now_ms)?;
        let outcome = self.apply_hit(target, attacker, amount, 0, now_ms);
        self.shake(entity, attacker, (blow, guard), outcome.as_ref(), now_ms);
        if outcome.is_some() {
            self.run_passives(
                (entity, attacker),
                &[Trigger::HitTaken],
                (None, amount),
                now_ms,
            );
        }
        outcome
    }

    /// Applies the mobs' hits on the players of this sim; a hit on a player ghost goes to its
    /// sim. A swing of a damage window that does not reach its target is judged again each tick
    /// while its window is open: the body still moves in by its `Homing` clips then. Judged
    /// once at the window's start, the beach first mate's `Attack_Close_2H_Axe_05` (window
    /// 0.650 to 1.067 s, homing move 0.600 to 0.833 s) missed a player 2.6 m away who stood
    /// still (live 2026-11-26 00:22). Retail: 5 hits of that attack landed 687 to 779 ms after
    /// its start, inside the window and after its start, from starts up to 3.07 m away.
    pub(super) fn mob_hits(
        &mut self,
        intents: Vec<(MobAttackIntent, Option<MoveHit>)>,
        now_ms: u64,
    ) -> Vec<AttackOutcome> {
        let mobs = &self.mobs;
        self.swing_hits
            .retain(|mob, _| mobs.health(*mob).is_some_and(|health| health > 0));
        // A mob that died or reeled since its first miss does not hit any more.
        let waiting: Vec<_> = std::mem::take(&mut self.open_swings)
            .into_iter()
            .filter(|open| {
                self.mobs
                    .health(open.swing.mob)
                    .is_some_and(|health| health > 0)
                    && !self
                        .mob_timelines
                        .reeled_since(open.swing.mob, open.since_ms)
            })
            .map(|open| (open.swing, open.hit, Some(open.since_ms)))
            .collect();
        intents
            .into_iter()
            .map(|(intent, move_hit)| (intent, move_hit, None))
            .chain(waiting)
            .filter_map(|(intent, move_hit, waits_since_ms)| {
                if EncounterObjects::is_object(intent.target) {
                    self.mob_hit_on_object(&intent, move_hit, now_ms);
                    return None;
                }
                let defender = self.player_by_number(intent.target);
                let (amount, style, at) = self.mob_intent_hit(&intent, move_hit, defender)?;
                if waits_since_ms.is_none() {
                    // The row and its block stamina let a guard break be checked against the
                    // damage table (live 2026-12-12: heavy hits took 40 to 58 stamina).
                    tracing::debug!(
                        mob = intent.mob,
                        target = intent.target,
                        x = at.x,
                        y = at.y,
                        z = at.z,
                        amount,
                        attack = intent.strike.as_ref().map(|strike| strike.row.as_str()),
                        block_stamina = style.block_stamina,
                        "mob attack"
                    );
                }
                if let Some(clip) = intent
                    .strike
                    .as_ref()
                    .and_then(|strike| strike.ranged.as_ref())
                {
                    self.fire_mob_shot(&intent, clip, amount, style, at, now_ms);
                    return None;
                }
                if let Some(entity) = defender {
                    // A swing at a player who moved away misses: retail sends no hit message.
                    let body = self.world.get::<Body>(entity)?.motion.position();
                    if !self.mob_swing_reaches(&intent, at, body) {
                        let open = intent
                            .strike
                            .as_ref()
                            .and_then(|strike| strike.open_until_ms)
                            .is_some_and(|until_ms| now_ms < until_ms);
                        if open {
                            self.open_swings.push(OpenMobSwing {
                                since_ms: waits_since_ms.unwrap_or(self.server_ms),
                                swing: intent,
                                hit: move_hit,
                            });
                            return None;
                        }
                        tracing::debug!(
                            mob = intent.mob,
                            attack = intent.strike.as_ref().map(|strike| strike.row.as_str()),
                            reason = "out of reach",
                            distance = at.horizontal_distance(body),
                            dz = body.z - at.z,
                            "mob attack not started"
                        );
                        return None;
                    }
                }
                // The other windows of a key that hit already are the same hit.
                let first = intent
                    .strike
                    .as_ref()
                    .and_then(|strike| strike.hit.as_ref())
                    .is_none_or(|hit| {
                        self.swing_hits
                            .entry(intent.mob)
                            .or_default()
                            .first(hit, intent.target)
                    });
                if !first {
                    return None;
                }
                self.land_mob_hit(intent.target, intent.mob, amount, style, now_ms)
            })
            .collect()
    }

    /// The amount and style of the hit of `intent` on its target `defender` (`None`: a player
    /// ghost), and where the mob is: its attack's hit after the target's armor, scaled by its
    /// row and its effects.
    pub(super) fn mob_intent_hit(
        &mut self,
        intent: &MobAttackIntent,
        move_hit: Option<MoveHit>,
        defender: Option<Entity>,
    ) -> Option<(u32, MobHitStyle, Position)> {
        // The same hit for a player of this sim and one of another (a ghost).
        let style = self.mob_hit_style(intent, move_hit, defender);
        // The player's rend effects lower its armor; a ghost's take theirs at home.
        let armor_share = rent_share(
            self.worn_armor_share(intent.target, intent.mob, style.category),
            defender.map_or(1.0, |defender| {
                self.player_armor_scale(defender, style.category)
            }),
            style.category,
        );
        let (amount, at) = self.mob_hit_through(intent, &style, armor_share)?;
        Some((amount, style, at))
    }

    /// The amount of the hit of `intent` in `style` once `armor_share` of it is taken off, and
    /// where the mob is: its attack's hit ([`SimWorld::hit_source`]), scaled by its row and its
    /// effects.
    fn mob_hit_through(
        &self,
        intent: &MobAttackIntent,
        style: &MobHitStyle,
        armor_share: f64,
    ) -> Option<(u32, Position)> {
        let (attack, at) = self.hit_source(intent.mob)?;
        let hit = mob_hit(&attack, armor_share);
        let scaled =
            f64::from(hit.amount) * style.damage_scale * self.mob_hit_scale(intent.mob, style.tag);
        // A hit of a few hundred points.
        Some((scaled.round() as u32, at))
    }

    /// The hit of `intent` on the defended start object it targets
    /// ([`super::encounter_roots::EncounterObjects::hurt`]), at `now_ms`: its row's hit after
    /// the armor of the object's vitals level against the mob's gear score, as a player's hit on
    /// a mob takes its level's armor (Inferred: the structure's own `PhysicalMitigation` and
    /// `ABS` cells are not read, as for a mob). Inferred: it lands when its window comes, with
    /// no reach check (the tree starts the structure attack within 2.25 m of the object, which
    /// does not move), and a ranged clip's shot lands at once.
    fn mob_hit_on_object(
        &mut self,
        intent: &MobAttackIntent,
        move_hit: Option<MoveHit>,
        now_ms: u64,
    ) {
        let Some(armor) = self
            .encounter_objects
            .defended_level(intent.target)
            .and_then(|level| self.combat.data.level(level))
            .copied()
        else {
            return;
        };
        let style = self.mob_hit_style(intent, move_hit, None);
        let gear_score = self.attacker_gear_score(intent.mob);
        let share = rent_share(
            armor_share(mob_armor(&armor, style.category), gear_score),
            1.0,
            style.category,
        );
        let Some((amount, _)) = self.mob_hit_through(intent, &style, share) else {
            return;
        };
        if self.encounter_objects.hurt(intent.target, amount, now_ms) {
            tracing::debug!(
                mob = intent.mob,
                object = intent.target,
                amount,
                health = self.encounter_objects.defended_health(intent.target),
                "mob hit a defended object"
            );
        }
    }

    /// Lands a mob's hit of `amount` in `style` on the player `target`: on a player of this sim
    /// it takes the block and dodge ([`SimWorld::defend`]) and its row's status effects; a hit
    /// on a player ghost goes to its sim.
    pub(super) fn land_mob_hit(
        &mut self,
        target: u64,
        mob: u64,
        amount: u32,
        style: MobHitStyle,
        now_ms: u64,
    ) -> Option<AttackOutcome> {
        if let Some(entity) = self.player_by_number(target) {
            // The player's passives that a hit taken fires lower it.
            let taken = self
                .passive_hit_mods(entity, mob, &[Trigger::HitTaken], style.row, now_ms)
                .taken_scale();
            // A hit of a few hundred points.
            let amount = (f64::from(amount) * taken).round() as u32;
            let (amount, guard) = self.defend(
                entity,
                (target, mob),
                (amount, style.row),
                style.blow(),
                now_ms,
            )?;
            let outcome = self.apply_hit_with(target, mob, amount, 0, now_ms, Some(&style));
            self.shake(entity, mob, (style.blow(), guard), outcome.as_ref(), now_ms);
            if outcome.is_some() {
                self.player_hit_effects_taken(entity, mob, style.row, amount);
                self.run_passives(
                    (entity, mob),
                    &[Trigger::HitTaken],
                    (style.row, amount),
                    now_ms,
                );
            }
            return outcome;
        }
        let (owner, ghost) = self.ghost(target)?;
        let owner = owner.clone();
        ghost.mob.is_none().then(|| {
            AttackOutcome::Remote(self.remote_hit(
                owner,
                (target, mob),
                (amount, 0),
                RemoteBlow::Mob(style.blow()),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use nw_sim_core::MobState;
    use nw_sim_core::cage_runner::{LOCK_COMPONENT_FLAG, TARGET_LOCK_FLAGS};

    use super::*;
    use crate::combat::RespawnRefusal;
    use crate::combat::test_support::{TEST_PLAYER_HEALTH, test_data_of};
    use crate::combat::tests::test_combat;
    use crate::config::tests::committed;
    use crate::mobs::{VitalsSpawn, mob_entity};
    use crate::world::duel::tests::{statuses, winner};
    use crate::world::game_mode_entity::PLAYING_STATUS;
    use crate::world::gear::{self, Gear, HandMove};
    use crate::world::tests::{
        BORDER_X, CELL_M, MANY, MAX_PLAYERS, NOW, RUN_DONE_MS, SERVER_TIME, admit_at,
        camera_record, connection, join, messages_to, replace_combat, replace_combat_data,
        run_at_a_mob, settings, slot, standing, states_of, table, test_spawn, tick,
        world_for_a_run, world_with_spawns, world_with_spawns_in,
    };
    use crate::world::{MAX_INPUT_FRAME_S, MoveError, TickOutput, WorldSettings};
    use nw_bus::{Ghost, MobGhost, Point};
    use nw_content::combat::{CombatData, CombatRows};
    use nw_content::player_attacks::stance_key;
    use nw_messages::client_input::INPUT_FRAME_S;
    use nw_messages::{
        BodyCodec, ClientControls, ClientKey, CombatEffectMsg, DamageDealtMsg, DeathRecapMsg,
        FacetHeader, InputDevice, RAW_ID_LEN, ServerMessage, SlotBits, SpreadHit,
    };

    const LIGHT: &str = "1H_Sword_Attack1";
    /// Yaw toward -x: player 1 of [`fight`] stands east of the mob and faces it.
    const FACING_WEST: f32 = std::f32::consts::FRAC_PI_2;
    const FACING_EAST: f32 = -std::f32::consts::FRAC_PI_2;
    const MOB_X: f32 = CELL_M / 2.0;
    /// 64 x 1.0 x (1 - 0.35), rounded.
    const SWORD_HIT: u32 = 42;
    const MOB_HEALTH: u32 = 1000;
    const INTERVAL_MS: u64 = crate::config::DEFAULT_MIN_ATTACK_INTERVAL_MS;
    const TICK_MS: u64 = 33;
    const MOB_RESPAWN_MS: u64 = crate::config::DEFAULT_MOB_RESPAWN_MS;
    /// The committed `min_respawn_ms`.
    const MIN_RESPAWN_MS: u64 = 2_000;
    /// Far beyond any wait.
    const LONG_AFTER_MS: u64 = 60_000;
    const LETHAL: u32 = 100_000;
    /// A distance from the mob's middle that the sword's light swing reaches: its capsule's
    /// middle passes 1.06 m ahead of the root, 0.3 m long each way and 0.3 m round, and the test
    /// mob is 0.5 m round (`player-attacks-25810808.json`).
    const SWORD_REACH_M: f32 = 1.2;

    fn mob() -> u64 {
        mob_entity(0)
    }

    /// A world with one mob and player 1 two metres from it.
    fn fight() -> SimWorld {
        fight_at(MOB_X + 2.0)
    }

    /// A world with one mob and player 1 at `x`.
    fn fight_at(x: f32) -> SimWorld {
        fight_in(world_with_spawns(vec![test_spawn(MOB_X)]), x)
    }

    /// [`fight`] on the tutorial level.
    fn tutorial_fight() -> SimWorld {
        let mut tutorial = settings(MANY, MAX_PLAYERS);
        tutorial.level = nw_messages::TUTORIAL_LEVEL;
        fight_in(
            world_with_spawns_in(tutorial, vec![test_spawn(MOB_X)]),
            MOB_X + 2.0,
        )
    }

    /// `world` with player 1 at `x`.
    fn fight_in(mut world: SimWorld, x: f32) -> SimWorld {
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x);
        world
    }

    fn health_of(world: &mut SimWorld, number: u64) -> Health {
        let entity = world.player_by_number(number).expect("player");
        world.world.get::<Vitals>(entity).expect("vitals").health
    }

    fn mob_health(world: &mut SimWorld) -> Health {
        world.mobs.get_mut(mob()).expect("mob").health
    }

    /// A record read at `ms` with the frame time of the client's 30 Hz input.
    const fn at_30_hz(ms: u64) -> (u64, u32) {
        (ms, ONE_RECORD_SHARE)
    }

    /// What one input record of a test does with a key (the attack key unless named), by the
    /// client's sets of the key on the record's device ([`ClientKey::sets`]).
    #[derive(Clone, Copy)]
    enum Key {
        /// The key goes down: its press set (each device's attack press holds the attack press
        /// input, `attack_primary` 555, and no hold input).
        Press,
        /// No attack input in the record: a key that is up, or one whose hold input the client
        /// cleared.
        Hold,
        /// The key goes up: its release set.
        Release,
        /// The key stays down: its hold set, with the hold input (`attack_primary_hold`, 191):
        /// each record of a held mouse key after its press (live 2026-12-02 23:03:47 UTC, a
        /// life staff: in 23 records of 23), and of a held pad trigger.
        Held,
    }

    impl Key {
        /// The controls of the record of `key` on `device`, and of the record before it.
        fn controls(self, key: ClientKey, device: InputDevice) -> (ClientControls, ClientControls) {
            let up = ClientControls::new(device);
            let down = up.clone().with_keys(&[key]);
            match self {
                Self::Press => (down, up),
                Self::Hold => (up.clone(), up),
                Self::Release => (up, down),
                Self::Held => (down.clone(), down),
            }
        }
    }

    /// Live 2026-12-03 00:23:41 UTC, a life staff: the hold input went off in the record after
    /// the press while the button stayed down; the client cast its light there. A stance whose
    /// lights come on a "not held" test starts the light in that record and nothing at the
    /// release input; a stance that waits for the release input starts it at the release.
    #[test]
    fn a_record_without_the_hold_input_lets_a_not_held_charge_go() {
        let keys_of = |light_when_not_held: bool| {
            let stance = Stance {
                light_when_not_held,
                ..sword()
            };
            let mut keys = AttackKeys::NONE;
            let ms = |counter: u16| NOW + u64::from(counter.saturating_mul(INPUT_RECORD_MS));
            let records = [
                Key::Press,
                Key::Held,
                Key::Hold,
                Key::Held,
                Key::Hold,
                Key::Release,
            ];
            (1..)
                .zip(records)
                .flat_map(|(counter, key)| {
                    let record = message(counter, &[key]).remove(0);
                    keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true)
                        .map(|attack| (counter, attack.kind))
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(keys_of(true), [(3, AttackKind::Light)]);
        assert_eq!(keys_of(false), [(6, AttackKind::Light)]);
    }

    /// Live 2026-11-17: a controller's attacks started nothing (94 releases, 5 presses): its
    /// trigger's press holds no `musicnote_chord_1` (168), the input the press reader read then.
    /// Its press holds `attack_primary` as a mouse press does
    /// ([`nw_messages::client_keys::ATTACK_PRESS_INPUT`]): a tap of the trigger is one attack.
    #[test]
    fn a_controller_trigger_tap_is_one_attack() {
        const HELD_RECORDS: u16 = 3;
        let stance = sword();
        let mut keys = AttackKeys::NONE;
        let ms = |counter: u16| NOW + u64::from(counter.saturating_mul(INPUT_RECORD_MS));
        let pad = |counter: u16, key: Key| {
            held_message(InputDevice::Pad, (ClientKey::Attack, &[]), counter, &[key]).remove(0)
        };
        let mut started = Vec::new();
        for counter in 1..=HELD_RECORDS {
            let key = if counter == 1 { Key::Press } else { Key::Held };
            let record = pad(counter, key);
            started.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
        }
        let release = pad(HELD_RECORDS + 1, Key::Release);
        started.extend(keys.record(
            Some(&stance),
            &release,
            at_30_hz(ms(HELD_RECORDS + 1)),
            true,
        ));
        assert_eq!(
            started.iter().map(|attack| attack.kind).collect::<Vec<_>>(),
            [AttackKind::Light],
            "one tap of the trigger: one light attack"
        );
        let mouse = |counter: u16, key: Key| message(counter, &[key]).remove(0);
        let mut mouse_keys = AttackKeys::NONE;
        assert!(mouse_keys.pressed_in(&mouse(1, Key::Press)));
        mouse_keys.note_down(&mouse(1, Key::Press));
        assert!(
            !mouse_keys.pressed_in(&mouse(2, Key::Held)),
            "a key already down is no new press"
        );
    }

    /// Fix plan 2026-12-10 step 10 (VM 12:47:34, hatchet lights): records that come in 10 to
    /// 40 ms late or early do not move a buffered step from its due record, and a press inside
    /// the new step's link counts from that record ([`AttackKeys::queued_due`]).
    #[test]
    fn a_queued_step_comes_due_in_its_record_however_late_the_records_arrive() {
        const ARRIVAL_JITTER_MS: [u64; 3] = [0, 20, 10];
        const JITTER_BASE_MS: u64 = 10;
        const ONE_RECORD: u16 = 1;
        const LAST_RECORD: u16 = 200;
        let stance = sword();
        let light = |step: usize| {
            stance
                .schedule(step)
                .and_then(|schedule| schedule.attack(AttackKind::Light))
                .expect("light")
        };
        let buffered = |attack: &BasicAttack| {
            *attack
                .links
                .iter()
                .find(|link| link.starts_at_ms.is_some())
                .expect("a buffered link")
        };
        let first_link = buffered(light(0));
        let second_link = buffered(light(first_link.step));
        // The records come in with jitter, and the clock of a 30 Hz record drifts from 33 ms.
        let ms = |counter: u16| {
            NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS)
                + ARRIVAL_JITTER_MS[usize::from(counter) % ARRIVAL_JITTER_MS.len()]
                - JITTER_BASE_MS
        };
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let mut keys = AttackKeys::NONE;
            let mut started: Vec<(u16, usize)> = Vec::new();
            let mut tap_at = vec![1];
            for counter in 1..=LAST_RECORD {
                let key = if tap_at.contains(&counter) {
                    Key::Press
                } else if tap_at.contains(&counter.wrapping_sub(ONE_RECORD)) {
                    Key::Release
                } else {
                    Key::Hold
                };
                let record =
                    held_message(device, (ClientKey::Attack, &[]), counter, &[key]).remove(0);
                if let Some(attack) =
                    keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true)
                {
                    started.push((counter, attack.step));
                    // The next press comes one record into the link of the step that started.
                    let link = if attack.step == 0 {
                        first_link
                    } else {
                        second_link
                    };
                    tap_at.push(counter + records_in(link.from_ms) + ONE_RECORD);
                }
            }
            let [
                (first_at, 0),
                (second_at, second_step),
                (third_at, third_step),
                ..,
            ] = started[..]
            else {
                panic!("{device:?}: {started:?}");
            };
            let due = |from: u16, link: nw_content::player_attacks::ComboLink| {
                from + records_in(link.starts_at_ms.expect("buffered"))
                    + BUFFERED_STEP_DELAY_RECORDS
            };
            assert_eq!(
                (second_at, second_step),
                (due(first_at, first_link), first_link.step),
                "{device:?}: {started:?}"
            );
            assert_eq!(
                (third_at, third_step),
                (due(second_at, second_link), second_link.step),
                "{device:?}: the press in the second step's link: {started:?}"
            );
        }
    }

    /// Held key study 2026-11-29: a retail key held after its charged attack charged the next
    /// step from the charged attack's first combo link, and charged again.
    #[test]
    fn a_key_held_past_its_charged_attack_charges_the_next_step_with_keyboard_and_pad() {
        const HOLD_RECORDS: u16 = 120;
        let stance = sword();
        let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let mut keys = AttackKeys::NONE;
            let mut started = Vec::new();
            for counter in 1..=HOLD_RECORDS {
                let key = if counter == 1 { Key::Press } else { Key::Held };
                let record =
                    held_message(device, (ClientKey::Attack, &[]), counter, &[key]).remove(0);
                started.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
            }
            assert!(started.len() >= 2, "{device:?}: {started:?}");
            assert!(
                started
                    .iter()
                    .all(|attack| attack.kind == AttackKind::Charged),
                "{started:?}"
            );
            let charged = stance
                .schedule(started[0].step)
                .and_then(|schedule| schedule.charged)
                .expect("charged attack");
            let link = charged.links[0];
            let next_charged_at = stance
                .schedule(link.step)
                .and_then(|schedule| schedule.charged_at_ms)
                .expect("charge");
            let due = started[0].started_ms
                + link.starts_at_ms.expect("buffered link")
                + u64::from(BUFFERED_STEP_DELAY_MS)
                + next_charged_at;
            assert_eq!(started[1].step, link.step);
            assert!(
                started[1].started_ms.abs_diff(due) <= u64::from(INPUT_RECORD_MS),
                "{} against {due}",
                started[1].started_ms
            );
        }
        // A release after the charged attack starts nothing; a new hold starts over.
        let mut keys = AttackKeys::NONE;
        let charged_records = u16::try_from(
            stance
                .charged_at_ms
                .expect("charge")
                .div_ceil(u64::from(INPUT_RECORD_MS)),
        )
        .expect("records");
        let mut started = Vec::new();
        for counter in 1..=charged_records + 2 {
            let key = if counter == 1 { Key::Press } else { Key::Held };
            let record = message(counter, &[key]).remove(0);
            started.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
        }
        let release = message(charged_records + 3, &[Key::Release]).remove(0);
        started.extend(keys.record(
            Some(&stance),
            &release,
            at_30_hz(ms(charged_records + 3)),
            true,
        ));
        assert_eq!(started.len(), 1, "{started:?}");
    }

    /// Attack motion study 2026-12-01: a retail key that went down before the light's links
    /// and stayed down charged the next step from the link's instant clip; one let go before
    /// the link started nothing.
    #[test]
    fn a_key_held_from_before_the_link_charges_the_next_step_with_keyboard_and_pad() {
        const EARLY_PRESS_RECORD: u16 = 8;
        const HOLD_RECORDS: u16 = 70;
        let stance = sword();
        let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        let light = stance.light.as_ref().expect("light attack");
        let link = light.links[0];
        let early_ms = u64::from(EARLY_PRESS_RECORD - 2) * u64::from(INPUT_RECORD_MS);
        assert!(
            early_ms < link.from_ms,
            "the second press comes before the first link"
        );
        for device in [InputDevice::Keys, InputDevice::Pad] {
            for let_go in [false, true] {
                let mut keys = AttackKeys::NONE;
                let mut started = Vec::new();
                for counter in 1..=HOLD_RECORDS {
                    // A tap, then the key down again before the link: held, or let go at once.
                    // `Key::Hold` carries no bit: with the key up it is a record without it.
                    let key = match counter {
                        1 | EARLY_PRESS_RECORD => Key::Press,
                        2 => Key::Release,
                        after if let_go && after == EARLY_PRESS_RECORD + 1 => Key::Release,
                        after if !let_go && after > EARLY_PRESS_RECORD => Key::Held,
                        _ => Key::Hold,
                    };
                    let record =
                        held_message(device, (ClientKey::Attack, &[]), counter, &[key]).remove(0);
                    started.extend(keys.record(
                        Some(&stance),
                        &record,
                        at_30_hz(ms(counter)),
                        true,
                    ));
                }
                if let_go {
                    assert_eq!(started.len(), 1, "a tap before the link: {started:?}");
                    continue;
                }
                assert!(started.len() >= 2, "{started:?}");
                assert_eq!(started[0].kind, AttackKind::Light);
                assert_eq!(started[1].kind, AttackKind::Charged);
                assert_eq!(started[1].step, link.step);
                let next_charged_at = stance
                    .schedule(link.step)
                    .and_then(|schedule| schedule.charged_at_ms)
                    .expect("charge");
                let due = started[0].started_ms
                    + link.starts_at_ms.expect("buffered link")
                    + next_charged_at;
                assert!(
                    started[1].started_ms.abs_diff(due) <= 2 * u64::from(INPUT_RECORD_MS),
                    "{} against {due}",
                    started[1].started_ms
                );
            }
        }
    }

    /// Live 2026-12-03 17:19:26 UTC (client trace, a great sword, records 1962 to 1986): a press
    /// whose hold input went off in the next record started the light there; the button stayed
    /// down, the hold input came on again, and the client charged the next step at the light's
    /// link instant clip plus one record and named that charge. A named charge starts its
    /// charged attack in the next record ([`AttackKeys::name_charge`]); one the client does not
    /// name waits its hold.
    #[test]
    fn a_key_held_through_its_light_charges_the_next_step_at_the_link() {
        const HOLD_RECORDS: u16 = 60;
        const HOLD_INPUT_BACK: u16 = 4;
        const LIGHT_RECORD: u16 = 2;
        let stance = Stance {
            light_when_not_held: true,
            ..sword()
        };
        let link = stance.light.as_ref().expect("light attack").links[0];
        let charge_record = LIGHT_RECORD
            + records_in(link.starts_at_ms.expect("buffered link"))
            + BUFFERED_STEP_DELAY_RECORDS;
        let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        let run = |named: bool| {
            let mut keys = AttackKeys::NONE;
            let mut started = Vec::new();
            for counter in 1..=HOLD_RECORDS {
                let key = match counter {
                    1 => Key::Press,
                    before if before < HOLD_INPUT_BACK => Key::Hold,
                    _ => Key::Held,
                };
                if named && counter == charge_record {
                    keys.name_charge();
                }
                let record = message(counter, &[key]).remove(0);
                started.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
            }
            started
        };
        for named in [true, false] {
            let started = run(named);
            assert!(started.len() >= 2, "{started:?}");
            assert_eq!(started[0].kind, AttackKind::Light);
            assert_eq!(
                started[0].started_ms,
                ms(LIGHT_RECORD),
                "the light at the hold input's gap"
            );
            assert_eq!(started[1].kind, AttackKind::Charged);
            assert_eq!(started[1].step, link.step);
            let due = if named {
                ms(charge_record + 1)
            } else {
                ms(charge_record)
                    + stance
                        .schedule(link.step)
                        .and_then(|schedule| schedule.charged_at_ms)
                        .expect("charge")
            };
            assert!(
                started[1].started_ms.abs_diff(due) <= u64::from(INPUT_RECORD_MS),
                "named {named}: {} against {due}",
                started[1].started_ms
            );
        }
    }

    /// Live 2026-12-03 18:48:26 UTC, a great sword: a press before the light's links that the
    /// client named as its charge (and played the charged attack of) starts that charge on the
    /// server too; an unnamed one starts nothing.
    #[test]
    fn a_named_press_before_the_links_starts_the_first_step_s_charge() {
        const RELEASE_RECORD: u16 = 2;
        const PRESS_RECORD: u16 = 4;
        const HOLD_RECORDS: u16 = 8;
        let stance = sword();
        let link = stance.light.as_ref().expect("light attack").links[0];
        assert!(
            u64::from(PRESS_RECORD) * u64::from(INPUT_RECORD_MS) < link.from_ms,
            "the press comes before the first link"
        );
        let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        for named in [true, false] {
            let mut keys = AttackKeys::NONE;
            let mut started = Vec::new();
            for counter in 1..=PRESS_RECORD + HOLD_RECORDS {
                let key = match counter {
                    1 | PRESS_RECORD => Key::Press,
                    RELEASE_RECORD => Key::Release,
                    after if after > PRESS_RECORD => Key::Held,
                    _ => Key::Hold,
                };
                if named && counter == PRESS_RECORD {
                    keys.name_charge();
                }
                let record = message(counter, &[key]).remove(0);
                started.extend(
                    keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true)
                        .map(|attack| (counter, attack.step, attack.kind)),
                );
            }
            let expected = if named {
                vec![
                    (RELEASE_RECORD, 0, AttackKind::Light),
                    (PRESS_RECORD + 1, 0, AttackKind::Charged),
                ]
            } else {
                vec![(RELEASE_RECORD, 0, AttackKind::Light)]
            };
            assert_eq!(started, expected, "named {named}");
        }
    }

    /// A melee stance's charge plays from the press until its attack starts, with a keyboard
    /// and a controller; a key that fires seen shots plays none.
    #[test]
    fn a_melee_charge_plays_from_the_press_until_its_attack_with_keyboard_and_pad() {
        const HELD_RECORDS: u16 = 6;
        let stance = sword();
        let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let mut keys = AttackKeys::NONE;
            assert_eq!(keys.charge_play(), ChargePlay::None);
            let mut last_played = None;
            for counter in 1..=HELD_RECORDS {
                let key = if counter == 1 { Key::Press } else { Key::Held };
                let record =
                    held_message(device, (ClientKey::Attack, &[]), counter, &[key]).remove(0);
                let attack = keys.read(
                    KeyFire::Attacks,
                    Some(&stance),
                    &record,
                    at_30_hz(ms(counter)),
                    true,
                );
                assert_eq!(attack, None, "the hold is shorter than the charge");
                let ChargePlay::Plays { played_ms, .. } = keys.charge_play() else {
                    panic!("{device:?} record {counter}: {:?}", keys.charge_play());
                };
                assert!(last_played.is_none_or(|last| played_ms > last));
                last_played = Some(played_ms);
            }
            let release = held_message(
                device,
                (ClientKey::Attack, &[]),
                HELD_RECORDS + 1,
                &[Key::Release],
            )
            .remove(0);
            keys.read(
                KeyFire::Attacks,
                Some(&stance),
                &release,
                at_30_hz(ms(HELD_RECORDS + 1)),
                true,
            );
            assert!(
                !matches!(keys.charge_play(), ChargePlay::Plays { .. }),
                "the release ends the charge: {:?}",
                keys.charge_play()
            );
            let mut shots = AttackKeys::NONE;
            let press = held_message(device, (ClientKey::Attack, &[]), 1, &[Key::Press]).remove(0);
            shots.read(
                KeyFire::SeenShots,
                Some(&stance),
                &press,
                at_30_hz(ms(1)),
                true,
            );
            assert_eq!(shots.charge_play(), ChargePlay::None);
        }
    }

    /// The attacks of one hold of the attack key over `hold_records` records from its press,
    /// then its release, on `device`.
    fn hold_then_release(
        stance: &Stance,
        hold_records: u16,
        device: InputDevice,
    ) -> Vec<KeyAttack> {
        let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        let record_of = |counter: u16, key: Key| {
            held_message(device, (ClientKey::Attack, &[]), counter, &[key]).remove(0)
        };
        let mut keys = AttackKeys::NONE;
        let mut started = Vec::new();
        for counter in 1..=hold_records {
            let key = if counter == 1 { Key::Press } else { Key::Held };
            let record = record_of(counter, key);
            started.extend(keys.record(Some(stance), &record, at_30_hz(ms(counter)), true));
        }
        let release_counter = hold_records + 1;
        let release = record_of(release_counter, Key::Release);
        started.extend(keys.record(Some(stance), &release, at_30_hz(ms(release_counter)), true));
        // The records after the release (no key bit), until any buffered step is due.
        for counter in release_counter + 1..release_counter + HOLD_AFTER_RELEASE_RECORDS {
            let idle = record_of(counter, Key::Hold);
            started.extend(keys.record(Some(stance), &idle, at_30_hz(ms(counter)), true));
        }
        started
    }

    /// Records read after a release in [`hold_then_release`]: past any buffered step.
    const HOLD_AFTER_RELEASE_RECORDS: u16 = 90;

    /// Live 2026-11-30: a heavy swing of a war hammer and of a great axe landed twice: the key let
    /// go after the charged attack started queued the next step's light, which hit about 1 s
    /// later with no second press. Retail (sequence mining 2026-11-17, own war hammer charged
    /// attacks): a release before the charged attack's link instant clip starts nothing; a key
    /// still held then charges the next step, and its release starts that step's light.
    #[test]
    fn a_release_before_the_charged_attack_s_link_starts_nothing_with_keyboard_and_pad() {
        let stance = sword();
        let charged_at_ms = stance.charged_at_ms.expect("charge");
        let charged = stance
            .schedule(0)
            .and_then(|schedule| schedule.charged)
            .expect("charged attack");
        let link = charged.links[0];
        let instant_clip_ms = link.starts_at_ms.expect("buffered link");
        let records_of =
            |ms: u64| u16::try_from(ms.div_ceil(u64::from(INPUT_RECORD_MS))).expect("records");
        let charged_records = records_of(charged_at_ms);
        let before_clip = charged_records + records_of(link.from_ms) + 1;
        let after_clip = charged_records + records_of(instant_clip_ms) + 2;
        assert!(
            before_clip < charged_records + records_of(instant_clip_ms),
            "the early release lies inside the buffered link"
        );
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let early = hold_then_release(&stance, before_clip, device);
            assert_eq!(
                early.iter().map(|attack| attack.kind).collect::<Vec<_>>(),
                [AttackKind::Charged],
                "{device:?}: one charged attack and nothing at its release: {early:?}"
            );
            let late = hold_then_release(&stance, after_clip, device);
            assert_eq!(
                late.iter()
                    .map(|attack| (attack.step, attack.kind))
                    .collect::<Vec<_>>(),
                [(0, AttackKind::Charged), (link.step, AttackKind::Light)],
                "{device:?}: the key held past the link's instant clip charges the next step and \
                 its release starts that step's light: {late:?}"
            );
        }
    }

    /// Live 2026-11-17: a controller player's block button started a charged heavy attack in
    /// the block: the pad's block press holds `musicnote_chord_1` (168), which the attack press
    /// reader read then. The reader reads `attack_primary`
    /// ([`nw_messages::client_keys::ATTACK_PRESS_INPUT`]), which no block press sets; an attack
    /// press in a held block is a press, with each device.
    #[test]
    fn a_block_start_is_no_attack_press_and_an_attack_in_a_held_block_is() {
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let mut keys = AttackKeys::NONE;
            let start = block_key(1, device, Key::Press);
            assert!(!start.attack_pressed(), "{device:?}: the block button");
            assert!(!keys.pressed_in(&start), "{device:?}: the block button");
            keys.note_down(&start);
            keys.note_down(&block_key(2, device, Key::Held));
            let attack = held_message(
                device,
                (ClientKey::Attack, &[ClientKey::Block]),
                3,
                &[Key::Press],
            )
            .remove(0);
            assert!(
                keys.pressed_in(&attack),
                "{device:?}: an attack from the held block"
            );
        }
    }

    /// The record of `key` in the message of counter `counter`, with the right-click held (the
    /// default key of block and aim: both inputs on).
    fn aimed_key(counter: u16, key: Key) -> InputRecord {
        aimed_message(counter, &[key]).remove(0)
    }

    /// The records of [`message`] with the right-click held in each (block and aim on).
    fn aimed_message(first_counter: u16, keys: &[Key]) -> Vec<InputRecord> {
        held_message(
            InputDevice::Keys,
            (ClientKey::Attack, &[ClientKey::Block]),
            first_counter,
            keys,
        )
    }

    /// Retail bow shots (4,885 of 42 ledgers): the arrow came after the release, never on a
    /// hold, and a release before the 530 ms after a shot shot when they ended. Live
    /// 2026-11-17: the hold shot 0.23 s after the press and the next presses were dropped.
    #[test]
    fn an_aimed_shot_draws_on_the_press_and_shoots_on_the_release() {
        const HOLD_RECORDS: u16 = 30;
        const SECOND_PRESS_MS: u64 = 200;
        const SECOND_RELEASE_MS: u64 = 300;
        let mut stance = sword();
        stance.aimed = sword().attack(AttackKind::Light).cloned();
        let mut keys = AttackKeys::NONE;
        let ms = |counter: u16| NOW + u64::from(counter.saturating_mul(INPUT_RECORD_MS));
        // The aim is held from the record before the press.
        keys.note_down(&aimed_key(0, Key::Hold));
        assert_eq!(
            keys.record(
                Some(&stance),
                &aimed_key(1, Key::Press),
                at_30_hz(ms(1)),
                true
            ),
            None,
            "the press draws"
        );
        for counter in 2..HOLD_RECORDS {
            assert_eq!(
                keys.record(
                    Some(&stance),
                    &aimed_key(counter, Key::Hold),
                    at_30_hz(ms(counter)),
                    true
                ),
                None,
                "a hold shoots nothing"
            );
        }
        let released_ms = ms(HOLD_RECORDS);
        let shot = keys
            .record(
                Some(&stance),
                &aimed_key(HOLD_RECORDS, Key::Release),
                at_30_hz(released_ms),
                true,
            )
            .expect("the release shoots");
        assert_eq!(
            (shot.kind, shot.started_ms),
            (AttackKind::Light, released_ms)
        );
        assert_eq!(
            keys.record(
                Some(&stance),
                &aimed_key(HOLD_RECORDS + 1, Key::Press),
                at_30_hz(released_ms + SECOND_PRESS_MS),
                true,
            ),
            None
        );
        let second = keys
            .record(
                Some(&stance),
                &aimed_key(HOLD_RECORDS + 2, Key::Release),
                at_30_hz(released_ms + SECOND_RELEASE_MS),
                true,
            )
            .expect("an early release shoots too");
        assert_eq!(
            second.started_ms,
            released_ms + AIMED_SHOT_GAP_MS,
            "when the last shot's time ends"
        );
    }

    /// A stance that aims draws by the aim key's `aim_draw`
    /// ([`nw_messages::client_keys::AIM_HELD_INPUT`]), not by the block key's
    /// `block_depressed`: with the two bound to two keys, the aim key alone shoots the aimed shot
    /// and the block key alone does not.
    #[test]
    fn an_aimed_shot_draws_by_the_aim_key_alone() {
        use nw_messages::client_keys::{AIM_HELD_INPUT, BLOCK_HELD_INPUT};
        const HOLD_RECORDS: u16 = 30;
        let mut stance = sword();
        stance.aimed = sword().attack(AttackKind::Light).cloned();
        let ms = |counter: u16| NOW + u64::from(counter.saturating_mul(INPUT_RECORD_MS));
        let released_ms = ms(HOLD_RECORDS);
        let shot_with = |let_go: u32| {
            let key = |counter, phase| without_input(aimed_key(counter, phase), let_go);
            let mut keys = AttackKeys::NONE;
            keys.note_down(&key(0, Key::Hold));
            let mut shot = keys.record(Some(&stance), &key(1, Key::Press), at_30_hz(ms(1)), true);
            for counter in 2..=HOLD_RECORDS {
                let phase = if counter == HOLD_RECORDS {
                    Key::Release
                } else {
                    Key::Hold
                };
                shot = shot.or(keys.record(
                    Some(&stance),
                    &key(counter, phase),
                    at_30_hz(ms(counter)),
                    true,
                ));
            }
            shot.map(|shot| (shot.kind, shot.started_ms))
        };
        assert_eq!(
            shot_with(BLOCK_HELD_INPUT),
            Some((AttackKind::Light, released_ms)),
            "the aim key alone shoots the aimed shot"
        );
        assert_ne!(
            shot_with(AIM_HELD_INPUT),
            Some((AttackKind::Light, released_ms)),
            "the block key alone draws no aim"
        );
    }

    /// The records of one message of a keyboard client in the client's order, newest first,
    /// from `keys` oldest first, with counters from `first_counter` up.
    fn message(first_counter: u16, keys: &[Key]) -> Vec<InputRecord> {
        held_message(
            InputDevice::Keys,
            (ClientKey::Attack, &[]),
            first_counter,
            keys,
        )
    }

    /// The records of one message of a `device` client in the client's order, newest first,
    /// from `keys` (what each record does with `key`) oldest first, with counters from
    /// `first_counter` up, facing west, with `held` down in each.
    fn held_message(
        device: InputDevice,
        (key, held): (ClientKey, &[ClientKey]),
        first_counter: u16,
        keys: &[Key],
    ) -> Vec<InputRecord> {
        let mut records: Vec<InputRecord> = keys
            .iter()
            .zip(first_counter..)
            .map(|(phase, counter)| {
                let (mut controls, mut before) = phase.controls(key, device);
                controls.keys.extend(held);
                before.keys.extend(held);
                InputRecord {
                    bit_6: Some([FACING_WEST, 0.0]),
                    ..InputRecord::of_controls(counter, &controls, &before)
                }
            })
            .collect();
        records.reverse();
        records
    }

    /// The test sword's stance ([`crate::combat::test_support::TEST_SWORD_STANCE`]).
    fn sword() -> Stance {
        crate::combat::test_support::test_player_attacks()
            .stance(nw_content::player_attacks::stance_key(
                crate::combat::test_support::TEST_SWORD_STANCE,
            ))
            .cloned()
            .expect("sword stance")
    }

    /// The damage window of the sword's attack `kind`.
    fn window(kind: AttackKind) -> [u64; 2] {
        match sword().attack(kind).expect("attack").hit {
            AttackHit::Melee { window_ms, .. } => window_ms,
            AttackHit::Projectile { .. } | AttackHit::HitScan { .. } => panic!("a melee attack"),
        }
    }

    /// When a sword light attack's damage window opens after its start.
    fn light_hit_ms() -> u64 {
        window(AttackKind::Light)[0]
    }

    /// The frame of a test record, ms: the test records leave their frame time out, so it is the
    /// client's 30 Hz one ([`INPUT_FRAME_S`]).
    fn test_frame_ms() -> u64 {
        clock_ms(frame_us(INPUT_FRAME_S))
    }

    /// The start of the frame of a test record read at `record_ms`: a key swing that starts in
    /// that record counts its windows from there ([`hit_start_ms`]).
    fn frame_start_ms(record_ms: u64) -> u64 {
        hit_start_ms(record_ms, test_frame_ms())
    }

    /// The record after a press (the press record is record 0) in whose frame a fragment that
    /// started in the press record reaches `ms`, with frames of `frame_s`: a fragment counts its
    /// start record's whole frame, so record `k` ends `k + 1` frames after its start, at the
    /// runner's nearest ms ([`clock_ms`]).
    fn runner_record_at(ms: u64, frame_s: f32) -> u64 {
        (0..)
            .find(|record| clock_ms((record + 1) * frame_us(frame_s)) >= ms)
            .expect("a record")
    }

    /// The record of a tapped light's start: `message(1, &[Key::Press, Key::Release])` starts
    /// the light at its release, record 2.
    const TAP_LIGHT_RECORD: u16 = 2;

    /// Plays a tap whose light starts in [`TAP_LIGHT_RECORD`], a press 2 records into the
    /// buffered window of `link` ([`runner_record_at`]) let go at once, and holds, one record a
    /// message, each read at `read_ms(counter)`, until the action lists start the next combo
    /// step: gives that step's record. The step waits for its start after the press.
    fn tap_then_buffered_press(
        world: &mut SimWorld,
        link: &nw_content::player_attacks::ComboLink,
        read_ms: impl Fn(u16) -> u64,
    ) -> u16 {
        /// The press's records past the window's first record.
        const INTO_WINDOW_RECORDS: u16 = 2;
        let window = u16::try_from(runner_record_at(link.from_ms, INPUT_FRAME_S)).expect("record");
        let press = TAP_LIGHT_RECORD + window + INTO_WINDOW_RECORDS;
        let light_ms = sword().light.expect("light").length_ms;
        for counter in 1..TAP_LIGHT_RECORD + records_in(light_ms) {
            let key = match counter {
                1 => Key::Press,
                TAP_LIGHT_RECORD => Key::Release,
                _ if counter == press => Key::Press,
                _ if counter == press + 1 => Key::Release,
                _ => Key::Hold,
            };
            key_input(
                world,
                &connection(1),
                &message(counter, &[key]),
                read_ms(counter),
            );
            match world.player_swings.len() {
                0 if counter < TAP_LIGHT_RECORD => {}
                1 => {}
                2 => {
                    assert!(counter > press + 1, "the step waits for its start");
                    return counter;
                }
                swings => panic!("{swings} swings in record {counter}"),
            }
        }
        panic!("no next combo step")
    }

    /// Reads the input message `records` of `connection` at `now_ms` as the sim does
    /// ([`SimWorld::client_input`]): the records move the body and run the player's action lists
    /// ([`SimWorld::move_from_input`]), then the attack input starts the attacks the lists
    /// started ([`RunnerAttack`]).
    fn key_input(
        world: &mut SimWorld,
        connection: &ConnectionRef,
        records: &[InputRecord],
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let _ = world.move_from_input(connection, records, now_ms);
        world.attack_input(connection, records, now_ms)
    }

    /// The results of the player attacks due at each tick from `from` to `to`.
    fn through(
        world: &mut SimWorld,
        from: u64,
        to: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let mut results = Vec::new();
        let mut now = from;
        loop {
            results.extend(world.player_swings_due(now));
            if now >= to {
                return results;
            }
            now = (now + TICK_MS).min(to);
        }
    }

    /// The results of the sword's light attack started at `start`, through its window.
    fn light_through(
        world: &mut SimWorld,
        start: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let [open, close] = window(AttackKind::Light);
        through(world, start + open, start + close)
    }

    /// A fight after one tick with player 1 [`SWORD_REACH_M`] east of the mob.
    fn close_fight() -> SimWorld {
        let mut world = fight_at(MOB_X + SWORD_REACH_M);
        tick(&mut world, NOW);
        world
    }

    /// The sword attack `kind` of player `number` with `aim`, started at `now`: its results
    /// through its window.
    fn swing(
        world: &mut SimWorld,
        number: u64,
        aim: Aim,
        kind: AttackKind,
        now: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let attack = sword().attack(kind).cloned().expect("attack");
        swing_attack(world, (number, aim), kind, attack, now)
    }

    /// The attack `attack` of key attack `kind` of player `number` with `aim`, started at
    /// `now`: its results through its window.
    fn swing_attack(
        world: &mut SimWorld,
        (number, aim): (u64, Aim),
        kind: AttackKind,
        attack: BasicAttack,
        now: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let [open, close] = melee_window(&attack);
        world.player_swings.push(PlayerSwing {
            attacker: connection(number),
            aim,
            kind: Some(kind),
            attack,
            started_ms: now,
            not_before_ms: now,
            hits: Vec::new(),
            swept_ms: None,
            strike: None,
            cut_ms: None,
            start: None,
        });
        through(world, now + open, now + close)
    }

    /// The damage window of the melee attack `attack`.
    fn melee_window(attack: &BasicAttack) -> [u64; 2] {
        match attack.hit {
            AttackHit::Melee { window_ms, .. } => window_ms,
            AttackHit::Projectile { .. } | AttackHit::HitScan { .. } => panic!("a melee attack"),
        }
    }

    /// The sword's light attack as two hits: its shapes as key `atk1`, each twice (the second
    /// copy writes the key `Atk1`), and again as key `atk2` in a window [`SECOND_HIT_GAP_MS`]
    /// after the first closes (the dagger's light attack: `atk1` from 133 to 300 ms, `atk2` from
    /// 367 to 567 ms, `player_dagger.adb`).
    fn two_key_light() -> BasicAttack {
        let mut attack = sword().attack(AttackKind::Light).cloned().expect("attack");
        let AttackHit::Melee {
            window_ms, shapes, ..
        } = &mut attack.hit
        else {
            panic!("a melee attack");
        };
        let [open, close] = *window_ms;
        let second_open = close + SECOND_HIT_GAP_MS;
        let keyed = |key: &str, shift_ms: u64| {
            shapes
                .iter()
                .map(|shape| MeleeShape {
                    window_ms: shape.window_ms.map(|ms| ms + shift_ms),
                    damage_key: key.to_owned(),
                    ..shape.clone()
                })
                .collect::<Vec<_>>()
        };
        let mut keyed_shapes = keyed("atk1", 0);
        keyed_shapes.extend(keyed("Atk1", 0));
        keyed_shapes.extend(keyed("atk2", second_open - open));
        *shapes = keyed_shapes;
        *window_ms = [open, second_open + (close - open)];
        attack
    }

    fn facing(yaw: f32) -> Aim {
        Aim {
            facing: Some(yaw),
            pitch: Some(0.0),
            lock_target: None,
            point: None,
            camera: None,
        }
    }

    /// The Demon Storm veil of the live run of 2026-11-30, put next to player 1 at (`x`, 10,
    /// 50): its spawn point (`Darkness_Hive_Membrane_5`, here the test mob) 1.64 m east and
    /// 2.79 m north of the player and 0.82 m below it (live: the player at 7346.30, 2884.60, 64.19
    /// for the spawn at 7347.94, 2887.39, 63.37), its hit box as `content-tool structure-boxes`
    /// placed it (half size 1.6 x 2.5 x 4 m around -1.6, 0.5, 4 of the slice, turned 60 degrees).
    /// The player stands at the box's face: 3.24 m from the spawn point, where 161 live swings
    /// touched nothing. The veil is awake after one tick.
    fn veil_fight(player: [f32; 2]) -> SimWorld {
        const SPAWN_OFFSET: [f32; 3] = [1.64, 2.79, -0.82];
        const TURN_DEG: f32 = 60.0;
        const BOX_CENTRE: [f32; 3] = [-1.6, 0.5, 4.0];
        const HALF_EXTENTS: [f32; 3] = [1.6, 2.5, 4.0];
        const PLAYER_Z: f32 = 50.0;
        let face = [MOB_X, 10.0];
        let spawn = [
            face[0] + SPAWN_OFFSET[0],
            face[1] + SPAWN_OFFSET[1],
            PLAYER_Z + SPAWN_OFFSET[2],
        ];
        let (sin, cos) = TURN_DEG.to_radians().sin_cos();
        let centre = [
            spawn[0] + BOX_CENTRE[0] * cos - BOX_CENTRE[1] * sin,
            spawn[1] + BOX_CENTRE[0] * sin + BOX_CENTRE[1] * cos,
            spawn[2] + BOX_CENTRE[2],
        ];
        let veil = VitalsSpawn {
            position: spawn,
            ..test_spawn(MOB_X)
        };
        let mut world = world_with_spawns(vec![veil]);
        let boxes = nw_world::structure_boxes::StructureBoxes::of([
            nw_world::structure_boxes::StructureBox {
                vitals_id: crate::combat::test_support::TEST_MOB.to_owned(),
                slice: "worldevent_destr_starterbeach_cave_veil_00.dynamicslice".to_owned(),
                spawn,
                spawn_yaw_deg: TURN_DEG,
                centre,
                half_extents: HALF_EXTENTS,
                yaw_deg: TURN_DEG,
                respawn_s: Some([10.0, 10.0]),
            },
        ]);
        assert_eq!(
            world.mobs.set_structure_boxes(&boxes),
            1,
            "the veil spawn takes the box"
        );
        let mut world = fight_in(world, face[0]);
        let entity = world.player_by_number(1).expect("player");
        let place = Position {
            x: player[0],
            y: player[1],
            z: PLAYER_Z,
        };
        let limits = world.settings.limits;
        world.world.get_mut::<Body>(entity).expect("body").motion =
            nw_sim_core::Motion::new(place, NOW, &limits);
        tick(&mut world, NOW);
        world
    }

    /// Live 2026-11-30 17:15:20 to 17:16:07: at the veil's face the warhammer's swings touched it
    /// 4 times in 165 (each time a lunge's end reached the 0.5 m capsule on its spawn point), and
    /// it never broke. Every swing toward the face hits its box now; a swing 3 m behind its back
    /// face or 3 m beside its side does not.
    #[test]
    fn a_swing_at_the_veil_s_face_hits_its_box_and_none_from_behind_or_beside() {
        const LIVE_FACINGS: [f32; 3] = [-0.53, -0.30, -0.80];
        const AWAY_M: f32 = 3.0;
        let face = [MOB_X, 10.0];
        for yaw in LIVE_FACINGS {
            let mut world = veil_fight(face);
            let landed = swing(&mut world, 1, facing(yaw), AttackKind::Light, NOW);
            assert!(
                matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()),
                "a swing at yaw {yaw} hits the veil: {landed:?}"
            );
        }
        // The slice's frame: its x axis is turned 60 degrees; the back face is its x 0 (on the
        // spawn point), the sides its y -2 and 3.
        let (sin, cos) = 60.0_f32.to_radians().sin_cos();
        let spawn = [face[0] + 1.64, face[1] + 2.79];
        let slice_point =
            |x: f32, y: f32| [spawn[0] + x * cos - y * sin, spawn[1] + x * sin + y * cos];
        // A metre off its face, out of the bodies' touch: the swing's shape reaches the box.
        let off_face = slice_point(-4.2, 0.5);
        let mut world = veil_fight(off_face);
        let toward_box = yaw_toward(
            Position {
                x: off_face[0],
                y: off_face[1],
                z: 0.0,
            },
            Position {
                x: spawn[0],
                y: spawn[1],
                z: 0.0,
            },
        );
        let landed = swing(&mut world, 1, facing(toward_box), AttackKind::Light, NOW);
        assert!(
            matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
            "a swing a metre off the face hits: {landed:?}"
        );
        for (name, at) in [
            ("behind", slice_point(AWAY_M, 0.5)),
            ("beside", slice_point(-1.6, 3.0 + AWAY_M)),
        ] {
            let mut world = veil_fight(at);
            let toward_box = yaw_toward(
                Position {
                    x: at[0],
                    y: at[1],
                    z: 0.0,
                },
                Position {
                    x: spawn[0],
                    y: spawn[1],
                    z: 0.0,
                },
            );
            let landed = swing(&mut world, 1, facing(toward_box), AttackKind::Light, NOW);
            assert!(
                !landed
                    .iter()
                    .any(|result| matches!(result, Ok(AttackOutcome::Hit { .. }))),
                "a swing from {name} misses: {landed:?}"
            );
        }
    }

    /// A shot along the face of the veil's box, or at its middle from in front of it, meets the
    /// box; a shot past its side does not.
    #[test]
    fn a_shot_meets_the_veil_s_box_where_its_line_enters_it() {
        let face = [MOB_X, 10.0];
        let world = veil_fight(face);
        let hit_box = world.mobs.hit_box(mob()).expect("the veil's box");
        let from = Position {
            x: face[0],
            y: face[1],
            z: 50.0,
        };
        let toward = |yaw: f32| crate::world::projectile::AimLine { yaw, pitch: 0.0 };
        let places = vec![(mob(), from, crate::mobs::DEFAULT_MOB_CAPSULE)];
        let at_middle = yaw_toward(from, hit_box.centre);
        let met = world.shot_places(&places, from, toward(at_middle));
        assert!(
            met[0].1.horizontal_distance(hit_box.stand_in(from).0) < 1.0,
            "it enters at the face: {:?}",
            met[0]
        );
        let shot = Shot::hit_scan(30.0);
        assert!(
            crate::world::projectile::first_on_line(&shot, from, toward(at_middle), &met).is_some()
        );
        let past = at_middle + std::f32::consts::FRAC_PI_2;
        let met = world.shot_places(&places, from, toward(past));
        assert_eq!(
            crate::world::projectile::first_on_line(&shot, from, toward(past), &met),
            None
        );
    }

    /// The veil comes back after its spawn group's respawn time (data: 10 to 10 s; retail
    /// Windsward 2026-11-30: a new veil at its place 13.07 s after the kill at 556.91 s), not the
    /// sim's 62 s.
    #[test]
    fn a_broken_veil_comes_back_after_its_spawner_s_respawn_time() {
        const VEIL_RESPAWN_MS: u64 = 10_000;
        let mut world = veil_fight([MOB_X, 10.0]);
        world.mobs.get_mut(mob()).expect("veil").health.take(LETHAL);
        world.mobs.died(mob(), NOW);
        tick(&mut world, NOW + VEIL_RESPAWN_MS - TICK_MS);
        assert_eq!(world.mobs.health(mob()), Some(0), "still broken");
        tick(&mut world, NOW + VEIL_RESPAWN_MS);
        assert!(
            world.mobs.health(mob()).is_some_and(|health| health > 0),
            "back after its spawner's time"
        );
    }

    /// A fight after one tick, which wakes the mob.
    fn awake_fight() -> SimWorld {
        awake_fight_at(MOB_X + 2.0)
    }

    /// [`awake_fight`] with player 1 at `x`.
    fn awake_fight_at(x: f32) -> SimWorld {
        let mut world = fight_at(x);
        tick(&mut world, NOW);
        world
    }

    /// [`awake_fight`] with player 1 wearing the starter kit's sword: its actions run the rows
    /// of the sword (with no weapon they run the untagged rows, whose press start takes the
    /// heavy from 167 ms).
    fn sword_fight() -> SimWorld {
        sword_fight_at(MOB_X + 2.0)
    }

    /// [`sword_fight`] with player 1 at `x`.
    fn sword_fight_at(x: f32) -> SimWorld {
        let mut world = awake_fight_at(x);
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").gear = gear::tests::starter_gear();
        world
    }

    /// The basic attack the attack key starts moves the body by its root motion, along the
    /// view, with no movement key (retail great sword swings in the open of
    /// `12-5_survivors-Amidst-the-Wreckage`: 1.30 to 1.97 m in 1 s, the motion 1.32 m; the
    /// server's body of the keys alone stood still).
    #[test]
    fn the_attack_key_s_swing_moves_the_body_by_its_root_motion() {
        /// Far from the mob: its capsule does not stop the lunge.
        const AWAY_M: f32 = 12.0;
        /// The still records after the swing: over the light attack's 1.42 s.
        const STILL_RECORDS: u16 = 50;
        /// The test sword's light attack goes 2.13 m forward (`player-attacks-25810808.json`).
        const LUNGE_M: f32 = 2.13;
        const CLOSE_M: f32 = 0.05;
        let mut world = fight_at(MOB_X + AWAY_M);
        tick(&mut world, NOW);
        let at = |world: &mut SimWorld| {
            let entity = world.player_by_number(1).expect("player");
            world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position()
        };
        let start = at(&mut world);
        let swing = message(1, &[Key::Press, Key::Release]);
        let _ = world.move_from_input(&connection(1), &swing, NOW);
        world.attack_input(&connection(1), &swing, NOW);
        for counter in 3..3 + STILL_RECORDS {
            let now = NOW + u64::from(counter - 2) * u64::from(INPUT_RECORD_MS);
            let _ = world.move_from_input(&connection(1), &message(counter, &[Key::Hold]), now);
        }
        let end = at(&mut world);
        // The view faces west (-x).
        assert!(
            (start.x - end.x - LUNGE_M).abs() < CLOSE_M && (end.y - start.y).abs() < CLOSE_M,
            "from {start:?} to {end:?}"
        );
    }

    /// One basic attack the action lists started in [`runner_play`]: its record, step and kind,
    /// the swing (kind and start) the attack input made in the message of that record, and how
    /// far the body went from its place before that record until [`LUNGE_CHECK_RECORDS`] after.
    #[derive(Debug)]
    struct RunnerStart {
        record: u16,
        step: usize,
        kind: AttackKind,
        swing: Option<(Option<AttackKind>, u64)>,
        lunge_m: Option<f32>,
    }

    /// The records after an attack's start record at which [`runner_play`] measures its lunge.
    const LUNGE_CHECK_RECORDS: u16 = 12;

    /// When the message of record `counter` comes in [`runner_play`]: one record a message.
    fn play_record_ms(counter: u16) -> u64 {
        NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS)
    }

    /// Plays `keys` of a `device` attack key, one record a message from record 1, through the
    /// movement and the attack input of a player far from the mob (its capsule stops no lunge,
    /// its body is no homing target), facing west: the basic attacks the action lists started,
    /// each with the swing of its message. A swing in a message without a start fails.
    fn runner_play(device: InputDevice, keys: &[Key]) -> Vec<RunnerStart> {
        const AWAY_M: f32 = 12.0;
        let stance = sword();
        let mut world = sword_fight_at(MOB_X + AWAY_M);
        let entity = world.player_by_number(1).expect("player");
        let at = |world: &SimWorld| {
            world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position()
        };
        let mut starts: Vec<(RunnerStart, Position)> = Vec::new();
        for (counter, key) in (1..).zip(keys) {
            let before = at(&world);
            let records = held_message(device, (ClientKey::Attack, &[]), counter, &[*key]);
            let _ = world.move_from_input(&connection(1), &records, play_record_ms(counter));
            let runner = world.world.get::<Player>(entity).and_then(|player| {
                player.slayer.body_starts().iter().find_map(|start| {
                    RunnerAttack::of(start, &stance, crate::world::tests::TEST_OWN_STATE_LEAD)
                })
            });
            let _ = world.attack_input(&connection(1), &records, play_record_ms(counter));
            let swing = world
                .player_swings
                .drain(..)
                .next()
                .map(|swing| (swing.kind, swing.started_ms));
            match runner {
                Some(runner) => {
                    let start = RunnerStart {
                        record: runner.record,
                        step: runner.step,
                        kind: runner.kind,
                        swing,
                        lunge_m: None,
                    };
                    starts.push((start, before));
                }
                None => assert_eq!(swing, None, "{device:?}: a swing in record {counter}"),
            }
            for (start, from) in &mut starts {
                if counter == start.record + LUNGE_CHECK_RECORDS {
                    start.lunge_m = Some(from.horizontal_distance(at(&world)));
                }
            }
        }
        starts.into_iter().map(|(start, _)| start).collect()
    }

    /// Each of `starts` started in the record it was read in, its swing of its kind from the
    /// start of that record's frame, and its body went its attack's lunge from there: the lunge
    /// at [`LUNGE_CHECK_RECORDS`] after the record lies between the attack motion's one record
    /// before and one record after that time. A lunge that started records late falls short.
    fn assert_starts_in_runner_records(device: InputDevice, starts: &[RunnerStart]) {
        let stance = sword();
        let record_ms = u64::from(INPUT_RECORD_MS);
        for start in starts {
            assert_eq!(
                start.swing,
                Some((
                    Some(start.kind),
                    frame_start_ms(play_record_ms(start.record))
                )),
                "{device:?}: {start:?}"
            );
            let motion = stance
                .played(start.step, start.kind, false)
                .and_then(|attack| attack.motion.as_ref())
                .expect("attack motion");
            let since_ms = u64::from(LUNGE_CHECK_RECORDS) * record_ms + test_frame_ms();
            let lunge = |ms: u64| {
                #[allow(clippy::cast_precision_loss, reason = "an attack of a few seconds")]
                let [right, forward] = motion.offset_at(ms as f32);
                right.hypot(forward)
            };
            let (least, most) = (lunge(since_ms - record_ms), lunge(since_ms + record_ms));
            let moved = start.lunge_m.expect("lunge measured");
            assert!(
                (least.min(most)..=least.max(most)).contains(&moved),
                "{device:?}: {start:?} went {moved} m, the motion {least} to {most} m"
            );
        }
    }

    /// `count` records of `key`.
    fn keys_of(key: Key, count: usize) -> Vec<Key> {
        vec![key; count]
    }

    /// A press, `held` held records and the release.
    fn hold_keys(held: usize) -> Vec<Key> {
        [
            vec![Key::Press],
            keys_of(Key::Held, held),
            vec![Key::Release],
        ]
        .concat()
    }

    /// The records after an attack in [`runner_play`]: past its lunge check.
    const AFTER_RECORDS: usize = 40;

    /// A held sword charge from rest: the action lists start the charged attack while the key
    /// is held, and the attack, its swing and its lunge start in that record, with the keyboard
    /// and the pad (live 2026-12-11 21:34:20.69 UTC: the keys' own timer started it records
    /// after the client and the runner, [`RunnerAttack`]).
    #[test]
    fn a_held_sword_charge_from_rest_attacks_and_lunges_in_the_runner_s_record_with_keyboard_and_pad()
     {
        /// Past the charged attack's start, before its link's next charge.
        const HELD_RECORDS: usize = 24;
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let keys = [hold_keys(HELD_RECORDS), keys_of(Key::Hold, AFTER_RECORDS)].concat();
            let starts = runner_play(device, &keys);
            assert_eq!(
                starts.iter().map(|start| start.kind).collect::<Vec<_>>(),
                [AttackKind::Charged],
                "{device:?}: {starts:?}"
            );
            assert_starts_in_runner_records(device, &starts);
        }
    }

    /// A sword charge held on past its charged attack: the action lists charge again from the
    /// charged attack's link and start the next charged attack; each one, its swing and its
    /// lunge start in the runner's record, with the keyboard and the pad (live 2026-12-11
    /// 21:34:15 to 21:35:55 UTC: the keys' charged attacks of such holds came 3 to 6 records
    /// after the client's and the runner's).
    #[test]
    fn a_held_sword_charge_after_a_charged_attack_attacks_and_lunges_in_the_runner_s_record_with_keyboard_and_pad()
     {
        /// Two charged attacks and the charge between them.
        const HELD_RECORDS: usize = 70;
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let keys = [hold_keys(HELD_RECORDS), keys_of(Key::Hold, AFTER_RECORDS)].concat();
            let starts = runner_play(device, &keys);
            assert!(starts.len() >= 2, "{device:?}: {starts:?}");
            assert!(
                starts.iter().all(|start| start.kind == AttackKind::Charged),
                "{device:?}: {starts:?}"
            );
            assert_starts_in_runner_records(device, &starts);
        }
    }

    /// Three sword taps, each in the link of the light before: the action lists start the
    /// combo's three lights, and each, its swing and its lunge start in the runner's record,
    /// with the keyboard and the pad.
    #[test]
    fn a_sword_light_chain_attacks_and_lunges_in_the_runner_s_records_with_keyboard_and_pad() {
        /// A tap and the records until the next: inside the light's 533 to 1,420 ms link.
        const TAP_RECORDS: usize = 20;
        const STEPS: [usize; 3] = [0, 1, 2];
        let tap = [
            vec![Key::Press, Key::Release],
            keys_of(Key::Hold, TAP_RECORDS - 2),
        ]
        .concat();
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let keys = [
                tap.clone(),
                tap.clone(),
                tap.clone(),
                keys_of(Key::Hold, AFTER_RECORDS),
            ]
            .concat();
            let starts = runner_play(device, &keys);
            assert_eq!(
                starts
                    .iter()
                    .map(|start| (start.step, start.kind))
                    .collect::<Vec<_>>(),
                STEPS.map(|step| (step, AttackKind::Light)),
                "{device:?}: {starts:?}"
            );
            assert_starts_in_runner_records(device, &starts);
        }
    }

    /// A sword key held past the heavy hold and let go before the charge: the action lists start
    /// the heavy attack at the release, and the attack, its swing and its lunge start in that
    /// record, with the keyboard and the pad.
    #[test]
    fn a_sword_heavy_on_release_attacks_and_lunges_in_the_runner_s_record_with_keyboard_and_pad() {
        /// Past the heavy hold (333 ms), before the charge (667 ms).
        const HELD_RECORDS: usize = 13;
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let keys = [hold_keys(HELD_RECORDS), keys_of(Key::Hold, AFTER_RECORDS)].concat();
            let starts = runner_play(device, &keys);
            assert_eq!(
                starts.iter().map(|start| start.kind).collect::<Vec<_>>(),
                [AttackKind::Heavy],
                "{device:?}: {starts:?}"
            );
            let release = u16::try_from(HELD_RECORDS + 2).expect("record");
            assert_eq!(starts[0].record, release, "{device:?}: at the release");
            assert_starts_in_runner_records(device, &starts);
        }
    }

    #[test]
    fn a_tap_is_one_light_attack_that_hits_in_its_damage_window() {
        let mut world = close_fight();
        let refused = key_input(
            &mut world,
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        assert!(refused.is_empty());
        // The light attack starts at the release (`Attack_Heavy_NotHeld` of the sword's
        // `Attack_Start_Charge`), which is the newest record of the message: its window counts
        // from the start of that record's frame.
        let started = frame_start_ms(NOW);
        assert!(
            world
                .player_swings_due(started + light_hit_ms() - 1)
                .is_empty(),
            "still swinging"
        );
        assert_eq!(
            light_through(&mut world, started),
            vec![Ok(AttackOutcome::Hit {
                target: mob(),
                amount: SWORD_HIT
            })]
        );
        assert!(
            through(&mut world, NOW, NOW + LONG_AFTER_MS).is_empty(),
            "it hits once"
        );
    }

    /// A key swing's damage window counts from the start of the frame of the record it starts
    /// in, as the runner's fragments count ([`hit_start_ms`]). Observed (findings 6.17 of
    /// `2026-12-03-cage-engine.md`, 1,393 basic melee hits of 36 own retail ledgers): 923 hits
    /// came exactly in the record S + k - 1 (S the start record, k the window's open in frames),
    /// and the rapier's third strike (window open 231 ms) hit in S + 6 after 33 of 38 releases
    /// and never in S + 7.
    #[test]
    fn a_key_swing_s_window_counts_from_its_start_record_s_frame() {
        let mut world = close_fight();
        let tap = message(1, &[Key::Press, Key::Release]);
        assert!(key_input(&mut world, &connection(1), &tap, NOW).is_empty());
        let swing = world.player_swings.first().expect("the light swing");
        assert_eq!(swing.started_ms, frame_start_ms(NOW));
        assert_eq!(swing.due_ms(), frame_start_ms(NOW) + light_hit_ms());
    }

    /// A buffered combo step whose start time the keys put inside a record's frame starts in
    /// that record and counts the whole frame, as a fragment the runner starts in a record does
    /// (`RunnerState::record_start_ms`).
    #[test]
    fn a_buffered_step_due_inside_a_frame_counts_its_whole_start_record_s_frame() {
        /// About half a 30 Hz frame: each record is read this long after its time.
        const INSIDE_FRAME_MS: u64 = 16;
        let buffered = sword().light.expect("light").links[0];
        let mut world = sword_fight();
        let read_ms = |counter: u16| play_record_ms(counter) + INSIDE_FRAME_MS;
        let due = tap_then_buffered_press(&mut world, &buffered, read_ms);
        let step = world.player_swings.last().expect("second swing");
        assert_eq!(step.started_ms, frame_start_ms(read_ms(due)));
    }

    /// A player who runs up to a mob's side and stops there, as a client stops at the mob's
    /// capsule, hits it with a light swing along its view. The players' report of the warp: after
    /// the body slipped through a mob's side, the mob took no hit and went on fighting.
    #[test]
    fn a_light_swing_after_a_run_at_a_mob_s_side_hits_it() {
        const SIDE_M: f32 = 0.6;
        /// About the client's run to the mob's capsule.
        const RECORDS: u16 = 25;
        let mut world = world_for_a_run(SIDE_M);
        let (closest, gap) = run_at_a_mob(&mut world, RECORDS);
        let landed = swing(
            &mut world,
            1,
            facing(FACING_WEST),
            AttackKind::Light,
            RUN_DONE_MS,
        );
        assert!(
            matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()),
            "closest {closest} m, gap {gap} m: {landed:?}"
        );
    }

    /// An ability's hit (a flail's Trip, `1h_Flail_Ability_Trip`) sweeps as a swing of its own,
    /// right after a light attack hit: the attack interval of the attack key does not hold it
    /// back (live 2026-11-12: the abilities' hits were never swept, so they did no damage).
    #[test]
    fn an_ability_strike_lands_as_a_swing_without_the_attack_interval() {
        let mut world = close_fight();
        let light = swing(&mut world, 1, facing(FACING_WEST), AttackKind::Light, NOW);
        assert_eq!(light.len(), 1, "the light attack hits");
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").view = Some(nw_messages::LookDir {
            yaw: FACING_WEST,
            pitch: 0.0,
        });
        let attack = sword().attack(AttackKind::Light).cloned().expect("attack");
        let [open, close] = window(AttackKind::Light);
        let started = NOW + close;
        world.start_ability_strike(entity, (0, attack, 0.0), started, started);
        assert_eq!(world.player_swings[0].kind, None, "an ability's hit");
        let landed = through(&mut world, started + open, started + close);
        assert!(
            matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()),
            "the strike hits: {landed:?}"
        );
    }

    /// How long after the first key's window the [`two_key_light`] second key's opens.
    const SECOND_HIT_GAP_MS: u64 = 67;

    /// A target takes one hit per damage key of an attack: two shapes of key `atk1` (one written
    /// `Atk1`) at the same time are one hit, the `atk2` shapes after them another (retail: the
    /// rapier's second light attack hit one target twice in 108 of 171 starts, its flail
    /// one-key light attacks once; see [`MeleeShape::same_hit`]).
    #[test]
    fn a_target_takes_one_hit_per_damage_key() {
        let mut world = close_fight();
        let landed = swing_attack(
            &mut world,
            (1, facing(FACING_WEST)),
            AttackKind::Light,
            two_key_light(),
            NOW,
        );
        let hits = landed
            .iter()
            .filter(|result| matches!(result, Ok(AttackOutcome::Hit { target, .. }) if *target == mob()))
            .count();
        assert_eq!(hits, 2, "{landed:?}");
    }

    /// An ability's strike cut between its two keys' windows lands the first hit only; one cut
    /// before its first window lands nothing ([`SimWorld::cut_ability_strike`]); a cut of
    /// another strike number leaves it.
    #[test]
    fn a_cut_ability_strike_strikes_nothing_after_its_cut() {
        const STRIKE: u64 = 7;
        const OTHER_STRIKE: u64 = 8;
        let mut world = close_fight();
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").view = Some(nw_messages::LookDir {
            yaw: FACING_WEST,
            pitch: 0.0,
        });
        let attack = two_key_light();
        let open = melee_window(&attack)[0];
        // The first key's window is the sword light attack's own.
        let first_close = window(AttackKind::Light)[1];
        world.start_ability_strike(entity, (STRIKE, attack.clone(), 0.0), NOW, NOW);
        world.cut_ability_strike(entity, Some(OTHER_STRIKE), NOW);
        let mut landed = through(&mut world, NOW + open, NOW + first_close);
        world.cut_ability_strike(entity, Some(STRIKE), NOW + first_close);
        landed.extend(through(&mut world, NOW + first_close, NOW + LONG_AFTER_MS));
        assert!(
            matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()),
            "the first key's hit only: {landed:?}"
        );
        let later = NOW + LONG_AFTER_MS;
        world.start_ability_strike(entity, (OTHER_STRIKE, attack, 0.0), later, later);
        world.cut_ability_strike(entity, None, later);
        assert!(
            through(&mut world, later, later + LONG_AFTER_MS).is_empty(),
            "cut before its window: nothing"
        );
        assert!(world.player_swings.is_empty());
    }

    /// Retail `12a_msq_15_defeatnavigator` from 182.13 s: the great sword's Dash Attack
    /// (`Ability_Greatsword_DashAttack`, ability key 1, no movement key) carried the own place
    /// 6.2 m along the camera's forward in about a second, where the fragment's root motion goes
    /// 6.1 m; the server's body of the keys alone stood still (key physics study 2026-11-19:
    /// 6 m off in the fresh-start replay).
    #[test]
    fn an_ability_s_root_motion_carries_the_body_with_no_movement_key() {
        /// The Dash Attack's root motion, cut to its start-up and its dash: still to 550 ms,
        /// 6.1 m forward at 1,100 ms (the table's dash is still to 400 ms, 6.1 m at 1,100 ms).
        const STEP_MS: f32 = 550.0;
        const DASH_M: f32 = 6.1;
        /// No mob within the character search of the body on its way.
        const CLEAR_OF_MOB_M: f32 = 30.0;
        /// Input records past the dash's 1.1 s, in messages of three.
        const MESSAGES: u16 = 14;
        const RECORDS_PER_MESSAGE: u16 = 3;
        /// How far the body may end from the dash's end, m: one record's step.
        const ENDS_WITHIN_M: f32 = 0.4;
        /// How far it may go off the dash's line, m.
        const CLOSE_M: f32 = 0.01;
        let mut world = fight_at(MOB_X + CLEAR_OF_MOB_M);
        tick(&mut world, NOW);
        let entity = world.player_by_number(1).expect("player");
        let body_at = |world: &SimWorld| {
            world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position()
        };
        let start = body_at(&world);
        let mut attack = sword().attack(AttackKind::Light).cloned().expect("attack");
        attack.motion = Some(AttackMotion {
            step_ms: STEP_MS,
            offsets: vec![[0.0, 0.0], [0.0, 0.0], [0.0, DASH_M]],
            inherit_velocity: false,
            inherit_max_mps: None,
            decel_mps2: [0.0; 2],
        });
        world.start_ability_strike(entity, (0, attack, 0.0), NOW, NOW);
        for index in 0..MESSAGES {
            let first = 1 + index * RECORDS_PER_MESSAGE;
            let records = message(first, &[Key::Hold; RECORDS_PER_MESSAGE as usize]);
            let at = NOW + u64::from(first + RECORDS_PER_MESSAGE) * u64::from(INPUT_RECORD_MS);
            let _ = world.move_from_input(&connection(1), &records, at);
        }
        let end = body_at(&world);
        // The records face west (-x): the dash goes along the camera's forward.
        assert!(
            (start.x - end.x - DASH_M).abs() < ENDS_WITHIN_M && (end.y - start.y).abs() < CLOSE_M,
            "the dash carries the body {DASH_M} m west: from {start:?} to {end:?}"
        );
    }

    #[test]
    fn a_hold_to_the_charge_starts_the_charged_attack_while_the_key_is_held() {
        // Retail newchar capture: the greatsword's charged hit (2071) came 998 ms after the
        // press, before the release at 1181 ms. The tutorial sword's own states started the
        // charged attack (`2922`) in the 19th record after the press: presses 1863 and 2441,
        // charged attacks 1882 and 2460 (`seqmine-2026-11-17/attackseq3`).
        const RETAIL_CHARGED_RECORD: u64 = 19;
        let charged_at = sword().charged_at_ms.expect("charge");
        let hold_records = runner_record_at(charged_at, INPUT_FRAME_S);
        assert_eq!(hold_records, RETAIL_CHARGED_RECORD);
        let mut world = sword_fight();
        let mut keys = vec![Key::Press];
        keys.extend(std::iter::repeat_n(
            Key::Held,
            usize::try_from(hold_records).expect("records"),
        ));
        key_input(&mut world, &connection(1), &message(1, &keys), NOW);
        assert_eq!(world.player_swings[0].kind, Some(AttackKind::Charged));
        // It starts in the record whose hold reaches the charge, the newest, and counts from the
        // start of that record's frame.
        let due = frame_start_ms(NOW) + window(AttackKind::Charged)[0];
        assert!(world.player_swings_due(due - 1).is_empty());
        assert_eq!(world.player_swings_due(due).len(), 1, "before the release");
        let next = u16::try_from(hold_records).expect("counter") + 2;
        key_input(
            &mut world,
            &connection(1),
            &message(next, &[Key::Release]),
            NOW + INTERVAL_MS,
        );
        assert!(
            world.player_swings_due(NOW + LONG_AFTER_MS).is_empty(),
            "the release starts nothing more"
        );
    }

    /// Heavy hold study 2026-11-29: every retail record's frame time is 0.0333 or 0.05 s, and a
    /// longer one counts as 0.05 s.
    #[test]
    fn a_record_counts_its_frame_time_in_30_hz_records() {
        const THIRTY_HZ_S: f32 = 1.0 / 30.0;
        const TWENTY_HZ_S: f32 = 0.05;
        const ONE_SECOND_S: f32 = 1.0;
        assert_eq!(record_share(THIRTY_HZ_S), ONE_RECORD_SHARE);
        assert_eq!(record_share(TWENTY_HZ_S), THROTTLED_RECORD_SHARE);
        assert_eq!(
            record_share(ONE_SECOND_S),
            THROTTLED_RECORD_SHARE,
            "no longer hold"
        );
        assert_eq!(
            record_share(crate::camera::RecordView::default().frame_s()),
            ONE_RECORD_SHARE,
            "a record without a frame time"
        );
    }

    /// Heavy hold study 2026-11-29: a throttled 20 Hz client's records are 50 ms; counted by
    /// records, its holds took 1.5 times as long and its charged attacks stopped.
    #[test]
    fn a_throttled_client_s_hold_starts_the_charged_attack_by_its_time_with_keyboard_and_pad() {
        const THROTTLED_FRAME_S: f32 = 0.05;
        let charged_at = sword().charged_at_ms.expect("charge");
        let throttled = runner_record_at(charged_at, THROTTLED_FRAME_S);
        assert!(
            throttled < runner_record_at(charged_at, INPUT_FRAME_S),
            "fewer 50 ms records"
        );
        let kind_after = |device: InputDevice, records: u64| {
            let mut world = sword_fight();
            let mut keys = vec![Key::Press];
            keys.extend(std::iter::repeat_n(
                Key::Held,
                usize::try_from(records).expect("records"),
            ));
            let mut message = held_message(device, (ClientKey::Attack, &[]), 1, &keys);
            for record in &mut message {
                record.bit_5 = Some(THROTTLED_FRAME_S);
            }
            key_input(&mut world, &connection(1), &message, NOW);
            world.player_swings.first().and_then(|swing| swing.kind)
        };
        for device in [InputDevice::Keys, InputDevice::Pad] {
            assert_eq!(
                kind_after(device, throttled - 1),
                None,
                "{device:?}: before the charge"
            );
            assert_eq!(
                kind_after(device, throttled),
                Some(AttackKind::Charged),
                "{device:?}: at the charge's time"
            );
        }
    }

    #[test]
    fn the_hold_picks_the_light_or_the_heavy_attack() {
        // The sword's `Attack_Start_Charge`: a release before 333 ms is the light attack, from
        // 333 ms the heavy one. Retail own states (`seqmine-2026-11-17/attackseq3`): a great
        // sword key let go in the 8th record after its press started the light (5 of 5), in
        // the 9th the heavy (4 of 4); a war hammer's the same (1 and 1).
        const RETAIL_HEAVY_RELEASE_RECORD: u64 = 9;
        let heavy_from = sword().heavy_from_ms.expect("heavy");
        let heavy_record = runner_record_at(heavy_from, INPUT_FRAME_S);
        assert_eq!(heavy_record, RETAIL_HEAVY_RELEASE_RECORD);
        let kind_of = |release_record: u64| {
            let mut world = sword_fight();
            let mut keys = vec![Key::Press];
            keys.extend(std::iter::repeat_n(
                Key::Held,
                usize::try_from(release_record).expect("records") - 1,
            ));
            keys.push(Key::Release);
            key_input(&mut world, &connection(1), &message(1, &keys), NOW);
            world.player_swings[0].kind
        };
        assert_eq!(kind_of(heavy_record - 1), Some(AttackKind::Light));
        assert_eq!(kind_of(heavy_record), Some(AttackKind::Heavy));
    }

    #[test]
    fn a_press_attacks_at_its_release_in_a_later_message() {
        let mut world = close_fight();
        let pressed = message(1, &[Key::Press, Key::Held]);
        key_input(&mut world, &connection(1), &pressed, NOW);
        assert!(light_through(&mut world, NOW).is_empty());
        let released = message(3, &[Key::Release]);
        key_input(&mut world, &connection(1), &released, NOW + INTERVAL_MS);
        assert_eq!(light_through(&mut world, NOW + INTERVAL_MS).len(), 1);
    }

    /// The retail tutorial's attack key messages of the sword and of the great sword
    /// ([`retail_swings`]).
    const RETAIL_TUTORIAL_SWORD_KEYS: &str =
        include_str!("testdata/tutorial-sword-keys-2026-09-18.txt");
    const RETAIL_TUTORIAL_GREATSWORD_KEYS: &str =
        include_str!("testdata/tutorial-greatsword-keys-2026-09-18.txt");
    /// Row 1 of the retail records of [`RETAIL_TUTORIAL_SWORD_KEYS`] and of
    /// [`RETAIL_TUTORIAL_GREATSWORD_KEYS`] that carry one: the client's proposals, which the
    /// server follows ([`retail_swings`]).
    const RETAIL_TUTORIAL_SWORD_PROPOSALS: &str =
        include_str!("testdata/tutorial-sword-proposals-2026-09-18.txt");
    const RETAIL_TUTORIAL_GREATSWORD_PROPOSALS: &str =
        include_str!("testdata/tutorial-greatsword-proposals-2026-09-18.txt");
    /// The great sword's retail `MannequinTag`.
    const GREATSWORD_STANCE: &str = "2H_Melee,GreatSword";

    /// The kind and start record (the time of the record its fragment started in, ms after
    /// [`NOW`]: its windows count from the start of that record's frame, [`frame_start_ms`]) of
    /// every swing that the retail messages `keys` start with the weapon of stance `stance` in
    /// the hand, each message read at its own time after [`NOW`], with the attack and sequence
    /// tables that `tables` puts on the test data. Each record carries its retail row 1 from
    /// `proposals` (a counter and three values a line): in a light chain the client named the
    /// next light there, some in records with no attack key bit (sword records 1785, 2146, 2179
    /// and 2542), and the retail server started it in that record. The records of the messages
    /// that `keys` leaves out (those without an attack key bit) are read before the next
    /// message as holds, each one 30 Hz frame ([`INPUT_FRAME_S`]) after the record before it and
    /// no later than the next message's time less the frames to its newest record (the
    /// client's frames are longer at times: the great sword's gap from 6,179 to 82,428 ms holds
    /// 2,193 records, 34.8 ms each). A buffered step starts in the first record after its start
    /// time, as in the client's whole stream.
    fn retail_swings(
        keys: &str,
        proposals: &str,
        stance: &str,
        hits: &[RetailHit],
        tables: impl FnOnce(CombatData) -> CombatData,
    ) -> Vec<(AttackKind, u64)> {
        /// The flags of a record of the retail messages: the attack key's press, release and
        /// hold bits; a record with none is a [`Key::Hold`]. Each record holds the keyboard's
        /// whole set of its phase ([`Key`]).
        const PRESS: &str = "P";
        const RELEASE: &str = "R";
        const HELD: &str = "H";
        let mut source = crate::combat::test_support::test_source();
        for (_, weapon) in &mut source.weapons {
            weapon.stance = nw_content::player_attacks::stance_key(stance);
        }
        // The starter kit's sword is of the weapon row whose stance is `stance`.
        let mut world = sword_fight();
        replace_combat_data(&mut world, Arc::new(tables(test_data_of(source))));
        let entity = world.player_by_number(1).expect("player");
        let mut hits = hits.iter().peekable();
        let mut swings = Vec::new();
        let frames_ms = |records: u16| clock_ms(u64::from(records) * frame_us(INPUT_FRAME_S));
        let mut last_read: Option<(u16, u64)> = None;
        let proposals: std::collections::HashMap<u16, [u64; 3]> = proposals
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| {
                let values: Vec<u64> = line
                    .split(' ')
                    .map(|value| value.parse().expect("row 1 value"))
                    .collect();
                let [counter, sequence, states, second_sequence] = values[..] else {
                    panic!("a counter and three row 1 values: {line}");
                };
                (
                    u16::try_from(counter).expect("counter"),
                    [sequence, states, second_sequence],
                )
            })
            .collect();
        let retail_record = |counter: u16, key: Key| {
            let mut record = message(counter, &[key]).remove(0);
            record.row_1 = proposals.get(&counter).copied();
            record
        };
        for line in keys.lines().filter(|line| !line.starts_with('#')) {
            let mut fields = line.split(' ');
            let after_ms: u64 = fields.next().and_then(|ms| ms.parse().ok()).expect("time");
            let records: Vec<InputRecord> = fields
                .map(|record| {
                    let (counter, flags) = record.split_once(':').expect("counter:flags");
                    let key = match flags {
                        PRESS => Key::Press,
                        RELEASE => Key::Release,
                        HELD => Key::Held,
                        _ => Key::Hold,
                    };
                    retail_record(counter.parse().expect("counter"), key)
                })
                .collect();
            let newest = records.first().expect("a record").u16_after_mask;
            let oldest = records.last().expect("a record").u16_after_mask;
            let mut reads: Vec<(u64, Vec<InputRecord>)> = Vec::new();
            if let Some((last, last_ms)) = last_read {
                for counter in last + 1..oldest {
                    let read_ms = (last_ms + frames_ms(counter - last))
                        .min(after_ms - frames_ms(newest - counter));
                    reads.push((read_ms, vec![retail_record(counter, Key::Hold)]));
                }
            }
            reads.push((after_ms, records));
            last_read = Some((newest, after_ms));
            for (read_ms, records) in reads {
                // A hit lands before the first read of the record that started its reaction,
                // at its 2218 time or that read's, the earlier.
                let read_newest = records.first().expect("a record").u16_after_mask;
                while let Some(hit) = hits.next_if(|hit| !counter_is_newer(hit.record, read_newest))
                {
                    world.react_to_hit(
                        entity,
                        mob(),
                        shaking(hit.power_level, hit.hit_stun),
                        hit.guard,
                        NOW + hit.at_ms.min(read_ms),
                    );
                }
                key_input(&mut world, &connection(1), &records, NOW + read_ms);
                swings.extend(world.player_swings.drain(..).filter_map(|swing| {
                    Some((swing.kind?, swing.started_ms + test_frame_ms() - NOW))
                }));
            }
        }
        swings
    }

    /// The retail attacks of [`RETAIL_TUTORIAL_SWORD_KEYS`]: the own slayer starts of the sword's
    /// lights (`463`, `484`, `2030`), its charged attack (`2922`, 19 records into the hold) and
    /// its heavy attack (`549`, at the release 18 records after the press), in ms after the
    /// first message (Observed, newchar 2026-09-18 from 1792695769613 ms).
    const RETAIL_TUTORIAL_SWORD_ATTACKS: [(AttackKind, u64); 22] = [
        (AttackKind::Light, 132),
        (AttackKind::Light, 700),
        (AttackKind::Light, 1_215),
        (AttackKind::Light, 2_116),
        (AttackKind::Charged, 5_366),
        (AttackKind::Light, 6_233),
        (AttackKind::Light, 6_798),
        (AttackKind::Light, 7_266),
        (AttackKind::Heavy, 13_432),
        (AttackKind::Light, 14_167),
        (AttackKind::Light, 14_799),
        (AttackKind::Light, 15_265),
        (AttackKind::Light, 16_300),
        (AttackKind::Light, 17_015),
        (AttackKind::Light, 17_530),
        (AttackKind::Light, 18_532),
        (AttackKind::Charged, 24_648),
        (AttackKind::Light, 25_348),
        (AttackKind::Light, 25_949),
        (AttackKind::Light, 26_432),
        (AttackKind::Light, 27_367),
        (AttackKind::Light, 28_248),
    ];
    /// The same of [`RETAIL_TUTORIAL_GREATSWORD_KEYS`]: the lights `4510`, `486` and `494` and
    /// the charged attack `57` (Observed, from 1792695887395 ms), with the hit reactions of
    /// [`RETAIL_TUTORIAL_GREATSWORD_HITS`] between them.
    const RETAIL_TUTORIAL_GREATSWORD_ATTACKS: [(AttackKind, u64); 23] = [
        (AttackKind::Charged, 614),
        (AttackKind::Light, 1_365),
        (AttackKind::Light, 2_213),
        (AttackKind::Light, 3_095),
        (AttackKind::Light, 3_830),
        (AttackKind::Light, 4_613),
        (AttackKind::Light, 5_497),
        (AttackKind::Light, 6_214),
        (AttackKind::Light, 82_727),
        (AttackKind::Light, 83_545),
        (AttackKind::Light, 84_295),
        (AttackKind::Light, 85_212),
        (AttackKind::Light, 85_927),
        (AttackKind::Light, 86_661),
        (AttackKind::Light, 88_045),
        (AttackKind::Light, 88_776),
        (AttackKind::Light, 224_620),
        (AttackKind::Light, 225_555),
        (AttackKind::Light, 226_287),
        (AttackKind::Light, 227_140),
        (AttackKind::Light, 227_855),
        (AttackKind::Charged, 231_410),
        (AttackKind::Light, 233_004),
    ];
    /// A mob's hit of the retail tutorial that shook the player.
    struct RetailHit {
        /// Its 2218, ms after the first message.
        at_ms: u64,
        /// The record whose own state started its reaction (`14=`): the server took the hit
        /// before it read that record, and the 2218 went out after.
        record: u16,
        power_level: u32,
        /// Frames.
        hit_stun: u32,
        guard: Option<Guard>,
    }

    /// The hits of [`RETAIL_TUTORIAL_GREATSWORD_KEYS`] that shook the player (Observed, newchar
    /// 2026-09-18, the 2218 times and the own reaction states' start records; front hits, the levels and stuns of the reactions the
    /// player played: `2960` (`r_R2_F`, level 2) ended 17 and 15 records after its start
    /// (`HitStun` 18 of `Attack_Stretch_Smash`, 16 of `Attack_SwipeR_01`), `3446` (`r_R1_F`) 12
    /// twice, `3528` (`r_R3_F`) 24; the guard break `2125` (`r_B0_Break`) after a blocked
    /// 2218 that took the last stamina).
    const RETAIL_TUTORIAL_GREATSWORD_HITS: [RetailHit; 6] = [
        RetailHit {
            at_ms: 87_406,
            record: 7682,
            power_level: 2,
            hit_stun: 18,
            guard: None,
        },
        RetailHit {
            at_ms: 223_969,
            record: 11780,
            power_level: 0,
            hit_stun: 0,
            guard: Some(Guard::Broken),
        },
        RetailHit {
            at_ms: 228_869,
            record: 11927,
            power_level: 2,
            hit_stun: 16,
            guard: None,
        },
        RetailHit {
            at_ms: 231_969,
            record: 12020,
            power_level: 1,
            hit_stun: 13,
            guard: None,
        },
        RetailHit {
            at_ms: 232_436,
            record: 12034,
            power_level: 1,
            hit_stun: 13,
            guard: None,
        },
        RetailHit {
            at_ms: 233_104,
            record: 12054,
            power_level: 3,
            hit_stun: 25,
            guard: None,
        },
    ];

    /// How far one of our swings may start from the retail attack it stands for: six input
    /// records (Observed: at most 191 ms in these captures; the retail times are the times of
    /// the server's answers in the capture, ours the times of the swings' start records).
    const RETAIL_ATTACK_MATCH_MS: u64 = 200;

    /// `ours` are the attacks of `retail`, one for one and in order: of the same kind, each
    /// within [`RETAIL_ATTACK_MATCH_MS`].
    fn assert_retail_attacks(ours: &[(AttackKind, u64)], retail: &[(AttackKind, u64)]) {
        assert_retail_attacks_but(ours, retail, &[]);
    }

    /// A retail attack whose start retail itself decides two ways, and the time our swing for it
    /// starts: [`assert_retail_attacks_but`] holds that swing to this time exactly, so any
    /// change to it shows.
    struct SplitStart {
        retail_ms: u64,
        ours_ms: u64,
    }

    /// The light of the retail sword tutorial whose press came 33.7 ms after its link's buffer
    /// start (ledger `c2/297`, record 2542, the key let go at 433 ms of the light before):
    /// retail started it only at the next press, 316 ms after our swing. Over 209 retail
    /// ledgers retail took 494 of 507 such edge presses at once, and no recorded fact (frame
    /// time, hits, status effects, target lock, keys, stamina-free actions, the transition's
    /// input) splits the 13 it did not (study 2026-12-11): the runner takes it at once.
    const RETAIL_SPLIT_SWORD_LIGHT: SplitStart = SplitStart {
        retail_ms: 28_248,
        ours_ms: 27_932,
    };

    /// `ours` are the attacks of `retail` as [`assert_retail_attacks`] holds them, but for the
    /// attacks of `splits`, whose swings start at their own time.
    fn assert_retail_attacks_but(
        ours: &[(AttackKind, u64)],
        retail: &[(AttackKind, u64)],
        splits: &[SplitStart],
    ) {
        assert_eq!(ours.len(), retail.len(), "retail's attack count: {ours:?}");
        for ((our, ms), (kind, at_ms)) in ours.iter().zip(retail) {
            let split = splits.iter().find(|split| split.retail_ms == *at_ms);
            let matches = match split {
                Some(split) => *ms == split.ours_ms,
                None => ms.abs_diff(*at_ms) <= RETAIL_ATTACK_MATCH_MS,
            };
            assert!(
                our == kind && matches,
                "the retail {kind:?} at {at_ms} ms: our {our:?} at {ms} ms"
            );
        }
    }

    #[test]
    fn the_retail_tutorial_taps_start_light_attacks() {
        // Live 2026-11-12 (tutorial): light presses that started no light swing. The retail
        // tutorial's own presses, message by message, through the attack key code.
        let with_reactions = crate::world::hit_reaction::test_support::with_reactions;
        assert_retail_attacks_but(
            &retail_swings(
                RETAIL_TUTORIAL_SWORD_KEYS,
                RETAIL_TUTORIAL_SWORD_PROPOSALS,
                crate::combat::test_support::TEST_SWORD_STANCE,
                &[],
                with_reactions,
            ),
            &RETAIL_TUTORIAL_SWORD_ATTACKS,
            &[RETAIL_SPLIT_SWORD_LIGHT],
        );
        assert_retail_attacks(
            &retail_swings(
                RETAIL_TUTORIAL_GREATSWORD_KEYS,
                RETAIL_TUTORIAL_GREATSWORD_PROPOSALS,
                GREATSWORD_STANCE,
                &RETAIL_TUTORIAL_GREATSWORD_HITS,
                with_reactions,
            ),
            &RETAIL_TUTORIAL_GREATSWORD_ATTACKS,
        );
    }

    /// `data` with the attack and sequence tables of the repository's content layout.
    fn with_built_tables(data: CombatData) -> CombatData {
        let layout = nw_content::layout::repo_layout();
        crate::combat::test_support::with_runner_tables(
            data.with_player_attacks(
                nw_content::player_attacks::PlayerAttacks::load(&layout)
                    .expect("player attack table"),
            )
            .with_player_sequences(
                nw_content::player_sequences::PlayerSequences::load(&layout)
                    .expect("player sequence table"),
            ),
        )
    }

    #[test]
    #[ignore = "needs the build 25810808 content in NW_CONTENT_DIR"]
    fn the_built_tables_start_the_retail_tutorial_sword_attacks() {
        // The table `content-tool player-attacks` builds from the paks: the retail tutorial's
        // sword attacks.
        assert_retail_attacks_but(
            &retail_swings(
                RETAIL_TUTORIAL_SWORD_KEYS,
                RETAIL_TUTORIAL_SWORD_PROPOSALS,
                crate::combat::test_support::TEST_SWORD_STANCE,
                &[],
                with_built_tables,
            ),
            &RETAIL_TUTORIAL_SWORD_ATTACKS,
            &[RETAIL_SPLIT_SWORD_LIGHT],
        );
    }

    #[test]
    #[ignore = "needs the build 25810808 content in NW_CONTENT_DIR"]
    fn the_built_tables_start_the_retail_tutorial_great_sword_attacks_with_its_reactions() {
        // The tables `content-tool player-attacks` builds from the paks (with the chained clips
        // timed, 2026-11-12) and the mined sequences: the great sword's attacks with the six
        // retail hits played by the built reaction rows.
        assert_retail_attacks(
            &retail_swings(
                RETAIL_TUTORIAL_GREATSWORD_KEYS,
                RETAIL_TUTORIAL_GREATSWORD_PROPOSALS,
                GREATSWORD_STANCE,
                &RETAIL_TUTORIAL_GREATSWORD_HITS,
                with_built_tables,
            ),
            &RETAIL_TUTORIAL_GREATSWORD_ATTACKS,
        );
    }

    #[test]
    fn a_counter_that_starts_again_after_a_level_load_is_read() {
        /// The client's count before the open-world load (run-9 capture: 11336), then 1.
        const BEFORE_LOAD: u16 = 11_336;
        assert!(counter_is_newer(1, BEFORE_LOAD), "the count starts again");
        assert!(
            !counter_is_newer(BEFORE_LOAD - 3, BEFORE_LOAD),
            "an older copy"
        );
        assert!(counter_is_newer(0, u16::MAX), "the count wraps");
        let mut world = close_fight();
        key_input(
            &mut world,
            &connection(1),
            &message(BEFORE_LOAD, &[Key::Hold]),
            NOW,
        );
        let restarted = message(1, &[Key::Press, Key::Release]);
        key_input(&mut world, &connection(1), &restarted, NOW + INTERVAL_MS);
        assert_eq!(
            light_through(&mut world, NOW + INTERVAL_MS).len(),
            1,
            "the attack after the load swings"
        );
    }

    #[test]
    fn an_older_copy_is_not_read_again() {
        let mut world = close_fight();
        let tap = message(5, &[Key::Press, Key::Release]);
        key_input(&mut world, &connection(1), &tap, NOW);
        assert_eq!(light_through(&mut world, NOW).len(), 1);
        // The next message repeats records 5 and 6 after the new record 7.
        let mut next = message(7, &[Key::Hold]);
        next.extend(tap);
        key_input(&mut world, &connection(1), &next, NOW + INTERVAL_MS);
        assert!(light_through(&mut world, NOW + INTERVAL_MS).is_empty());
    }

    #[test]
    fn presses_before_the_attacks_links_start_nothing_and_a_swing_out_of_reach_misses() {
        let mut world = awake_fight();
        join(&mut world, 2, MOB_X + 10.0);
        let records = message(
            1,
            &[
                Key::Press,
                Key::Release,
                Key::Press,
                Key::Release,
                Key::Press,
                Key::Release,
            ],
        );
        assert!(key_input(&mut world, &connection(2), &records, NOW).is_empty());
        assert_eq!(
            world.player_swings.len(),
            1,
            "one attack: the others came too soon"
        );
        // The first release, four records before the newest, starts it: from the start of that
        // record's frame.
        let start = frame_start_ms(NOW - 4 * u64::from(INPUT_RECORD_MS));
        assert_eq!(world.player_swings[0].started_ms, start);
        let opened = world.player_swings_due(start + light_hit_ms());
        assert!(opened.is_empty(), "it waits through its window: {opened:?}");
        assert_eq!(
            world.player_swings_due(start + window(AttackKind::Light)[1]),
            vec![Ok(AttackOutcome::Missed)],
            "and misses when it closes"
        );
    }

    /// The records of one message: a tap, holds up to `link_ms` after its release, and another
    /// tap.
    fn tap_then_tap(link_ms: u64) -> Vec<InputRecord> {
        let holds = usize::try_from(link_ms.div_ceil(u64::from(INPUT_RECORD_MS))).expect("records");
        let mut keys = vec![Key::Press, Key::Release];
        keys.extend(std::iter::repeat_n(Key::Hold, holds));
        keys.extend([Key::Press, Key::Release]);
        message(1, &keys)
    }

    #[test]
    fn a_second_attack_in_one_message_is_too_fast() {
        let link = sword().light.expect("light").links[1];
        let mut world = sword_fight();
        let records = tap_then_tap(link.from_ms);
        assert_eq!(
            key_input(&mut world, &connection(1), &records, NOW),
            vec![Err(AttackRefusal::TooFast)],
            "the second light attack of the combo came in the same message"
        );
        assert_eq!(world.player_swings.len(), 1);
    }

    /// A swing's hit keeps no attack interval: the script runner starts each combo step at its
    /// link (the retail sword's C2 hits 367 ms after its C1: `player-attacks.json`, C1 window
    /// from 333 ms, link start 533 ms, C2 window from 167 ms). With an interval longer than the
    /// whole combo, both steps of a linked combo land on the mob.
    #[test]
    fn both_steps_of_a_linked_combo_land_whatever_the_attack_interval() {
        /// Longer than the two steps together.
        const LONG_INTERVAL_MS: u64 = 60_000;
        let buffered = sword().light.expect("light").links[0];
        let mut world = sword_fight();
        world.combat.min_attack_interval_ms = LONG_INTERVAL_MS;
        tap_then_buffered_press(&mut world, &buffered, play_record_ms);
        let second = world.player_swings.last().expect("second swing");
        let end_ms = second.started_ms + second.attack.length_ms;
        let results = through(&mut world, NOW, end_ms);
        let hits = results
            .iter()
            .filter(|result| matches!(result, Ok(AttackOutcome::Hit { .. })))
            .count();
        assert_eq!(hits, 2, "{results:?}");
    }

    #[test]
    fn a_press_in_a_link_starts_the_next_combo_step_and_after_the_attack_the_first() {
        let sword = sword();
        let light = sword.light.clone().expect("light");
        let buffered = light.links[0];
        let second = sword.combo[buffered.step - 1]
            .light
            .clone()
            .expect("second light");
        let mut world = sword_fight();
        let due = tap_then_buffered_press(&mut world, &buffered, play_record_ms);
        let swing = world.player_swings.last().expect("second swing");
        assert_eq!(swing.attack.action, second.action);
        // It starts in its record, read at its time, and counts that record's frame.
        assert_eq!(swing.started_ms, frame_start_ms(play_record_ms(due)));
        // A tap before the second attack's links starts nothing...
        let after_record = due + records_in(second.length_ms) + 1;
        for counter in due + 1..after_record {
            let key = match counter - due {
                1 => Key::Press,
                2 => Key::Release,
                _ => Key::Hold,
            };
            key_input(
                &mut world,
                &connection(1),
                &message(counter, &[key]),
                play_record_ms(counter),
            );
        }
        assert_eq!(world.player_swings.len(), 2);
        // ...and one after it starts the stance's first step at its release.
        for (counter, key) in [(after_record, Key::Press), (after_record + 1, Key::Release)] {
            key_input(
                &mut world,
                &connection(1),
                &message(counter, &[key]),
                play_record_ms(counter),
            );
        }
        let third = world.player_swings.last().expect("third swing");
        assert_eq!(third.attack.action, light.action);
        assert_eq!(
            third.started_ms,
            frame_start_ms(play_record_ms(after_record + 1))
        );
    }

    #[test]
    fn a_swing_with_no_mob_in_reach_still_swings_and_misses() {
        let mut world = awake_fight();
        join(&mut world, 2, MOB_X + 10.0);
        assert_eq!(
            swing(&mut world, 2, facing(FACING_WEST), AttackKind::Light, NOW),
            vec![Ok(AttackOutcome::Missed)]
        );
        assert_eq!(
            swing(&mut world, 7, facing(FACING_WEST), AttackKind::Light, NOW),
            vec![Err(AttackRefusal::NotInWorld)]
        );
    }

    #[test]
    fn a_swing_at_nothing_is_still_a_swing() {
        // Run 13: 34 swings at nothing went to the log as refused. The client plays them: its
        // action goes to its own state and the other players' views, attacks cost no stamina,
        // and only the hit is absent.
        /// The sword's first light attack from the stand (`1H_Melee`, `Sword`) in the build's
        /// sequence table: the own slayer start of each retail tutorial light
        /// ([`RETAIL_TUTORIAL_SWORD_ATTACKS`]). The press record starts the press start
        /// `Attack_Start_Charge` (1221); the release record starts the light, and the own state
        /// of the tick sends the newest start.
        const LIGHT_SEQUENCE: u64 = 463;
        let mut world = awake_fight();
        join(&mut world, 2, MOB_X + 10.0);
        let entity = world.player_by_number(2).expect("player");
        // The player's own actions swing the weapon it wears: the starter kit's sword.
        world.world.get_mut::<Player>(entity).expect("player").gear = gear::tests::starter_gear();
        let records = message(1, &[Key::Press, Key::Release]);
        let release_counter = records.first().expect("the release, newest").u16_after_mask;
        let _ = world.move_from_input(&connection(2), &records, NOW);
        assert!(world.attack_input(&connection(2), &records, NOW).is_empty());
        let started = world.player_swings.first().expect("a swing").started_ms;
        assert_eq!(
            world.player_swings_due(started + window(AttackKind::Light)[1]),
            vec![Ok(AttackOutcome::Missed)]
        );
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        let released_in = crate::world::members::own_state_counter(
            crate::world::tests::TEST_OWN_STATE_LEAD,
            release_counter,
        );
        player.slayer.advance(released_in, NOW);
        let due = player.slayer.take_due().state.expect("the action goes out");
        assert_eq!(due.sequence, LIGHT_SEQUENCE);
        assert_eq!(due.started, Some(released_in));
        assert!(player.stamina.take_change().is_none(), "no stamina spent");
    }

    #[test]
    fn a_swing_turns_to_its_homing_target_and_misses_what_its_shape_does_not_reach() {
        /// 50 degrees off the facing: inside the sword homing's 60 degrees.
        const OFF_DEG: f32 = 50.0;
        let mut world = close_fight();
        assert!(matches!(
            swing(&mut world, 1, facing(FACING_WEST - OFF_DEG.to_radians()), AttackKind::Light, NOW).as_slice(),
            [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()
        ));
        assert_eq!(
            swing(
                &mut world,
                1,
                facing(FACING_EAST),
                AttackKind::Light,
                NOW + LONG_AFTER_MS
            ),
            vec![Ok(AttackOutcome::Missed)],
            "no homing to a mob behind, and the swing is in front"
        );
        // Inside the homing's 3.75 m radius, beyond the blade.
        let mut far = fight_at(MOB_X + 3.0);
        tick(&mut far, NOW);
        assert_eq!(
            swing(&mut far, 1, facing(FACING_WEST), AttackKind::Light, NOW),
            vec![Ok(AttackOutcome::Missed)],
            "the homing turns, the client moves the body: the shape does not reach"
        );
    }

    /// A swing names the hit volume of the mob that it meets (retail: the 2071 hits on the damned
    /// name their slice's volumes); a mob without volumes keeps the torso.
    #[test]
    fn a_swing_names_the_hit_volume_of_the_mob_it_meets() {
        let dealt = |world: &mut SimWorld| {
            world.take_messages();
            assert!(matches!(
                swing(world, 1, facing(FACING_WEST), AttackKind::Light, NOW).as_slice(),
                [Ok(AttackOutcome::Hit { .. })]
            ));
            messages_to(&world.take_messages(), 1)
                .into_iter()
                .find_map(|message| match message {
                    ServerMessage::DamageDealt(dealt) => Some(dealt),
                    _ => None,
                })
                .expect("a 2071")
        };
        let mut plain = close_fight();
        assert_eq!(dealt(&mut plain), light_hit_dealt(&plain), "the torso");
        let shin = nw_content::creature_animations::HitVolume {
            name: "Leg_L_Shin".to_owned(),
            from_mm: [0, 0, 0],
            to_mm: [0, 0, 2_000],
            radius_mm: 1_000,
            headshot: false,
        };
        let mut world = close_fight();
        world.mobs.set_bodies(Arc::new(
            crate::mobs::MobBodies::default().with_hit_volumes(
                [],
                [(
                    nw_formats::objectstream::lowercase_crc32(
                        crate::combat::test_support::TEST_MOB,
                    ),
                    Arc::from([shin]),
                )],
            ),
        ));
        assert_eq!(
            dealt(&mut world).u32_d,
            nw_formats::objectstream::lowercase_crc32("leg_l_shin")
        );
    }

    /// A world after a tick at `NOW` with the mob, at first 1 m west of player 1, lunged 4 m away
    /// behind it on the server, and where it stands now; the client still shows it in front.
    fn lunged_away() -> (SimWorld, Position) {
        const LUNGE_M: f32 = 4.0;
        let mut world = fight_at(MOB_X + 1.0);
        tick(&mut world, NOW);
        let entity = world.by_connection[&connection(1)];
        let from = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let away = Position {
            x: MOB_X - LUNGE_M,
            ..from
        };
        let away = world.mobs.lunge(mob(), away, LUNGE_M).expect("lunged");
        (world, away)
    }

    #[test]
    fn a_swing_finds_a_mob_where_it_stood_in_the_look_back() {
        // Retail confirms a melee hit up to 0.2 s back
        // (`javelin.server-melee-hit-confirmation-max-lookback-time-sec`).
        let (mut world, _) = lunged_away();
        let window = window(AttackKind::Light);
        let start = NOW - window[0];
        assert!(matches!(
            swing(&mut world, 1, facing(FACING_WEST), AttackKind::Light, start).as_slice(),
            [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()
        ));
        // Past the look-back the old place is gone.
        let (mut world, away) = lunged_away();
        let late_ms = NOW + 7 * TICK_MS;
        world
            .mob_trails
            .record(late_ms, [(mob(), away)].into_iter());
        let late = late_ms - window[0];
        assert_eq!(
            swing(&mut world, 1, facing(FACING_WEST), AttackKind::Light, late),
            vec![Ok(AttackOutcome::Missed)]
        );
    }

    /// Two mobs, at `MOB_X` and 2 m east, and player 1 between them; the targets of a light swing
    /// with the aim `aim`.
    fn two_mobs_aside(aim: Aim) -> Vec<u64> {
        let mut world = world_with_spawns(vec![test_spawn(MOB_X), test_spawn(MOB_X + 2.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 1.0);
        tick(&mut world, NOW);
        swing(&mut world, 1, aim, AttackKind::Light, NOW)
            .into_iter()
            .filter_map(|result| match result {
                Ok(AttackOutcome::Hit { target, .. }) => Some(target),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn one_swing_hits_every_mob_its_shape_passes() {
        // Two mobs side by side, 0.9 m apart, in front of player 1 (retail: 4 of the 84 melee
        // hits of 2026-09-18 were second targets of one swing).
        let beside = |dy: f32| VitalsSpawn {
            position: [MOB_X, 10.0 + dy, 50.0],
            ..test_spawn(MOB_X)
        };
        let mut world = world_with_spawns(vec![beside(-0.45), beside(0.45)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + SWORD_REACH_M);
        tick(&mut world, NOW);
        let mut hit: Vec<u64> = swing(&mut world, 1, facing(FACING_WEST), AttackKind::Light, NOW)
            .into_iter()
            .filter_map(|result| match result {
                Ok(AttackOutcome::Hit { target, .. }) => Some(target),
                _ => None,
            })
            .collect();
        hit.sort_unstable();
        assert_eq!(
            hit,
            vec![mob_entity(0), mob_entity(1)],
            "the second is no second attack"
        );
    }

    /// Live 2026-11-17: light swings missed mobs 2.2 to 3.7 m straight ahead; retail's lunge
    /// moved the body 1.5 to 2.9 m in and the hits landed a median 1.14 m from the mob.
    #[test]
    fn a_swing_lunges_by_its_attack_motion_from_where_it_started() {
        const START_M: f32 = 3.0;
        const LUNGE_M: f32 = 2.0;
        const LUNGE_STEP_MS: f32 = 100.0;
        let swing_with = |motion: Option<AttackMotion>| {
            let mut world = fight_at(MOB_X + START_M);
            tick(&mut world, NOW);
            let mut attack = sword().attack(AttackKind::Light).cloned().expect("attack");
            attack.motion = motion;
            let start = world
                .player_by_number(1)
                .and_then(|entity| world.world.get::<Body>(entity))
                .map(|body| body.motion.position());
            world.player_swings.push(PlayerSwing {
                attacker: connection(1),
                aim: facing(FACING_WEST),
                kind: Some(AttackKind::Light),
                attack,
                started_ms: NOW,
                not_before_ms: NOW,
                hits: Vec::new(),
                swept_ms: None,
                strike: None,
                cut_ms: None,
                start,
            });
            light_through(&mut world, NOW)
        };
        assert_eq!(
            swing_with(None),
            vec![Ok(AttackOutcome::Missed)],
            "the body alone stands out of reach"
        );
        let lunge = AttackMotion {
            step_ms: LUNGE_STEP_MS,
            offsets: vec![[0.0, 0.0], [0.0, LUNGE_M]],
            inherit_velocity: false,
            inherit_max_mps: None,
            decel_mps2: [0.0; 2],
        };
        assert!(
            matches!(
                swing_with(Some(lunge)).as_slice(),
                [Ok(AttackOutcome::Hit { .. })]
            ),
            "the lunge carries the swing in"
        );
    }

    /// Retail: 38 of 539 sword light hits within 1 m had the mob more than 90° off the server's
    /// facing (live 2026-11-17: swings at mobs 0.4 to 0.8 m away missed with the mob behind).
    #[test]
    fn a_mob_overlapping_the_player_is_hit_whatever_the_facing() {
        const OVERLAP_M: f32 = 0.3;
        let mut world = fight_at(MOB_X + OVERLAP_M);
        tick(&mut world, NOW);
        let away = swing(&mut world, 1, facing(-FACING_WEST), AttackKind::Light, NOW);
        assert!(
            away.iter()
                .any(|result| matches!(result, Ok(AttackOutcome::Hit { .. }))),
            "{away:?}"
        );
    }

    /// A shape whose clip names its own `DamageTableRow` hits with that row, not the attack's
    /// (Observed: the flail slam's `1H_Flail_Ability_Slam_Stagger` clip,
    /// `playermaleanims_1h_meleeattach.adb`).
    #[test]
    fn a_shape_with_its_own_damage_row_hits_with_that_row() {
        /// The shape's own row in the test player table.
        const CLIP_ROW: &str = "1H_Sword_Attack1_Clip";
        /// The coefficient of [`CLIP_ROW`]: twice the attack's row.
        const CLIP_FACTOR: f64 = 2.0;
        /// 64 x 2.0 x (1 - 0.35), rounded.
        const CLIP_HIT: u32 = 83;
        let mut world = close_fight();
        let mut source = crate::combat::test_support::test_source();
        let mut clip_row = source
            .attacks
            .iter()
            .find(|row| row.damage_id == LIGHT)
            .cloned()
            .expect("the light row");
        clip_row.damage_id = CLIP_ROW.to_owned();
        clip_row.coefficient = CLIP_FACTOR;
        source.attacks.push(clip_row);
        replace_combat_data(&mut world, Arc::new(test_data_of(source)));
        let mut attack = sword().attack(AttackKind::Light).cloned().expect("attack");
        let AttackHit::Melee { shapes, .. } = &mut attack.hit else {
            panic!("a melee attack");
        };
        for shape in shapes.iter_mut() {
            shape.damage_row = Some(CLIP_ROW.to_owned());
        }
        assert_eq!(attack.damage_row, LIGHT, "the attack keeps its own row");
        world.player_swings.push(PlayerSwing {
            attacker: connection(1),
            aim: facing(FACING_WEST),
            kind: Some(AttackKind::Light),
            attack,
            started_ms: NOW,
            not_before_ms: NOW,
            hits: Vec::new(),
            swept_ms: None,
            strike: None,
            cut_ms: None,
            start: None,
        });
        assert_eq!(
            light_through(&mut world, NOW),
            vec![Ok(AttackOutcome::Hit {
                target: mob(),
                amount: CLIP_HIT
            })]
        );
    }

    #[test]
    fn the_client_names_a_target_only_by_its_lock_and_the_server_checks_it() {
        // Retail 2026-09-18: around 84 melee hits the client sent nothing but inputs and time
        // syncs; row 3 of the input named the hit's target on the 49 hits during a lock, from
        // 734 to 799 ms before them. A lock turns the swing to its target at any angle...
        let locked = |target: u64| Aim {
            lock_target: Some(target),
            ..facing(FACING_EAST)
        };
        assert_eq!(two_mobs_aside(locked(mob_entity(0))), vec![mob_entity(0)]);
        // ...but its target must be in the homing reach.
        let mut world = world_with_spawns(vec![test_spawn(MOB_X), test_spawn(MOB_X - 6.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 1.0);
        tick(&mut world, NOW);
        let far_locked = Aim {
            lock_target: Some(mob_entity(1)),
            ..facing(FACING_WEST)
        };
        assert!(
            matches!(
                swing(&mut world, 1, far_locked, AttackKind::Light, NOW).as_slice(),
                [Ok(AttackOutcome::Hit { target, .. })] if *target == mob_entity(0)
            ),
            "the far locked mob is out of reach: the homing takes the near one"
        );
        // Without a yaw, only the lock aims.
        let no_yaw = Aim::default();
        assert_eq!(two_mobs_aside(no_yaw), Vec::<u64>::new());
    }

    #[test]
    fn a_ghost_mob_in_reach_is_a_target() {
        /// In the sword's reach east of player 1 of [`border`].
        const GHOST_X: f32 = BORDER_X - 1.5 + SWORD_REACH_M;
        let mut world = border();
        world.set_ghosts(&sim_b(), vec![mob_ghost(GHOST_X, MOB_HEALTH, true)], NOW);
        assert_eq!(
            swing(&mut world, 1, facing(FACING_EAST), AttackKind::Light, NOW),
            vec![Ok(AttackOutcome::Missed)],
            "a returning mob is no target"
        );
        world.set_ghosts(&sim_b(), vec![mob_ghost(GHOST_X, MOB_HEALTH, false)], NOW);
        let results = swing(&mut world, 1, facing(FACING_EAST), AttackKind::Light, NOW);
        let [Ok(AttackOutcome::Remote(remote))] = results.as_slice() else {
            panic!("a remote hit");
        };
        assert_eq!(remote.hit.target, mob());
    }

    fn amount(hit: u32) -> f32 {
        f32::from(u16::try_from(hit).expect("small"))
    }

    /// The 2071 of a light sword hit on the mob: the config's attack rows name no damage type,
    /// and the config's armor share.
    fn light_hit_dealt(world: &SimWorld) -> DamageDealtMsg {
        let item = DamageItem {
            tag: HIT_TAG,
            amount: amount(SWORD_HIT),
            scale: (1.0 - world.combat.armor_share) as f32,
        };
        DamageDealtMsg::melee(1, mob(), item, false, false)
    }

    /// A mob's vitals row scales a hit of a damage type (`WKN*` less `ABS*`). Retail: a thrust
    /// hit on a starter sailor (`WKNThrust` 0.2) had the scale 0.8413777 where the slash hit of
    /// the same sword had 0.70114803 (own capture of 2026-09-18); the 2071 carries the armor
    /// share times that row share.
    #[test]
    fn a_mob_row_scales_a_hit_of_a_damage_type_it_is_weak_to_or_absorbs() {
        const WEAKNESS: f64 = 0.2;
        const ABSORPTION: f64 = 0.3;
        /// [`SWORD_HIT`] times 1.2 and times 0.7, rounded.
        const WEAK_HIT: u32 = 50;
        const ABSORBED_HIT: u32 = 29;
        let dealt_with = |added: f64| {
            let mut source = crate::combat::test_support::test_source();
            source.base_types[0].1.taken_by_type = vec![(HIT_TAG, added)];
            let mut world = fight();
            replace_combat_data(&mut world, Arc::new(test_data_of(source)));
            tick(&mut world, NOW);
            world.take_messages();
            world
                .attack(&connection(1), mob(), LIGHT, NOW)
                .expect("hit");
            let dealt = messages_to(&world.take_messages(), 1)
                .into_iter()
                .find_map(|message| match message {
                    ServerMessage::DamageDealt(dealt) => Some(dealt),
                    _ => None,
                })
                .expect("a 2071");
            let kept = 1.0 - world.combat.armor_share;
            (
                dealt.items,
                MOB_HEALTH - mob_health(&mut world).current(),
                kept,
            )
        };
        for (added, hit) in [(WEAKNESS, WEAK_HIT), (-ABSORPTION, ABSORBED_HIT)] {
            let (items, lost, kept) = dealt_with(added);
            assert_eq!(lost, hit, "the mob loses the scaled hit");
            assert_eq!(
                items,
                vec![DamageItem {
                    tag: HIT_TAG,
                    amount: amount(hit),
                    scale: (kept * (1.0 + added)) as f32,
                }]
            );
        }
    }

    /// Retail: 510 of 560 melee hits that could crit from behind a mob were crits; the test
    /// sword never crits from the front.
    #[test]
    fn a_hit_from_behind_a_mob_is_a_crit() {
        let mut world = fight();
        tick(&mut world, NOW);
        let dealt_from = |world: &mut SimWorld, to: nw_bus::Point, now: u64| {
            world.teleport_player(1, to, now);
            world.take_messages();
            world
                .attack(&connection(1), mob(), LIGHT, now)
                .expect("hit");
            messages_to(&world.take_messages(), 1)
                .into_iter()
                .find_map(|message| match message {
                    ServerMessage::DamageDealt(dealt) => Some(dealt),
                    _ => None,
                })
                .expect("a 2071")
        };
        let at = world.mobs.get(mob()).expect("mob").position;
        let yaw = world.mobs.facing(mob()).expect("a tree mob faces");
        // One metre behind and one ahead, along its facing (-sin, cos).
        let place = |ahead: f32| nw_bus::Point {
            x: at.x - yaw.sin() * ahead,
            y: at.y + yaw.cos() * ahead,
            z: at.z,
        };
        let front = dealt_from(&mut world, place(1.0), NOW + TICK_MS);
        assert!(!front.is_crit(), "from the front: {front:?}");
        let back = dealt_from(&mut world, place(-1.0), NOW + TICK_MS + INTERVAL_MS);
        assert!(back.is_crit(), "from behind: {back:?}");
    }

    /// A shield guard of 50 that takes all of a blocked hit (retail damned pistoleer: 50 of 50,
    /// 2 per second).
    const SHIELD_GUARD: MobGuard = MobGuard {
        stamina_max: 50.0,
        stamina_initial: 50.0,
        row_stamina_max: 50.0,
        row_stamina_initial: 50.0,
        tick_rate: 2.0,
        regen_per_s: 2.0,
        mitigation: 1.0,
        beast: false,
    };

    #[test]
    fn a_guarded_mob_sends_each_health_change_after_its_block() {
        // Live 2026-12-11 (VM, a gold pistoleer sentry of 1,120): its health bar went to 876 at
        // the first hit and stayed there through its first block, every later hit and its
        // death, while ours went down to 0. Each health change after a block goes to the
        // player who fights it.
        const HIT: u32 = 100;
        const HITS_AFTER_BLOCK: u32 = 3;
        // The retail look of `CK_Undead_Pistoleer_10WS08_Gold` (prefab table, build 25810808),
        // on the test mob's vitals row: its states go the prefab way, with its recorded vitals.
        let mut prefab: serde_json::Value =
            serde_json::from_str(include_str!("testdata/gold-pistoleer-prefab.json"))
                .expect("prefab json");
        prefab[0]["vitals_id"] = serde_json::Value::from(
            nw_formats::objectstream::lowercase_crc32(crate::combat::test_support::TEST_MOB),
        );
        let prefabs =
            nw_content::mob_prefabs::MobPrefabs::parse(&prefab.to_string()).expect("prefab table");
        let (mob_looks, _) = crate::player_content::MobLooks::of(&prefabs);
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(MOB_X)].into();
        let mut world = fight_in(
            SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                crate::login::WorldIds::random(0).expect("ids"),
                Arc::new(Flat),
                slot("sim-a"),
                combat,
                Arc::new(crate::player_content::PlayerContent {
                    mob_looks,
                    ..crate::player_content::PlayerContent::default()
                }),
            ),
            MOB_X + 2.0,
        );
        world.mobs.set_guard(mob(), SHIELD_GUARD);
        let mut now = NOW;
        tick(&mut world, now);
        let sent_health = |world: &SimWorld, out: &TickOutput| {
            states_of(world, &out.messages, &connection(1), mob())
                .iter()
                .find_map(|state| match state {
                    nw_messages::MemberState::Vitals(vitals) => vitals.slot_0?.health_amount,
                    _ => None,
                })
        };
        world.apply_hit(mob(), 1, HIT, 0, now + 1).expect("a hit");
        now += TICK_MS;
        let first = tick(&mut world, now);
        assert_eq!(
            sent_health(&world, &first),
            Some(amount_of(MOB_HEALTH - HIT))
        );
        assert!(world.mobs.blocking(mob()), "the guard is up");
        world
            .attack(&connection(1), mob(), LIGHT, now + 1)
            .expect("a blocked hit");
        for _ in 0..2 {
            now += TICK_MS;
            tick(&mut world, now);
        }
        for hit in 1..=HITS_AFTER_BLOCK {
            world.apply_hit(mob(), 1, HIT, 0, now + 1).expect("a hit");
            now += TICK_MS;
            let out = tick(&mut world, now);
            assert_eq!(
                sent_health(&world, &out),
                Some(amount_of(MOB_HEALTH - HIT * (hit + 1))),
                "the health after hit {hit} after the block"
            );
        }
    }

    #[test]
    fn a_raised_mob_block_stops_a_hit_and_the_attacker_sees_it_resisted() {
        // All-capture sweep 2026-11-09: 3,315 of 4,586 direct player hits on a mob whose
        // damage receiver said `isBlockActive` 1 came back `Resisted` with 0 damage.
        let mut world = fight();
        world.mobs.set_guard(mob(), SHIELD_GUARD);
        tick(&mut world, NOW);
        assert!(
            world.mobs.blocking(mob()),
            "the guarded mob raises its block"
        );
        world.take_messages();
        let before = mob_health(&mut world).current();
        world
            .attack(&connection(1), mob(), LIGHT, NOW + TICK_MS)
            .expect("hit");
        assert_eq!(
            mob_health(&mut world).current(),
            before,
            "the block stops all of it"
        );
        let dealt: Vec<DamageDealtMsg> = messages_to(&world.take_messages(), 1)
            .into_iter()
            .filter_map(|message| match message {
                ServerMessage::DamageDealt(dealt) => Some(dealt),
                _ => None,
            })
            .collect();
        assert_eq!(dealt.len(), 1);
        assert!(dealt[0].is_resisted(), "{:?}", dealt[0]);
    }

    #[test]
    fn a_large_mob_guard_shows_254_segments_and_its_first_blocked_hit_lowers_them() {
        // `Evil_Knight_Heavy_Named_DG_GreatCleave_00`: `StaminaBaseMax` 250, 2 per 0 s, x
        // `Dungeon+` 6 = 1,500; retail child 44 is 254 on its card and 250 after its first hit
        // (EXP-Glacial-Tarn interest 35, 535.163 s). A sword light's 36 x 0.4 x 0.75 = 10.8 of
        // 1,500 leaves 1,489.2, 252 of 254 segments.
        const SWORD_BLOCK_DAMAGE: f64 = 36.0;
        const LIGHT_BLOCK_MOD: f64 = 0.4;
        const DUNGEON_PLUS_STAMINA_MOD: f64 = 6.0;
        const AFTER_ONE_LIGHT: u8 = 252;
        let knight = MobGuard::of((250, 250, 2, 0), 1)
            .expect("a guard")
            .in_category(DUNGEON_PLUS_STAMINA_MOD);
        let mut source = crate::combat::test_support::test_source();
        source.weapons[0].1.block_stamina_damage = SWORD_BLOCK_DAMAGE;
        for row in &mut source.attacks {
            if row.damage_id == LIGHT {
                row.block_stamina_mod = LIGHT_BLOCK_MOD;
            }
        }
        let mut world = fight();
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(test_data_of(source)),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        world.mobs.set_guard(mob(), knight);
        tick(&mut world, NOW);
        assert!(world.mobs.blocking(mob()), "the guard is up");
        assert_eq!(
            world.guard_segments(mob()),
            Some(nw_messages::MAX_STAMINA_SEGMENTS),
            "a full guard of 1,500 shows 254"
        );
        world
            .attack(&connection(1), mob(), LIGHT, NOW + TICK_MS)
            .expect("a hit");
        assert_eq!(world.guard_segments(mob()), Some(AFTER_ONE_LIGHT));
    }

    #[test]
    fn an_unblocked_hit_lowers_the_stamina_bar_of_a_mob_whose_grit_is_on() {
        // `Bear_Grizzly_Named_00`: 1,000 stamina of 200 segments, `BlockDamageMitigation` 0
        // (its block stops nothing); a great sword heavy's stagger, 60 x 1.85.
        const BEAR_STAMINA: f32 = 1_000.0;
        const GREAT_SWORD_STAGGER: f64 = 60.0;
        const HEAVY_STAGGER_MOD: f64 = 1.85;
        const FULL_BEAR: u8 = 200;
        /// The entity number of a player of another sim.
        const REMOTE_PLAYER: u64 = 900;
        let bear = MobGuard::of((1_000, 1_000, 0, 0), 0)
            .expect("a stamina")
            .in_vitals_categories(Some("Bear_Grizzly_Named_00,Hostile,Beast,Predator"));
        let mut source = crate::combat::test_support::test_source();
        source.weapons[0].1.stagger_damage = GREAT_SWORD_STAGGER;
        for row in &mut source.attacks {
            if row.damage_id == LIGHT {
                row.stagger_mod = HEAVY_STAGGER_MOD;
            }
        }
        let data = Arc::new(test_data_of(source));
        let stagger = (GREAT_SWORD_STAGGER * HEAVY_STAGGER_MOD) as f32;
        // A player of another sim: its sim sends the hit's stagger with it.
        let remote_hit = Hit {
            target: mob(),
            attacker: REMOTE_PLAYER,
            attacker_sim: slot("sim-b").id,
            amount: 1,
            threat: 1,
            block_stamina_milli: None,
            ranged: false,
            unblockable: false,
            power_level: 0,
            hit_stun: 0,
            stagger_milli: Hit::milli_of(stagger),
            breakout_milli: 0,
        };
        // The world's mobs think with the AI of its combat settings.
        let hit_bar = |ai, remote: bool| {
            let mut combat = committed().combat_settings(Arc::clone(&data), Arc::from([]), ai);
            combat.spawns = vec![test_spawn(MOB_X)].into();
            let mut world = fight_in(
                SimWorld::new(
                    crate::world::tests::settings(
                        crate::world::tests::MANY,
                        crate::world::tests::MAX_PLAYERS,
                    ),
                    crate::login::WorldIds::random(0).expect("ids"),
                    Arc::new(Flat),
                    slot("sim-a"),
                    combat,
                    Arc::default(),
                ),
                MOB_X + 2.0,
            );
            world.mobs.set_guard(mob(), bear);
            tick(&mut world, NOW);
            assert_eq!(world.guard_segments(mob()), Some(FULL_BEAR));
            if remote {
                world
                    .remote_player_hit(&remote_hit, NOW + TICK_MS)
                    .expect("a hit");
            } else {
                world
                    .attack(&connection(1), mob(), LIGHT, NOW + TICK_MS)
                    .expect("a hit");
            }
            world.guard_segments(mob())
        };
        // A beast: its grit takes 0.75 of the share.
        let lost = MobGuard::grit_loss(stagger, 0.0, nw_content::combat::GritBody::Large);
        let after_one = Some(nw_messages::stamina_segments(
            BEAR_STAMINA - lost,
            BEAR_STAMINA,
        ));
        assert_eq!(
            hit_bar(crate::combat::tests::test_stagger_mob_ai(), true),
            after_one,
            "a hit from another sim takes the stagger it carries"
        );
        assert_eq!(
            hit_bar(crate::combat::tests::test_stagger_mob_ai(), false),
            Some(nw_messages::stamina_segments(
                BEAR_STAMINA - lost,
                BEAR_STAMINA
            )),
            "its grit takes the stagger from its stamina"
        );
        assert_eq!(
            hit_bar(crate::combat::tests::test_mob_ai(), false),
            Some(FULL_BEAR),
            "a mob without the stagger keeps it"
        );
    }

    #[test]
    fn light_sword_hits_in_a_row_break_a_raised_mob_guard_and_the_next_hit_lands() {
        // The live "infinite block" (2026-11-12 16:52:21 to 16:52:34): six blocked hits 1.1 s
        // apart, because only every second swing landed. With the damned pistoleer's guard
        // (`StaminaBaseMax` 50, `StaminaBaseTickRate` 2, `StaminaTickDelay` 1) and the sword's
        // rows (`SwordT*` `BlockStaminaDamage` 36, `1H_Sword_Attack1` `BlockStaminaDmgMod` 0.4),
        // every swing of a combo landing breaks it.
        const SWORD_BLOCK_DAMAGE: f64 = 36.0;
        const LIGHT_BLOCK_MOD: f64 = 0.4;
        const PISTOLEER_GUARD: MobGuard = MobGuard {
            stamina_max: 50.0,
            stamina_initial: 50.0,
            row_stamina_max: 50.0,
            row_stamina_initial: 50.0,
            tick_rate: 2.0,
            regen_per_s: 2.0,
            mitigation: 1.0,
            beast: false,
        };
        /// Light swings of a sword combo land about this far apart (live: 0.55 s).
        const SWING_GAP_MS: u64 = 550;
        /// Hits of 10.8 stamina (0.75 of 14.4) against a regen of 1.1 per gap: the sixth
        /// empties 50.
        const HITS_TO_BREAK: usize = 6;
        let mut source = crate::combat::test_support::test_source();
        source.weapons[0].1.block_stamina_damage = SWORD_BLOCK_DAMAGE;
        for row in &mut source.attacks {
            if row.damage_id == LIGHT {
                row.block_stamina_mod = LIGHT_BLOCK_MOD;
            }
        }
        let mut world = fight();
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(test_data_of(source)),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        world.mobs.set_guard(mob(), PISTOLEER_GUARD);
        tick(&mut world, NOW);
        assert!(world.mobs.blocking(mob()), "the guard is up");
        let full = mob_health(&mut world).current();
        let mut at = NOW;
        for hit in 1..=HITS_TO_BREAK {
            at += SWING_GAP_MS;
            tick(&mut world, at);
            world
                .attack(&connection(1), mob(), LIGHT, at)
                .expect("a hit");
            assert_eq!(
                mob_health(&mut world).current(),
                full,
                "blocked hit {hit} takes no health"
            );
            // Each blocked hit lowers the guard the mob's states show (ALC child 44).
            if hit < HITS_TO_BREAK {
                let stamina = world.mobs.guard_stamina(mob()).expect("a guard");
                assert!(
                    stamina > 0.0 && stamina < PISTOLEER_GUARD.stamina_max,
                    "after hit {hit}: {stamina}"
                );
            }
        }
        assert_eq!(
            world.mobs.guard_stamina(mob()),
            Some(0.0),
            "the breaking hit empties it"
        );
        at += SWING_GAP_MS;
        tick(&mut world, at);
        assert!(!world.mobs.blocking(mob()), "the guard broke");
        world
            .attack(&connection(1), mob(), LIGHT, at)
            .expect("a hit");
        assert!(
            mob_health(&mut world).current() < full,
            "the hit after the break lands"
        );
    }

    #[test]
    fn a_held_passive_raises_the_hit_that_fires_it_then_waits_its_cooldown() {
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        const PASSIVE: &str = "Passive_Test_DmgOnLight";
        /// `ActivationCooldown` seconds, and the time after which it fires again.
        const COOLDOWN_S: f64 = 1.0;
        const AFTER_COOLDOWN_MS: u64 = 1_000;
        /// Between two attacks: past the attack interval, inside the cooldown.
        const NEXT_ATTACK_MS: u64 = 500;
        /// The passive's `BaseDamage`: it adds into the sum `M` of the hit formula.
        const BASE_DAMAGE: f64 = 0.5;
        /// 64 x (1 + 0.5) x (1 - 0.35) = 62.4, rounded: the formula rounds once, after the
        /// sum (package 1 combat finding), not the rounded plain hit x 1.5.
        const BOOSTED_HIT: u32 = 62;
        let rows: [nw_content::generated::AbilityData; 1] =
            [serde_json::from_value(serde_json::json!({
                "ability_id": PASSIVE,
                "on_hit": true,
                "base_damage": BASE_DAMAGE,
                "damage_table_row": LIGHT,
                "activation_cooldown": COOLDOWN_S
            }))
            .expect("row")];
        let mut world = fight();
        let mut content = (*world.content).clone();
        // Every value of the first attribute holds the passive.
        content.attribute_bonuses = AttributeBonuses::build([(0, 0, PASSIVE.to_owned())], []);
        content.passive_abilities = PassiveAbilities::build(&rows, []);
        world.content = Arc::new(content);
        let dealt = |world: &mut SimWorld, at_ms: u64| {
            let before = mob_health(world).current();
            world
                .attack(&connection(1), mob(), LIGHT, at_ms)
                .expect("hit");
            before - mob_health(world).current()
        };
        let boosted = dealt(&mut world, NOW);
        let plain = dealt(&mut world, NOW + NEXT_ATTACK_MS);
        assert_eq!(plain, SWORD_HIT, "inside the cooldown: the plain hit");
        assert_eq!(boosted, BOOSTED_HIT, "BaseDamage 0.5 adds half of the base");
        assert_eq!(
            dealt(&mut world, NOW + AFTER_COOLDOWN_MS),
            boosted,
            "the cooldown ran out"
        );
    }

    #[test]
    fn a_hit_above_its_ceiling_is_clamped_and_flagged() {
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        const PASSIVE: &str = "Passive_Test_StackedPastEveryRetailOne";
        /// A passive `BaseDamage` far past every retail modifier sum.
        const BASE_DAMAGE: f64 = 50.0;
        let rows: [nw_content::generated::AbilityData; 1] =
            [serde_json::from_value(serde_json::json!({
                "ability_id": PASSIVE,
                "on_hit": true,
                "base_damage": BASE_DAMAGE,
                "damage_table_row": LIGHT,
            }))
            .expect("row")];
        let mut world = fight();
        let mut content = (*world.content).clone();
        content.attribute_bonuses = AttributeBonuses::build([(0, 0, PASSIVE.to_owned())], []);
        content.passive_abilities = PassiveAbilities::build(&rows, []);
        world.content = Arc::new(content);
        let before = mob_health(&mut world).current();
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        let dealt = before - mob_health(&mut world).current();
        let unclamped = f64::from(SWORD_HIT) * (1.0 + BASE_DAMAGE);
        assert!(
            f64::from(dealt) < unclamped / 2.0,
            "clamped: {dealt} of about {unclamped}"
        );
        let rows = world.take_audit_rows(NOW);
        assert!(
            rows.iter()
                .any(|row| (row.command.as_str(), row.target.as_str())
                    == ("damage", "above_ceiling")),
            "flagged: {rows:?}"
        );
    }

    #[test]
    fn a_plain_hit_is_under_its_ceiling_and_not_flagged() {
        let mut world = fight();
        let before = mob_health(&mut world).current();
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        assert_eq!(before - mob_health(&mut world).current(), SWORD_HIT);
        assert!(world.take_audit_rows(NOW).is_empty());
    }

    #[test]
    fn a_hit_sends_the_attacker_a_2071() {
        let mut world = fight();
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        assert_eq!(
            messages_to(&world.take_messages(), 1),
            vec![ServerMessage::DamageDealt(light_hit_dealt(&world))]
        );
        assert!(world.take_messages().is_empty(), "taken once");
        let entity = world.by_connection[&connection(1)];
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        let status = player.combat.take_change(NOW, NOW).expect("in combat");
        assert_eq!(status.in_combat, Some(true), "the hit starts the combat");
    }

    #[test]
    fn a_hit_on_an_absorbing_mob_sends_the_attacker_a_2071_and_a_1924() {
        /// How long the mob absorbs hits, from `NOW`.
        const ABSORB_MS: u64 = 1_000;
        let mut world = fight();
        let mob = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, None, None, NOW)
            .expect("rows");
        world.mobs.absorb(mob, NOW + ABSORB_MS);
        world.attack(&connection(1), mob, LIGHT, NOW).expect("hit");
        assert_eq!(
            messages_to(&world.take_messages(), 1),
            vec![
                ServerMessage::DamageDealt(DamageDealtMsg::absorbed(1, mob)),
                ServerMessage::CombatEffect(CombatEffectMsg::DisplayImmuneText {
                    header: FacetHeader::of(nw_messages::facet::component::DAMAGE_RECEIVER, mob,),
                    attacker: nw_messages::facet_entity(1),
                }),
            ]
        );
        assert_eq!(
            world.mobs.health(mob),
            Some(MOB_HEALTH),
            "an absorbed hit does no damage"
        );
    }

    /// The shots and reload time of the test blunderbuss (retail `BlunderbussT2`: 2, 1.46 s).
    const BLUNDERBUSS_SHOTS: u8 = 2;
    const BLUNDERBUSS_RELOAD_MS: u64 = 1_460;
    /// The blunderbuss's `MannequinTag`.
    const BLUNDERBUSS_STANCE: &str = "2H_Ranged,Blunderbuss";

    /// [`fight_at`] `x` with player 1 wearing the kit sword, whose stats are a spread-shot weapon,
    /// and a row of the Azoth Shrapnel Blast's damage ([`SHRAPNEL_DAMAGE_ROW`]).
    fn shooter_at(x: f32) -> SimWorld {
        const BLUNDERBUSS: &str = "BlunderbussT2";
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons.push((
            BLUNDERBUSS.to_owned(),
            WeaponRow {
                spread_shot: true,
                max_loaded_ammo: BLUNDERBUSS_SHOTS,
                reload_ms: BLUNDERBUSS_RELOAD_MS,
                stance: stance_key(BLUNDERBUSS_STANCE),
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), BLUNDERBUSS.to_owned()));
        let blast_row = AttackRow {
            damage_id: SHRAPNEL_DAMAGE_ROW.to_owned(),
            ..source.attacks[0].clone()
        };
        source.attacks.push(blast_row);
        let data = test_data_of(source);
        let mut world = fight_at(x);
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(data),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = gear::tests::starter_gear();
        world.tick_hands(NOW, SERVER_TIME);
        world
    }

    /// [`fight_at`] `x` with player 1 holding a blunderbuss in main-hand option 1 (the kit sword
    /// with spread-shot stats) and a melee weapon in option 2 (the kit staff with the test
    /// sword's stats).
    fn gun_and_blade_at(x: f32) -> SimWorld {
        const BLUNDERBUSS: &str = "BlunderbussT2";
        let mut source = crate::combat::test_support::test_source();
        let (blade, sword) = source.weapons[0].clone();
        source.weapons.push((
            BLUNDERBUSS.to_owned(),
            WeaponRow {
                spread_shot: true,
                max_loaded_ammo: BLUNDERBUSS_SHOTS,
                reload_ms: BLUNDERBUSS_RELOAD_MS,
                stance: stance_key(BLUNDERBUSS_STANCE),
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), BLUNDERBUSS.to_owned()));
        source
            .item_stats
            .push((gear::tests::STAFF.to_owned(), blade));
        let data = test_data_of(source);
        let mut world = fight_at(x);
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(data),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        let entity = world.by_connection[&connection(1)];
        let mut gear = gear::tests::starter_gear().expect("gear");
        let kits = gear::tests::kits();
        assert!(gear.add(
            kits.item(gear::tests::STAFF).expect("staff"),
            1,
            ItemReason::GmGive
        ));
        let staff = gear::instance_id(gear::tests::CHARACTER, gear::tests::STAFF);
        assert_eq!(
            gear.equip(
                0,
                slot::MAIN_HAND_OPTION_2,
                1,
                staff,
                gear::tests::none_disabled
            ),
            Ok(gear::tests::STAFF.to_owned())
        );
        world.world.get_mut::<Player>(entity).expect("player").gear = Some(gear);
        world.tick_hands(NOW, SERVER_TIME);
        tick(&mut world, NOW);
        world
    }

    fn drawn(world: &SimWorld) -> Option<u32> {
        let entity = world.by_connection[&connection(1)];
        world.world.get::<Player>(entity)?.gear.as_ref()?.drawn()
    }

    #[test]
    fn a_tap_with_every_weapon_sheathed_draws_the_weapon_and_the_client_is_told() {
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        let gear_change = |world: &mut SimWorld| {
            world
                .world
                .get_mut::<Player>(entity)
                .and_then(|mut player| player.gear.as_mut()?.take_change())
        };
        gear_change(&mut world);
        assert_eq!(drawn(&world), None, "every weapon sheathed at login");
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1));
        let hands = gear_change(&mut world)
            .and_then(|states| states.paperdoll.public)
            .and_then(|public| public.attached);
        assert_eq!(
            hands,
            Some(SlotBits::of([slot::MAIN_HAND_OPTION_1])),
            "the client is told the weapon is in the hand"
        );
    }

    /// Live 2026-12-12: a blunderbuss tap whose shot request came late (a held key, or a shot
    /// refused as too fast) was taken as a swing of the back-bar sword, and the server's hand
    /// took the sword while the client held the blunderbuss. The key of a spread-shot weapon
    /// starts no attack: a late shot fires, no swing lands, and the hand keeps the blunderbuss
    /// with nothing sent to the client.
    #[test]
    fn a_blunderbuss_tap_with_a_late_shot_keeps_the_blunderbuss_in_hand() {
        /// Later than any shot request after its press (live: 0.2 to 0.5 s).
        const LATE_SHOT_MS: u64 = 900;
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        let entity = world.by_connection[&connection(1)];
        let held = |world: &SimWorld| {
            world
                .held_weapon(entity)
                .map(|(weapon, _)| weapon.spread_shot)
        };
        assert_eq!(held(&world), Some(true), "the blunderbuss in hand");
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        assert!(
            world.player_swings_due(NOW + LATE_SHOT_MS).is_empty(),
            "the key swings nothing"
        );
        let results = world.spreadshot(&connection(1), &shot(2), NOW + LATE_SHOT_MS);
        assert!(
            matches!(results.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
            "the late shot fires: {results:?}"
        );
        assert_eq!(held(&world), Some(true), "the hand keeps the blunderbuss");
        assert_ne!(drawn(&world), Some(slot::MAIN_HAND_OPTION_2));
    }

    /// The attack key of a spread-shot weapon reads its melee option's stance
    /// ([`SimWorld::attack_input`]): the blunderbuss's aimed shot (`Firearm_AimShoot_SubState`,
    /// [`Stance::aimed`]) starts no attack of the key, and an aimed tap with its shot request is
    /// the shot alone, with the blunderbuss kept in the hand (retail: the aimed shot is the
    /// spread shot request, answered with config 233 or 234 while the aim key is held).
    #[test]
    fn an_aimed_blunderbuss_tap_with_its_shot_is_the_shot_alone() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        let aims = world
            .combat
            .data
            .stance(stance_key(BLUNDERBUSS_STANCE))
            .is_some_and(|stance| stance.aimed.is_some());
        assert!(aims, "the blunderbuss's stance has its aimed shot");
        world.attack_input(
            &connection(1),
            &aimed_message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        world.spreadshot(&connection(1), &shot(2), NOW + u64::from(INPUT_RECORD_MS));
        assert!(world.player_swings_due(NOW + LONG_AFTER_MS).is_empty());
        assert_ne!(drawn(&world), Some(slot::MAIN_HAND_OPTION_2));
    }

    #[test]
    fn an_attack_with_a_shot_is_the_shot() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        world.spreadshot(&connection(1), &shot(2), NOW + INPUT_RECORD_MS as u64);
        assert!(world.player_swings_due(NOW + LONG_AFTER_MS).is_empty());
        assert_ne!(drawn(&world), Some(slot::MAIN_HAND_OPTION_2));
    }

    #[test]
    fn a_shot_before_the_attack_input_is_the_shot_and_nothing_switches() {
        /// The release comes in a later input than the shot (live 2026-09-18: 0.2 to 0.5 s).
        const RELEASE_AFTER_MS: u64 = 300;
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        let entity = world.by_connection[&connection(1)];
        let gear_change = |world: &mut SimWorld| {
            world
                .world
                .get_mut::<Player>(entity)
                .and_then(|mut player| player.gear.as_mut()?.take_change())
        };
        gear_change(&mut world);
        // The client sends the shot at the press; the release comes in a later input.
        world.spreadshot(&connection(1), &shot(2), NOW);
        let released_ms = NOW + RELEASE_AFTER_MS;
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            released_ms,
        );
        assert!(
            world
                .player_swings_due(released_ms + LONG_AFTER_MS)
                .is_empty()
        );
        assert_ne!(drawn(&world), Some(slot::MAIN_HAND_OPTION_2));
        // The shot's ammo change goes out; a later press with no shot changes nothing.
        gear_change(&mut world);
        world.attack_input(
            &connection(1),
            &message(
                TAP_LIGHT_RECORD + records_in(LONG_AFTER_MS),
                &[Key::Press, Key::Release],
            ),
            released_ms + LONG_AFTER_MS,
        );
        world.player_swings_due(released_ms + 2 * LONG_AFTER_MS);
        assert_ne!(
            drawn(&world),
            Some(slot::MAIN_HAND_OPTION_2),
            "no swing takes the blade"
        );
        assert_eq!(
            gear_change(&mut world),
            None,
            "the client is not told to switch"
        );
    }

    #[test]
    fn an_attack_with_the_gun_empty_reloads_and_swaps_nothing() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        for (frame, shot_at) in [(0, NOW), (SHOT_RECORDS, NOW + SHOT_GAP_MS)] {
            world.spreadshot(&connection(1), &shot_at_frame(2, frame), shot_at);
        }
        let empty_at = NOW + 2 * SHOT_GAP_MS;
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            empty_at,
        );
        assert!(
            world.player_swings_due(empty_at + LONG_AFTER_MS).is_empty(),
            "no swing"
        );
        assert_ne!(
            drawn(&world),
            Some(slot::MAIN_HAND_OPTION_2),
            "the blunderbuss stays in hand"
        );
    }

    /// The hand follows the client's own weapon keys only: a shot request while the blade is in
    /// the hand is refused and takes nothing in hand.
    #[test]
    fn a_shot_with_the_blade_in_hand_is_refused_and_the_blade_stays() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        let entity = world.by_connection[&connection(1)];
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let gear = player.gear.as_mut().expect("gear");
            assert!(gear.draw(1, NOW, 0), "the weapon key of option 2");
        }
        world.tick_hands(NOW + LONG_AFTER_MS, SERVER_TIME);
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_2), "the blade");
        let results = world.spreadshot(&connection(1), &shot(2), NOW + LONG_AFTER_MS);
        assert!(
            matches!(results.as_slice(), [Err(AttackRefusal::NotWeaponAttack)]),
            "{results:?}"
        );
        assert_eq!(
            drawn(&world),
            Some(slot::MAIN_HAND_OPTION_2),
            "the blade stays"
        );
    }

    /// [`fight_at`] `x` with player 1 holding a weapon of the stance `tags` (the kit sword with
    /// that stance and the item class of the player weapon of that stance,
    /// [`crate::combat::test_support::Weapon::of_stance`]), with no player sequence table.
    fn caster_at(x: f32, tags: &str) -> SimWorld {
        caster_with(
            x,
            tags,
            nw_content::player_sequences::PlayerSequences::default(),
        )
    }

    /// [`caster_at`] with the player sequence table `sequences`.
    fn caster_with(
        x: f32,
        tags: &str,
        sequences: nw_content::player_sequences::PlayerSequences,
    ) -> SimWorld {
        const CASTER: &str = "CasterT2";
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons.push((
            CASTER.to_owned(),
            WeaponRow {
                stance: stance_key(tags),
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), CASTER.to_owned()));
        let weapon =
            crate::combat::test_support::Weapon::of_stance(tags).expect("a player weapon's stance");
        source
            .item_classes
            .push((gear::tests::SWORD.to_owned(), weapon.item_class.to_owned()));
        let data = crate::combat::test_support::with_runner_tables(
            test_data_of(source).with_player_sequences(sequences),
        );
        let mut world = fight_at(x);
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(data),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = gear::tests::starter_gear();
        tick(&mut world, NOW);
        world
    }

    #[test]
    fn ranged_attacks_fly_to_a_mob_far_away() {
        /// Out of every melee reach, inside every projectile's flight.
        const AWAY_M: f32 = 15.0;
        /// A stance whose key fires the shot its action lists fire ([`KeyFire::SeenShots`]).
        const BOW: &str = "Bow,LongBow";
        let shooter = |tags: &str| {
            caster_with(
                MOB_X + AWAY_M,
                tags,
                crate::combat::test_support::test_player_sequences(),
            )
        };
        // The retail stances whose light attack is a projectile. A magic weapon's shot is the
        // one its script runner fires or casts ([`KeyFire::casts_only`];
        // [`a_tapped_magic_weapon_key_casts_its_light_once`]).
        for tags in [BOW, "2H_Ranged,Rifle"] {
            let mut world = shooter(tags);
            let attack = world
                .combat
                .data
                .stance(stance_key(tags))
                .and_then(|stance| stance.attack(AttackKind::Light))
                .cloned()
                .expect("a light attack");
            let AttackHit::Projectile {
                fire_ms, flight, ..
            } = attack.hit
            else {
                panic!("{tags}: a projectile");
            };
            key_input(
                &mut world,
                &connection(1),
                &message(1, &[Key::Press, Key::Release]),
                NOW,
            );
            let fired = NOW + fire_ms.max(window_start(&attack));
            assert!(
                world.player_swings_due(fired).is_empty(),
                "{tags}: the projectile is on its way"
            );
            // The shot flies to the mob's middle on its line.
            let flight_s = flight.time_to(AWAY_M).expect("in flight");
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a flight of a few hundred ms"
            )]
            let flight_ms = (flight_s * 1_000.0) as u64;
            assert!(
                world.player_swings_due(fired + flight_ms / 2).is_empty(),
                "{tags}: still flying"
            );
            let landed = world.player_swings_due(fired + flight_ms + 1);
            assert!(
                matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()),
                "{tags}: {landed:?}"
            );
        }
        let mut world = shooter(BOW);
        let mut away = message(1, &[Key::Press, Key::Release]);
        for record in &mut away {
            record.bit_6 = Some([FACING_EAST, 0.0]);
        }
        key_input(&mut world, &connection(1), &away, NOW + LONG_AFTER_MS);
        assert_eq!(
            world.player_swings_due(NOW + 2 * LONG_AFTER_MS),
            vec![Ok(AttackOutcome::Missed)],
            "a shot away from the mob meets nothing"
        );
    }

    #[test]
    fn a_gun_fires_its_aimed_shot_while_aiming_and_waits_for_its_load() {
        /// The musket's stance and its aimed shot's row (`player_2h_ranged.adb`).
        const MUSKET: &str = "2H_Ranged,Rifle";
        const MUSKET_STATS: &str = "MusketT2";
        const AIMED_ROW: &str = "MusketAttack1";
        /// The aimed row hits twice as hard as the hip fire's in this test.
        const AIMED_COEFFICIENT: f64 = 2.0;
        /// One load, loaded again 1 s after the shot (`MaxLoadedAmmo`, `AutoReloadAmmoSeconds`).
        const LOADS: u8 = 1;
        const RELOAD_MS: u64 = 1_000;
        const AWAY_M: f32 = 15.0;
        let mut stances: Vec<Stance> =
            serde_json::from_str(crate::combat::test_support::TEST_PLAYER_ATTACKS)
                .expect("player attack table");
        let musket = stances
            .iter_mut()
            .find(|stance| stance.tags == MUSKET)
            .expect("the musket's stance");
        let hip = musket.light.clone().expect("the hip fire");
        musket.aimed = Some(BasicAttack {
            damage_row: AIMED_ROW.to_owned(),
            ..hip.clone()
        });
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons.push((
            MUSKET_STATS.to_owned(),
            WeaponRow {
                stance: stance_key(MUSKET),
                max_loaded_ammo: LOADS,
                reload_ms: RELOAD_MS,
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), MUSKET_STATS.to_owned()));
        let hip_row = source
            .attacks
            .iter()
            .find(|row| row.damage_id == hip.damage_row)
            .cloned()
            .expect("the hip fire's row");
        source.attacks.push(AttackRow {
            damage_id: AIMED_ROW.to_owned(),
            coefficient: AIMED_COEFFICIENT,
            ..hip_row
        });
        let data = crate::combat::test_support::with_runner_tables(
            CombatData::build(source, &CombatRows::default())
                .expect("data")
                .with_player_attacks(nw_content::player_attacks::PlayerAttacks::of_stances(
                    stances,
                )),
        );
        let mut world = fight_at(MOB_X + AWAY_M);
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(data),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = gear::tests::starter_gear();
        tick(&mut world, NOW);
        let amount = |landed: Vec<Result<AttackOutcome, AttackRefusal>>| match landed.as_slice() {
            [Ok(AttackOutcome::Hit { amount, .. })] => *amount,
            other => panic!("one hit: {other:?}"),
        };
        /// Long enough for the musket bolt to reach a mob 15 m away.
        const PROJECTILE_FLIGHT_MS: u64 = 1_000;
        // The aim is held from the record before the press.
        let aimed = aimed_message(0, &[Key::Hold, Key::Press, Key::Release]);
        let shot = |world: &mut SimWorld, fired_ms: u64| {
            let _ = world.player_swings_due(fired_ms);
            amount(world.player_swings_due(fired_ms + PROJECTILE_FLIGHT_MS))
        };
        world.attack_input(&connection(1), &aimed, NOW);
        // Retail: an aim start came with the block flag in 380 of 20,372 cases.
        assert!(
            !world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .blocking(),
            "the gun's aim is no block"
        );
        let aimed_hit = shot(&mut world, NOW + LONG_AFTER_MS);
        // The keys count an attack's time in records, one record a frame: a press 60 s later
        // comes 1,800 records later ([`next_charge`]).
        world.attack_input(
            &connection(1),
            &message(records_in(LONG_AFTER_MS), &[Key::Press, Key::Release]),
            NOW + LONG_AFTER_MS,
        );
        assert!(
            world.player_swings_due(NOW + 2 * LONG_AFTER_MS).is_empty(),
            "no load: the client reloads"
        );
        let loaded_ms = NOW + 2 * LONG_AFTER_MS;
        world.tick_hands(loaded_ms, loaded_ms);
        world.attack_input(
            &connection(1),
            &message(records_in(2 * LONG_AFTER_MS), &[Key::Press, Key::Release]),
            loaded_ms,
        );
        let hip_hit = shot(&mut world, loaded_ms + LONG_AFTER_MS);
        assert!(
            aimed_hit > hip_hit,
            "the aimed row hits harder: {aimed_hit} against {hip_hit}"
        );
    }

    /// When `attack` lands at the earliest, after it starts.
    fn window_start(attack: &BasicAttack) -> u64 {
        match attack.hit {
            AttackHit::Melee { window_ms, .. } => window_ms[0],
            AttackHit::Projectile { fire_ms, .. } | AttackHit::HitScan { fire_ms, .. } => fire_ms,
        }
    }

    /// A shot of `pellets` pellets on [`mob`], whose last pellet missed.
    fn shot(pellets: usize) -> SpreadshotRequestMsg {
        const HIT: [u8; 2] = [0x00, 0x10];
        const MISS: [u8; 2] = [0xff, 0xfe];
        let mut pellets = vec![HIT; pellets];
        if let Some(last) = pellets.last_mut() {
            *last = MISS;
        }
        SpreadshotRequestMsg {
            header: FacetHeader::of(0, 1),
            frame: 0,
            flag: 1,
            seed: 0,
            origin: [MOB_X + 2.0, 0.0, 0.0],
            direction: [0; 6],
            pellets,
            hits: vec![SpreadHit {
                raw_id: [0; RAW_ID_LEN],
                facet_entity: nw_messages::facet_entity(mob()),
                extra: 0,
            }],
            times: vec![0],
        }
    }

    /// The input records between two hip-fire shots: the blunderbuss hip fire's `CanTransition`
    /// marker at 0.76666665 s (`player_blunderbuss.adb`), the shortest retail gap (23 records on
    /// 5 of 56 gaps, 2026-09-18).
    const SHOT_RECORDS: u16 = 23;
    /// [`SHOT_RECORDS`] in ms.
    const SHOT_GAP_MS: u64 = SHOT_RECORDS as u64 * INPUT_RECORD_MS as u64;

    /// [`shot`] in the client's input record `frame`.
    fn shot_at_frame(pellets: usize, frame: u16) -> SpreadshotRequestMsg {
        SpreadshotRequestMsg {
            frame,
            ..shot(pellets)
        }
    }

    /// The input record of the first of the two primary shots of the gap tests.
    const FIRST_SHOT_FRAME: u16 = 100;

    /// Player 1 of `world` fires a primary shot in input record [`FIRST_SHOT_FRAME`] (it hits),
    /// `between` happens, and the player fires one more `records` records later: that shot's
    /// outcome.
    fn second_primary_shot(
        mut world: SimWorld,
        records: u16,
        between: impl FnOnce(&mut SimWorld),
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let first = world.spreadshot(
            &connection(1),
            &shot_at_frame(ONE_HIT_PELLETS, FIRST_SHOT_FRAME),
            NOW,
        );
        assert!(first.iter().all(Result::is_ok), "{first:?}");
        between(&mut world);
        world.spreadshot(
            &connection(1),
            &shot_at_frame(ONE_HIT_PELLETS, FIRST_SHOT_FRAME + records),
            NOW,
        )
    }

    /// [`shooter_at`] [`NEAR_MOB_X`] whose client's frames are `frame_s` long: the script runner
    /// read one still record of that frame time ([`SimWorld::move_from_input`]).
    fn shooter_with_frames(frame_s: f32) -> SimWorld {
        /// The counter of the still record.
        const STILL_RECORD: u16 = 1;
        let mut world = shooter_at(NEAR_MOB_X);
        let mut record = still_record(&world, STILL_RECORD);
        record.bit_5 = Some(frame_s);
        let _ = world.move_from_input(&connection(1), &[record], NOW);
        world
    }

    #[test]
    fn the_shot_gap_is_the_hip_fire_can_transition_marker_in_records() {
        /// The hip fire's 767 ms in whole 50 ms frames.
        const THROTTLED_SHOT_RECORDS: u64 = 15;
        /// The runner's frame time before it read a record.
        const NO_FRAME_S: f32 = 0.0;
        let stance = crate::combat::test_support::test_player_attacks()
            .stance(stance_key(BLUNDERBUSS_STANCE))
            .cloned()
            .expect("blunderbuss stance");
        let hip_fire = stance.attack(AttackKind::Light).expect("hip fire");
        assert_eq!(hip_fire.can_transition_ms, Some(767));
        assert_eq!(
            shot_records(hip_fire, INPUT_FRAME_S),
            u64::from(SHOT_RECORDS)
        );
        assert_eq!(
            shot_records(hip_fire, MAX_INPUT_FRAME_S),
            THROTTLED_SHOT_RECORDS
        );
        assert_eq!(
            shot_records(hip_fire, NO_FRAME_S),
            u64::from(SHOT_RECORDS),
            "a 30 Hz record"
        );
    }

    #[test]
    fn the_shot_gap_counts_the_client_records_not_the_arrival() {
        let mut world = shooter_at(MOB_X + 2.0);
        let first = world.spreadshot(&connection(1), &shot_at_frame(2, 100), NOW);
        assert!(first.iter().all(Result::is_ok), "{first:?}");
        // Both arrive in one tick: the network held the first back.
        let second = world.spreadshot(&connection(1), &shot_at_frame(2, 100 + SHOT_RECORDS), NOW);
        assert!(
            matches!(second.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
            "{second:?}"
        );
        // The counter wraps.
        let mut world = shooter_at(MOB_X + 2.0);
        world.spreadshot(&connection(1), &shot_at_frame(2, u16::MAX), NOW);
        assert_eq!(
            world
                .spreadshot(
                    &connection(1),
                    &shot_at_frame(2, SHOT_RECORDS - 2),
                    NOW + SHOT_GAP_MS
                )
                .as_slice(),
            [Err(AttackRefusal::TooFast)]
        );
    }

    #[test]
    fn each_pellet_that_hit_is_one_hit_after_the_answer() {
        const SIX: usize = 6;
        const EIGHT: usize = 8;
        let mut world = shooter_at(MOB_X + 2.0);
        let request = shot(SIX);
        let results = world.spreadshot(&connection(1), &request, NOW);
        assert_eq!(results.len(), SIX - 1, "the missed pellet does nothing");
        assert!(results.iter().all(|result| matches!(
            result,
            Ok(AttackOutcome::Hit { target, .. }) if *target == mob()
        )));
        let messages = messages_to(&world.take_messages(), 1);
        // The blunderbuss stance's light attack row (`Blunderbuss_Primary_Attack`).
        let expected = SpreadshotProcessedMsg {
            request,
            damage: lowercase_crc32("Blunderbuss_Primary_Attack"),
            config: HIP_SPREAD,
        };
        let ServerMessage::SpreadshotProcessed(answer) = &messages[0] else {
            panic!("the answer comes first: {:?}", messages[0]);
        };
        // The answer does not carry the frame, origin and times, so compare its bytes.
        assert_eq!(answer.encode(), expected.encode());
        // 64 x 1.0: the held weapon's gear score against armor rating 0 lets all of it through.
        const PELLET_HIT: u32 = 64;
        const ALL_THROUGH: f32 = 1.0;
        let pellet =
            DamageDealtMsg::pellet(1, mob(), amount(PELLET_HIT), ALL_THROUGH, false, false);
        assert_eq!(
            messages[1..],
            vec![ServerMessage::DamageDealt(pellet); SIX - 1]
        );
        assert_eq!(
            world
                .spreadshot(
                    &connection(1),
                    &shot_at_frame(EIGHT, SHOT_RECORDS - 1),
                    NOW + SHOT_GAP_MS
                )
                .as_slice(),
            [Err(AttackRefusal::TooFast)]
        );
        world.spreadshot(
            &connection(1),
            &shot_at_frame(EIGHT, SHOT_RECORDS),
            NOW + SHOT_GAP_MS,
        );
        assert!(matches!(
            &messages_to(&world.take_messages(), 1)[0],
            ServerMessage::SpreadshotProcessed(answer) if answer.config == HIP_NINE_SPREAD
        ));
    }

    /// The Mannequin tag of an aimed shot: the aim key's `Firearm_ReadyWeapon` sets it as it
    /// starts and clears it as it stops (`playeractions_firearms.actionlist`, Observed); the
    /// compiled blunderbuss shot conditions read it as tag 3.
    const AIM_DOWN_SIGHTS_TAG: &str = "AimDownSights";
    /// The radb shots (flat indexes in `rangedattackdatabase.radb`, build 25810808) of the
    /// blunderbuss's primary shot clips ([`PrimaryShotFacts`]).
    /// `BlunderbussPrimaryFire_Spread`: the hip shot (disc radius 0.53 m at 10 m).
    const HIP_SPREAD: u64 = 230;
    /// `BlunderbussPrimaryFire_Spread9`: the hip shot with the Nine effect (0.53 m).
    const HIP_NINE_SPREAD: u64 = 231;
    /// `BlunderbussPrimaryFire_Spread_TargetLock`: the hip shot with the target lock (0.83 m).
    const HIP_LOCK_SPREAD: u64 = 239;
    /// `BlunderbussPrimaryFire_Spread9_TargetLock`: with the Nine effect and the target lock
    /// (0.83 m).
    const HIP_NINE_LOCK_SPREAD: u64 = 232;
    /// `BlunderbussPrimaryFire_SpreadADS`: the aimed shot (0.25 m).
    const SIGHTS_SPREAD: u64 = 233;
    /// `BlunderbussPrimaryFire_SpreadADS9`: the aimed shot with the Nine effect (0.25 m).
    const SIGHTS_NINE_SPREAD: u64 = 234;
    /// `BlunderbussPrimaryFire_SpreadADS_TargetLock`: the aimed shot with the target lock (0.53 m).
    const SIGHTS_LOCK_SPREAD: u64 = 236;
    /// `BlunderbussPrimaryFire_SpreadADS9_TargetLock`: with the Nine effect and the target lock
    /// (0.53 m).
    const SIGHTS_NINE_LOCK_SPREAD: u64 = 235;
    /// The Azoth Shrapnel Blast's first upgrade.
    const SHRAPNEL_FIRST_UPGRADE: &str = "Blunderbuss_AzothShrapnelBlast_Mod1";
    /// The blast's second upgrade: the weapon's ability table gives it only after the first
    /// (`BlunderbussAbilityTable`, Observed).
    const SHRAPNEL_SECOND_UPGRADE: &str = "Blunderbuss_AzothShrapnelBlast_Mod2";
    /// `BlunderbussASB_Spreadshot`: the blast with no upgrade (5 custom shots, 12 m).
    const BLAST_SPREAD: u64 = 224;
    /// `BlunderbussASB_Spreadshot_mod1`: the blast with its first upgrade (5 custom shots, 16 m).
    const BLAST_FIRST_UPGRADE_SPREAD: u64 = 225;
    /// `BlunderbussASB_Spreadshot_mod2v2`: the blast with its second upgrade (9 custom shots,
    /// 16 m).
    const BLAST_SECOND_UPGRADE_SPREAD: u64 = 226;

    /// The primary shot clips of `player_blunderbuss.adb` (`Firearm_Shoot_HipFire` and
    /// `Firearm_Shoot_Primary_UpperBody`): each clip's condition and the radb shot it fires.
    const SHOT_CLIPS: [(&str, u64); 8] = [
        ("Blunderbuss_Basic_Hipfire", HIP_SPREAD),
        ("Blunderbuss_Unload_Hipfire", HIP_NINE_SPREAD),
        ("Blunderbuss_TargetLock_Hipfire", HIP_LOCK_SPREAD),
        (
            "Blunderbuss_Unload_TargetLock_Hipfire",
            HIP_NINE_LOCK_SPREAD,
        ),
        ("Blunderbuss_Basic_ADS", SIGHTS_SPREAD),
        ("Blunderbuss_Unload_ADS", SIGHTS_NINE_SPREAD),
        ("Blunderbuss_TargetLock_ADS", SIGHTS_LOCK_SPREAD),
        ("Blunderbuss_Unload_TargetLock_ADS", SIGHTS_NINE_LOCK_SPREAD),
    ];

    /// In each of the eight states of the Nine effect, the aim tag and the target lock, the
    /// table's case that the shot's facts pick fires the shot of the one clip whose compiled
    /// condition holds ([`PrimaryShotFacts::fired`]).
    #[test]
    fn the_answer_names_the_shot_of_the_one_clip_whose_compiled_condition_holds() {
        let attacks = crate::combat::test_support::test_player_attacks();
        let stance = attacks
            .stance(stance_key(BLUNDERBUSS_STANCE))
            .expect("the blunderbuss stance");
        let aim = [AIM_DOWN_SIGHTS_TAG.to_owned()];
        for nine in [false, true] {
            for sights in [false, true] {
                for lock in [false, true] {
                    let facts = PrimaryShotFacts {
                        tags: if sights { &aim[..] } else { &[] },
                        nine,
                        lock,
                    };
                    let compiled: Vec<u64> = SHOT_CLIPS
                        .iter()
                        .filter(|(condition, _)| {
                            nw_formats::mannequin::shared_condition(&[], condition)
                                .expect("a compiled shot condition")
                                .holds_in(&facts)
                        })
                        .map(|(_, shot)| *shot)
                        .collect();
                    let fired = facts.fired(stance).and_then(|shot| shot.ranged_attack);
                    assert_eq!(
                        compiled,
                        [fired.expect("a fired shot")],
                        "nine {nine}, sights {sights}, lock {lock}"
                    );
                }
            }
        }
    }

    /// A keyboard record with no attack whose record flags hold `flags` too.
    fn record_with_flags(flags: u64) -> InputRecord {
        let record = key_record(ClientKey::Attack, Key::Hold);
        InputRecord {
            bit_0: Some(record.bit_0.unwrap_or_default() | flags),
            ..record
        }
    }

    /// The config and the damage of the answer to a spread shot of `pellets` pellets of player 1
    /// of `world`.
    fn spread_answer(world: &mut SimWorld, pellets: usize) -> (u64, u32) {
        world.take_messages();
        world.spreadshot(&connection(1), &shot(pellets), NOW);
        match &messages_to(&world.take_messages(), 1)[0] {
            ServerMessage::SpreadshotProcessed(answer) => (answer.config, answer.damage),
            other => panic!("the answer comes first: {other:?}"),
        }
    }

    /// The config of the answer to a hip shot of `pellets` pellets after an input whose newest
    /// record holds the record flags `flags` too.
    fn hip_shot_config(flags: u64, pellets: usize) -> u64 {
        let mut world = shooter_at(NEAR_MOB_X);
        world.attack_input(&connection(1), &[record_with_flags(flags)], NOW);
        spread_answer(&mut world, pellets).0
    }

    /// `FUN_1448969f0`: the camera lock with the lock target flag and without the lock component
    /// flag is the target lock, and a hip shot with it fires `Blunderbuss_TargetLock_Hipfire`'s
    /// clip (radb 239, disc radius 0.83 m; with the Nine effect 232), as retail answered other
    /// players' locked shots.
    #[test]
    fn a_hip_shot_with_the_target_lock_takes_the_target_lock_spread() {
        const SIX: usize = 6;
        assert_eq!(hip_shot_config(TARGET_LOCK_FLAGS, SIX), HIP_LOCK_SPREAD);
        assert_eq!(
            hip_shot_config(TARGET_LOCK_FLAGS, EIGHT_PELLETS),
            HIP_NINE_LOCK_SPREAD
        );
        assert_eq!(hip_shot_config(0, SIX), HIP_SPREAD, "no lock");
        assert_eq!(
            hip_shot_config(0, EIGHT_PELLETS),
            HIP_NINE_SPREAD,
            "no lock, the Nine effect"
        );
        assert_eq!(
            hip_shot_config(TARGET_LOCK_FLAGS | LOCK_COMPONENT_FLAG, SIX),
            HIP_SPREAD,
            "the lock component flag takes the target lock away"
        );
    }

    /// Where the test shooters stand: 2 m east of the mob.
    const NEAR_MOB_X: f32 = MOB_X + 2.0;
    /// The pellets of a test primary shot whose one hit leaves the mob most of its health: two,
    /// the last of which missed ([`shot`]).
    const ONE_HIT_PELLETS: usize = 2;
    /// The pellets of a blast with no upgrade or with the first (radb 224 and 225: 5 custom
    /// shots).
    const BLAST_PELLETS: usize = 5;
    /// The pellets of a blast with the second upgrade (radb 226: 9 custom shots).
    const DISCORD_PELLETS: usize = 9;
    /// The strike number of the test blasts.
    const BLAST_STRIKE: u64 = 1;

    /// The hits of the fragment rows of action `action` in the installed player script tables
    /// of `world`, in table order.
    fn fragment_hits<'a>(
        world: &'a SimWorld,
        action: &'a str,
    ) -> impl Iterator<Item = &'a BasicAttack> {
        world
            .cage_runner
            .cage()
            .lists
            .iter()
            .flat_map(|list| &list.list.fragments)
            .filter_map(move |row| row.hit.as_ref().filter(|hit| hit.action == action))
    }

    /// The hit of the first fragment row of action `action` ([`fragment_hits`]).
    fn fragment_hit(world: &SimWorld, action: &str) -> BasicAttack {
        fragment_hits(world, action)
            .next()
            .cloned()
            .expect("the fragment's hit")
    }

    /// Starts the Azoth Shrapnel Blast strike of player 1 of `world` at [`NOW`] as the ability
    /// tick does ([`SimWorld::start_ability_strike`]), with the hit of the blast's fragment
    /// ([`fragment_hit`]) of the case the script runner picks: the first whose upgrade test the
    /// player's own facts hold ([`SimWorld::with_holder_world`]).
    fn start_blast(world: &mut SimWorld) {
        let mut blast = fragment_hit(world, SHRAPNEL_BLAST_ACTION);
        assert_eq!(blast.damage_row, SHRAPNEL_DAMAGE_ROW, "the clips' row");
        let entity = world.by_connection[&connection(1)];
        let picked = world.with_holder_world(entity, |holder| {
            blast.pick_case(|condition| condition.holds_in(holder))
        });
        assert_eq!(picked, Some(true), "a case of the blast holds");
        world.start_ability_strike(entity, (BLAST_STRIKE, blast, 0.0), NOW, NOW);
    }

    /// [`shooter_at`] `x` whose player holds the ability points `upgrades` (abilities at 0
    /// attribute points) and whose blast strike started ([`start_blast`]).
    fn blasting_at(x: f32, upgrades: &[&str]) -> SimWorld {
        use nw_content::attribute_bonuses::AttributeBonuses;
        let mut world = shooter_at(x);
        let mut content = (*world.content).clone();
        content.attribute_bonuses = AttributeBonuses::build(
            upgrades.iter().map(|upgrade| (0, 0, (*upgrade).to_owned())),
            [],
        );
        world.content = Arc::new(content);
        start_blast(&mut world);
        world
    }

    /// The config and the damage of the answer to a blast of `pellets` pellets by a player that
    /// holds `upgrades`.
    fn blast_answer(upgrades: &[&str], pellets: usize) -> (u64, u32) {
        spread_answer(&mut blasting_at(NEAR_MOB_X, upgrades), pellets)
    }

    /// An Azoth Shrapnel Blast's answer names the radb shot of the blast clip whose upgrade test
    /// holds (`NoMods` 224, `ASB_Mod1` 225, `Discord` 226) and the clips' damage row, whatever
    /// its pellets. Retail: the blasts of 9 pellets answered 226 and of 5 pellets 224, each with
    /// `Blunderbuss_Azoth_Shrapnel`. Before: the server answered 230 and the primary shot's row.
    #[test]
    fn a_blast_answers_the_shot_of_its_upgrade_clip_and_the_shrapnel_row() {
        let shrapnel = lowercase_crc32(SHRAPNEL_DAMAGE_ROW);
        assert_eq!(blast_answer(&[], BLAST_PELLETS), (BLAST_SPREAD, shrapnel));
        assert_eq!(
            blast_answer(&[SHRAPNEL_FIRST_UPGRADE], BLAST_PELLETS),
            (BLAST_FIRST_UPGRADE_SPREAD, shrapnel)
        );
        assert_eq!(
            blast_answer(
                &[SHRAPNEL_FIRST_UPGRADE, SHRAPNEL_SECOND_UPGRADE],
                DISCORD_PELLETS
            ),
            (BLAST_SECOND_UPGRADE_SPREAD, shrapnel)
        );
    }

    /// A blast's pellets reach as far as its radb shot (`m_maxRange`): 12 m with no upgrade, 16 m
    /// with the first; the primary shot's 14 m does not hold them.
    #[test]
    fn a_blast_s_pellets_reach_as_far_as_its_radb_shot() {
        /// Past the plain blast's 12 m and the primary shot's 14 m, short of the upgraded 16 m.
        const AWAY_M: f32 = 15.0;
        let pellets = |upgrades: &[&str]| {
            blasting_at(MOB_X + AWAY_M, upgrades).spreadshot(
                &connection(1),
                &shot(BLAST_PELLETS),
                NOW,
            )
        };
        let plain = pellets(&[]);
        assert_eq!(plain.len(), BLAST_PELLETS - 1, "{plain:?}");
        assert!(
            plain
                .iter()
                .all(|pellet| *pellet == Err(AttackRefusal::OutOfReach)),
            "{plain:?}"
        );
        let upgraded = pellets(&[SHRAPNEL_FIRST_UPGRADE]);
        assert_eq!(upgraded.len(), BLAST_PELLETS - 1, "{upgraded:?}");
        assert!(
            upgraded
                .iter()
                .all(|pellet| matches!(pellet, Ok(AttackOutcome::Hit { .. }))),
            "{upgraded:?}"
        );
    }

    /// The installed table keeps the blast fragment's three upgrade clips as cases in file
    /// order, each with its own shot (`player_blunderbuss.adb`): `NoMods` 12 m, `ASB_Mod1` and
    /// `Discord` 16 m, radb 224, 225 and 226 (`BlunderbussASB_Spreadshot`, `_mod1` and
    /// `_mod2v2`). Before, it had the `NoMods` shot only, and no case named its radb shot.
    #[test]
    fn the_blast_s_fragment_has_a_case_per_upgrade_clip() {
        const PLAIN_M: f32 = 12.0;
        const UPGRADED_M: f32 = 16.0;
        let world = shooter_at(NEAR_MOB_X);
        let shots: Vec<(Option<f32>, Option<u64>)> = fragment_hit(&world, SHRAPNEL_BLAST_ACTION)
            .hit_cases
            .iter()
            .map(|case| {
                let range_m = match case.hit {
                    AttackHit::Projectile { range_m, .. } => Some(range_m),
                    AttackHit::Melee { .. } | AttackHit::HitScan { .. } => None,
                };
                (range_m, case.ranged_attack)
            })
            .collect();
        assert_eq!(
            shots,
            [
                (Some(PLAIN_M), Some(BLAST_SPREAD)),
                (Some(UPGRADED_M), Some(BLAST_FIRST_UPGRADE_SPREAD)),
                (Some(UPGRADED_M), Some(BLAST_SECOND_UPGRADE_SPREAD)),
            ]
        );
    }

    /// [`shooter_at`] `x` whose blunderbuss stance's hip fire `edit` changed.
    fn shooter_with_hip_fire(x: f32, edit: impl FnOnce(&mut BasicAttack)) -> SimWorld {
        let mut world = shooter_at(x);
        let mut stances: Vec<Stance> =
            serde_json::from_str(crate::combat::test_support::TEST_PLAYER_ATTACKS)
                .expect("player attack table");
        let blunderbuss = stances
            .iter_mut()
            .find(|stance| stance.tags == BLUNDERBUSS_STANCE)
            .expect("the blunderbuss stance");
        edit(blunderbuss.light.as_mut().expect("the hip fire"));
        let data = (*world.combat.data).clone().with_player_attacks(
            nw_content::player_attacks::PlayerAttacks::of_stances(stances),
        );
        replace_combat_data(&mut world, Arc::new(data));
        world
    }

    /// A primary shot's answer names the radb shot of the clip that the shot's facts pick from
    /// the table's cases ([`BasicAttack::pick_case`]), and its pellets reach as far as that
    /// clip's shot: a table whose plain hip clip fires shot 900 at 30 m answers 900 and hits a
    /// mob 20 m away. Before: the server named the shot from constants of its own (230) and took
    /// the range of the hip fire's own hit (14 m).
    #[test]
    fn a_primary_shot_answers_and_reaches_as_the_shot_of_its_picked_clip() {
        /// The test table's shot of the plain hip clip, and its range.
        const TABLE_SHOT: u64 = 900;
        const TABLE_RANGE_M: f32 = 30.0;
        /// Past the hip fire's 14 m, short of the test table's 30 m.
        const AWAY_M: f32 = 20.0;
        let mut world = shooter_with_hip_fire(MOB_X + AWAY_M, |hip| {
            let plain = &mut hip.hit_cases[0];
            plain.ranged_attack = Some(TABLE_SHOT);
            let AttackHit::HitScan { range_m, .. } = &mut plain.hit else {
                panic!("the hip fire's shot is a hit scan");
            };
            *range_m = TABLE_RANGE_M;
        });
        world.take_messages();
        let pellets = world.spreadshot(&connection(1), &shot(ONE_HIT_PELLETS), NOW);
        assert!(
            matches!(pellets.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
            "{pellets:?}"
        );
        assert!(matches!(
            &messages_to(&world.take_messages(), 1)[0],
            ServerMessage::SpreadshotProcessed(answer) if answer.config == TABLE_SHOT
        ));
    }

    /// A blast's answer names the radb shot of the clip its strike picked: a strike whose clip
    /// fires shot 900 answers 900. Before: the server named the shot from constants of its own,
    /// by the upgrades the player held (224 with none).
    #[test]
    fn a_blast_answers_the_shot_of_its_strike_s_clip() {
        /// The test strike's shot.
        const STRIKE_SHOT: u64 = 900;
        let mut world = shooter_at(NEAR_MOB_X);
        let mut blast = fragment_hit(&world, SHRAPNEL_BLAST_ACTION);
        blast.ranged_attack = Some(STRIKE_SHOT);
        let entity = world.by_connection[&connection(1)];
        world.start_ability_strike(entity, (BLAST_STRIKE, blast, 0.0), NOW, NOW);
        assert_eq!(spread_answer(&mut world, BLAST_PELLETS).0, STRIKE_SHOT);
    }

    /// A blast's pellets reach as far as the shot of the clip its strike picked, not as far as a
    /// range of the server's own: a strike whose shot reaches 20 m hits a mob 18 m away. Before:
    /// the server took 12 or 16 m by the upgrades the player held.
    #[test]
    fn a_blast_s_pellets_reach_as_far_as_its_strike_s_shot() {
        /// Past the upgraded blast's 16 m.
        const AWAY_M: f32 = 18.0;
        /// The range of the test strike's shot.
        const STRIKE_RANGE_M: f32 = 20.0;
        let mut world = shooter_at(MOB_X + AWAY_M);
        let mut blast = fragment_hit(&world, SHRAPNEL_BLAST_ACTION);
        let AttackHit::Projectile { range_m, .. } = &mut blast.hit else {
            panic!("the blast's shot flies");
        };
        *range_m = STRIKE_RANGE_M;
        let entity = world.by_connection[&connection(1)];
        world.start_ability_strike(entity, (BLAST_STRIKE, blast, 0.0), NOW, NOW);
        let pellets = world.spreadshot(&connection(1), &shot(BLAST_PELLETS), NOW);
        assert_eq!(pellets.len(), BLAST_PELLETS - 1, "{pellets:?}");
        assert!(
            pellets
                .iter()
                .all(|pellet| matches!(pellet, Ok(AttackOutcome::Hit { .. }))),
            "{pellets:?}"
        );
    }

    /// A blast fires from its strike, not as a primary shot: the primary shot's gap does not hold
    /// it. Retail (the shooter's 2719 requests): 291 of 700 blasts came less than 23 records after
    /// a primary shot, the soonest 5 records (247 ms) after it.
    #[test]
    fn a_blast_right_after_a_primary_shot_is_not_too_fast() {
        const FIRST_FRAME: u16 = 100;
        /// The soonest retail blast after a primary shot, in records.
        const BLAST_RECORDS: u16 = 5;
        let mut world = shooter_at(NEAR_MOB_X);
        let primary = world.spreadshot(
            &connection(1),
            &shot_at_frame(ONE_HIT_PELLETS, FIRST_FRAME),
            NOW,
        );
        assert!(primary.iter().all(Result::is_ok), "{primary:?}");
        start_blast(&mut world);
        let blast = world.spreadshot(
            &connection(1),
            &shot_at_frame(BLAST_PELLETS, FIRST_FRAME + BLAST_RECORDS),
            NOW,
        );
        assert_eq!(blast.len(), BLAST_PELLETS - 1, "{blast:?}");
        assert!(blast.iter().all(Result::is_ok), "{blast:?}");
    }

    /// The blast's strike makes one spread shot the blast's, and not after a cut
    /// ([`SimWorld::cut_ability_strike`]: a dodge or a hit reaction).
    #[test]
    fn the_blast_strike_makes_one_spread_shot_the_blast_s_until_its_cut() {
        let mut world = blasting_at(NEAR_MOB_X, &[]);
        assert_eq!(spread_answer(&mut world, BLAST_PELLETS).0, BLAST_SPREAD);
        assert_eq!(
            spread_answer(&mut world, ONE_HIT_PELLETS).0,
            HIP_SPREAD,
            "the blast fired its one shot"
        );
        let mut world = blasting_at(NEAR_MOB_X, &[]);
        let entity = world.by_connection[&connection(1)];
        world.cut_ability_strike(entity, None, NOW);
        assert_eq!(
            spread_answer(&mut world, BLAST_PELLETS).0,
            HIP_SPREAD,
            "a cut blast fires no blast clip"
        );
    }

    /// The Mortar Shot's aimed fire, a projectile the client sends no spread shot request for,
    /// takes a loaded shot of the blunderbuss ([`SimWorld::take_projectile_shot`]); the Claw
    /// Shot's mortar row, an ability's own fragment, takes none.
    #[test]
    fn a_mortar_shot_takes_a_loaded_shot_and_an_ability_shot_none() {
        const MORTAR_ROW: &str = "Blunderbuss_ZeroDamage_Mortar";
        const AIMED_FIRE: &str = "Firearm_ReadyWeapon";
        const CLAW_SHOT: &str = "Ability_Blunderbuss_ClawShot_Attack";
        const STRIKE: u64 = 1;
        let mut world = shooter_at(NEAR_MOB_X);
        let entity = world.by_connection[&connection(1)];
        let mortar_hit = |world: &SimWorld, action: &str| {
            fragment_hits(world, action)
                .find(|hit| hit.damage_row == MORTAR_ROW)
                .cloned()
                .expect("the mortar row")
        };
        let loaded = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref()?.held_loaded())
        };
        assert_eq!(loaded(&world), Some(BLUNDERBUSS_SHOTS));
        let claw = mortar_hit(&world, CLAW_SHOT);
        world.start_ability_strike(entity, (STRIKE, claw, 0.0), NOW, NOW);
        assert_eq!(loaded(&world), Some(BLUNDERBUSS_SHOTS), "an ability's shot");
        let aimed = mortar_hit(&world, AIMED_FIRE);
        world.start_ability_strike(entity, (STRIKE, aimed, 0.0), NOW, NOW);
        assert_eq!(loaded(&world), Some(BLUNDERBUSS_SHOTS - 1));
    }

    /// A Splitting Grenade takes the weapon from the primary fire, and the primary shot after it
    /// is its follow-up's (`Ability_Blunderbuss_ClawShot_Attack`, 500 ms into the grenade): the
    /// primary fire's gap does not hold it ([`SimWorld::start_ability_strike`]). Retail: 20 of
    /// the 26 answered primary shots less than 23 records after a primary shot had a grenade
    /// between, the soonest 19 records after it. Before: the server refused them as too fast.
    #[test]
    fn a_primary_shot_after_a_splitting_grenade_is_not_too_fast() {
        /// The soonest retail primary shot after a primary shot with a grenade between, in records.
        const FOLLOW_UP_RECORDS: u16 = 19;
        const GRENADE_ACTION: &str = "Ability_Blunderbuss_SplittingGrenade";
        const GRENADE_STRIKE: u64 = 1;
        let follow_up = second_primary_shot(shooter_at(NEAR_MOB_X), FOLLOW_UP_RECORDS, |world| {
            let entity = world.by_connection[&connection(1)];
            let hit = fragment_hit(world, GRENADE_ACTION);
            world.start_ability_strike(entity, (GRENADE_STRIKE, hit, 0.0), NOW, NOW);
        });
        assert!(
            matches!(follow_up.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
            "{follow_up:?}"
        );
        assert_eq!(
            second_primary_shot(shooter_at(NEAR_MOB_X), FOLLOW_UP_RECORDS, |_| {}).as_slice(),
            [Err(AttackRefusal::TooFast)],
            "no ability between"
        );
    }

    /// A client whose input the server throttles to 20 Hz sends 50 ms frames: the hip fire's
    /// 767 ms pass in fewer records, and the gap counts them so ([`shot_records`]). Retail: 3
    /// answered primary shots of 50 ms frames came 16, 16 and 18 records (800 to 900 ms) after
    /// an answered primary shot. Before: the gap was 23 records of 33 ms, and they were too fast.
    #[test]
    fn a_throttled_client_s_shot_gap_counts_its_50_ms_frames() {
        /// The gaps of the retail shots of 50 ms frames, in records.
        const RETAIL_GAPS: [u16; 3] = [16, 16, 18];
        for records in RETAIL_GAPS {
            let second =
                second_primary_shot(shooter_with_frames(MAX_INPUT_FRAME_S), records, |_| {});
            assert!(
                matches!(second.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
                "{records} records: {second:?}"
            );
        }
    }

    /// The short primary shots that retail did not answer stay too fast at their 30 Hz frames:
    /// 1, 2, 3, 4 and 19 records after a primary shot (retail answered the shot before the
    /// 19-record one, and not the ones before the others).
    #[test]
    fn the_short_primary_shots_retail_did_not_answer_stay_too_fast() {
        /// The gaps of the retail shots, in records.
        const RETAIL_GAPS: [u16; 5] = [1, 2, 3, 4, 19];
        for records in RETAIL_GAPS {
            assert_eq!(
                second_primary_shot(shooter_with_frames(INPUT_FRAME_S), records, |_| {}).as_slice(),
                [Err(AttackRefusal::TooFast)],
                "{records} records"
            );
        }
    }

    /// At the client's 30 Hz frames the gap stays 23 records: 22 are too fast, 23 are not.
    /// Retail: no answered primary shot of 30 Hz frames came less than 23 records after an
    /// answered primary shot with no ability between.
    #[test]
    fn a_30_hz_client_s_shot_22_records_after_a_shot_is_too_fast() {
        let after =
            |records| second_primary_shot(shooter_with_frames(INPUT_FRAME_S), records, |_| {});
        assert_eq!(
            after(SHOT_RECORDS - 1).as_slice(),
            [Err(AttackRefusal::TooFast)]
        );
        let at_gap = after(SHOT_RECORDS);
        assert!(
            matches!(at_gap.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
            "{at_gap:?}"
        );
    }

    /// The claw shot attack (the Splitting Grenade's and the Net Shot's follow-up) hits with its
    /// primary spread shot's pellets only: its hit scan strike, aimed at the mob, lands no hit of
    /// its own ([`SimWorld::start_ability_strike`]). Retail: the shooter's hits within 1 s of 346
    /// follow-up shots were pellet hits and status effect ticks, and 9 other hits after 6 of
    /// them. Before: the strike was a player swing and fired its hit scan next to the pellets.
    #[test]
    fn a_claw_shot_attack_s_strike_lands_no_hit_of_its_own() {
        const CLAW_SHOT_ATTACK_ACTION: &str = "Ability_Blunderbuss_ClawShot_Attack";
        const CLAW_SHOT_STRIKE: u64 = 1;
        let mut world = shooter_at(NEAR_MOB_X);
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").view = Some(nw_messages::LookDir {
            yaw: FACING_WEST,
            pitch: 0.0,
        });
        // Its `[2H_Ranged, Blunderbuss]` row; the `TEMP_WeaponMaster` row is a mortar projectile.
        let hit_scan = fragment_hits(&world, CLAW_SHOT_ATTACK_ACTION)
            .find(|hit| matches!(hit.hit, AttackHit::HitScan { .. }))
            .cloned()
            .expect("the claw shot attack's hit scan");
        world.start_ability_strike(entity, (CLAW_SHOT_STRIKE, hit_scan, 0.0), NOW, NOW);
        assert!(world.player_swings.is_empty(), "the strike is no swing");
        let pellets = world.spreadshot(&connection(1), &shot(ONE_HIT_PELLETS), NOW);
        assert!(
            matches!(pellets.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
            "{pellets:?}"
        );
        assert!(
            through(&mut world, NOW, NOW + LONG_AFTER_MS).is_empty(),
            "no hit of the strike"
        );
    }

    /// An Azoth Shrapnel Blast hits with its spread shot's pellets only: its strike, aimed at the
    /// mob, lands no hit of its own ([`SimWorld::start_ability_strike`]). Retail: the shooter's
    /// hits within 1 s of 738 blasts were pellet hits and status effect ticks. Before: the strike
    /// was a player swing too and fired the fragment's `Projectile`.
    #[test]
    fn a_blast_s_strike_lands_no_hit_of_its_own() {
        let mut world = shooter_at(NEAR_MOB_X);
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").view = Some(nw_messages::LookDir {
            yaw: FACING_WEST,
            pitch: 0.0,
        });
        start_blast(&mut world);
        assert!(world.player_swings.is_empty(), "the strike is no swing");
        let pellets = world.spreadshot(&connection(1), &shot(BLAST_PELLETS), NOW);
        assert_eq!(pellets.len(), BLAST_PELLETS - 1, "{pellets:?}");
        assert!(
            pellets
                .iter()
                .all(|pellet| matches!(pellet, Ok(AttackOutcome::Hit { .. }))),
            "{pellets:?}"
        );
        assert!(
            through(&mut world, NOW, NOW + LONG_AFTER_MS).is_empty(),
            "no hit of the strike"
        );
    }

    #[test]
    fn a_shot_without_a_spread_shot_weapon_is_refused() {
        let mut world = fight();
        assert_eq!(
            world.spreadshot(&connection(1), &shot(1), NOW).as_slice(),
            [Err(AttackRefusal::NotWeaponAttack)]
        );
        assert!(messages_to(&world.take_messages(), 1).is_empty());
    }

    #[test]
    fn a_pellet_out_of_range_is_refused() {
        // `BlunderbussPrimaryFire_Spread`: a hit scan of 14 m.
        const SPREAD_RANGE_M: f32 = 14.0;
        let mut world = shooter_at(MOB_X + SPREAD_RANGE_M - 1.0);
        assert!(matches!(
            world.spreadshot(&connection(1), &shot(2), NOW).as_slice(),
            [Ok(AttackOutcome::Hit { .. })]
        ));
        let mut world = shooter_at(MOB_X + SPREAD_RANGE_M + 1.0);
        assert_eq!(
            world.spreadshot(&connection(1), &shot(2), NOW).as_slice(),
            [Err(AttackRefusal::OutOfReach)]
        );
    }

    #[test]
    fn a_remote_hit_sends_the_attacker_a_2071() {
        let mut world = border();
        world.set_ghosts(
            &sim_b(),
            vec![mob_ghost(BORDER_X + 1.0, MOB_HEALTH, false)],
            NOW,
        );
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("remote hit");
        assert_eq!(
            messages_to(&world.take_messages(), 1),
            vec![ServerMessage::DamageDealt(light_hit_dealt(&world))]
        );
    }

    /// An input record of a keyboard player who holds the block key.
    fn block_held() -> InputRecord {
        key_record(ClientKey::Block, Key::Held)
    }

    /// An input record of a keyboard player that does `phase` with `key`.
    fn key_record(key: ClientKey, phase: Key) -> InputRecord {
        let (controls, before) = phase.controls(key, InputDevice::Keys);
        InputRecord::of_controls(0, &controls, &before)
    }

    /// Ticks `world` until the mob swings at player 1: that tick's output.
    fn until_swing(world: &mut SimWorld, from_ms: u64) -> (u64, crate::world::TickOutput) {
        let mut now = from_ms;
        loop {
            let before = player_stamina(world, 1);
            let output = tick(world, now);
            if !output.mob_hits.is_empty() || player_stamina(world, 1) < before {
                return (now, output);
            }
            now += TICK_MS;
            assert!(now < from_ms + LONG_AFTER_MS, "the mob never swung");
        }
    }

    #[test]
    fn a_blocked_mob_hit_does_no_damage_and_sends_no_2218_in_the_open_world() {
        let mut world = fight();
        assert!(
            world
                .attack_input(&connection(1), &[block_held()], NOW)
                .is_empty()
        );
        let (_, output) = until_swing(&mut world, NOW);
        assert!(output.mob_hits.is_empty(), "a blocked hit did damage");
        assert_eq!(health_of(&mut world, 1).current(), TEST_PLAYER_HEALTH);
        let stamina = player_stamina(&mut world, 1);
        assert!(stamina < 100.0, "the block took stamina: {stamina}");
        assert!(
            messages_to(&output.messages, 1)
                .iter()
                .all(|message| !matches!(message, ServerMessage::MeleeHit(_))),
            "retail sends no 2218 in the open world"
        );
    }

    /// `record` with input `number` let go: a player who bound block and aim to two keys holds
    /// one of the two inputs alone ([`nw_messages::client_keys::BLOCK_HELD_INPUT`],
    /// [`nw_messages::client_keys::AIM_HELD_INPUT`]).
    fn without_input(mut record: InputRecord, number: u32) -> InputRecord {
        record.slots.clear_input(number);
        record
    }

    /// Report 2026-12-15: a player who rebound block and not aim could not block, as the server
    /// read the aim key's `aim_draw` as the block. The block key's own `block_depressed` blocks;
    /// the aim key alone raises no block on a melee weapon.
    #[test]
    fn a_block_key_bound_apart_from_aim_blocks_and_the_aim_key_alone_does_not() {
        use nw_messages::client_keys::{AIM_HELD_INPUT, BLOCK_HELD_INPUT};
        let mut blocked = fight();
        let block_key = without_input(block_held(), AIM_HELD_INPUT);
        blocked.attack_input(&connection(1), &[block_key], NOW);
        let (_, output) = until_swing(&mut blocked, NOW);
        assert!(output.mob_hits.is_empty(), "the block key blocked");
        assert_eq!(health_of(&mut blocked, 1).current(), TEST_PLAYER_HEALTH);
        let mut open = fight();
        let aim_key = without_input(block_held(), BLOCK_HELD_INPUT);
        open.attack_input(&connection(1), &[aim_key], NOW);
        let (_, output) = until_swing(&mut open, NOW);
        assert!(!output.mob_hits.is_empty(), "the aim key alone blocked");
    }

    #[test]
    fn a_block_fires_the_blocked_hit_passives_of_the_blocker() {
        // `Passive_Sword_Defender_StaminaOnBlock` shape: stamina back on a blocked hit.
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        const PASSIVE: &str = "Passive_Test_StaminaOnBlock";
        /// `Stamina` points (an integer cell).
        const STAMINA_POINTS: i64 = 10;
        const STAMINA_BACK: f32 = 10.0;
        let rows: [nw_content::generated::AbilityData; 1] =
            [serde_json::from_value(serde_json::json!({
                "ability_id": PASSIVE,
                "on_blocked_hit_taken": true,
                "stamina": STAMINA_POINTS
            }))
            .expect("row")];
        let stamina_after_block = |with_passive: bool| {
            let mut world = fight();
            if with_passive {
                let mut content = (*world.content).clone();
                content.attribute_bonuses =
                    AttributeBonuses::build([(0, 0, PASSIVE.to_owned())], []);
                content.passive_abilities = PassiveAbilities::build(&rows, []);
                world.content = Arc::new(content);
            }
            world.attack_input(&connection(1), &[block_held()], NOW);
            until_swing(&mut world, NOW);
            player_stamina(&mut world, 1)
        };
        let plain = stamina_after_block(false);
        assert!(plain < 100.0, "the block took stamina: {plain}");
        assert!(
            (stamina_after_block(true) - (plain + STAMINA_BACK).min(100.0)).abs() < 1e-3,
            "the passive gives its stamina back"
        );
    }

    /// The passive `rows` held by every player of `world` (an ability at 0 attribute points).
    fn holding(world: &mut SimWorld, rows: &[nw_content::generated::AbilityData]) {
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        let mut content = (*world.content).clone();
        content.attribute_bonuses =
            AttributeBonuses::build(rows.iter().map(|row| (0, 0, row.ability_id.clone())), []);
        content.passive_abilities = PassiveAbilities::build(rows, []);
        world.content = Arc::new(content);
    }

    /// Client data: `Upgrade_WarHammer_ClearOut_FortifyAOE` (`OnHit`) casts
    /// `WarHammer_Spell_ClearOut_Fortify`, an area of `WarHammer_ClearOut_FortifyBuff` on
    /// friends around its holder. A fired passive's `CastSpell` opens its spell's area at the
    /// holder; before, the column was not read.
    #[test]
    fn a_fired_passive_casts_its_spell_at_its_holder() {
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        const AURA_SPELL: &str = "Spell_Test_Aura";
        const AURA: &str = "Status_Test_Aura";
        const AURA_S: f64 = 10.0;
        const AURA_MS: i64 = 5_000;
        const AURA_RADIUS_M: f32 = 6.0;
        let mut world = fight();
        let mut source = crate::combat::test_support::test_source();
        source.mob_spells.push(nw_content::combat::MobSpell {
            row: nw_content::player_abilities::SpellRow {
                id: AURA_SPELL.to_owned(),
                types: None,
                shape: Some("Sphere".to_owned()),
                radius_m: Some(AURA_RADIUS_M),
                cast_distance_m: None,
                duration_ms: Some(AURA_MS),
                damage_row: None,
                status_effects: vec![AURA.to_owned()],
                target_types: Some("Friend".to_owned()),
                mana_cost: None,
                projectile: None,
                clear_on_exit: false,
                clear_on_end: false,
                secondary: None,
                tertiary: None,
                slice_lasting_ms: None,
                attach_to_owner: true,
                blasts: Vec::new(),
            },
            flies: false,
            table: None,
        });
        world.combat.data = Arc::new(crate::combat::test_support::with_runner_tables(
            nw_content::combat::CombatData::build(
                source,
                &nw_content::combat::CombatRows::default(),
            )
            .expect("rows")
            .with_player_attacks(crate::combat::test_support::test_player_attacks()),
        ));
        Arc::make_mut(&mut world.content).status_effects =
            StatusEffectRules::build(StatusEffectSource {
                effects: vec![EffectSourceRow {
                    status_id: AURA.to_owned(),
                    base_duration_s: Some(AURA_S),
                    ..EffectSourceRow::default()
                }],
                ..StatusEffectSource::default()
            });
        let caster: nw_content::generated::AbilityData =
            serde_json::from_value(serde_json::json!({
                "ability_id": "Passive_Test_CastOnHit",
                "on_hit": true,
                "cast_spell": AURA_SPELL
            }))
            .expect("row");
        holding(&mut world, &[caster]);
        assert!(world.spell_areas.is_empty());
        assert!(matches!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Ok(AttackOutcome::Hit { .. })
        ));
        assert_eq!(world.spell_areas.len(), 1, "the passive's spell");
        world.tick_spell_areas(NOW);
        let entity = world.player_by_number(1).expect("player");
        let aura = world.content.status_effects.by_id(AURA).expect("rule").crc;
        assert!(
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .status_effects
                .holds(aura),
            "the holder stands in its friend area"
        );
    }

    /// Client data: `WeaponItemDefinitions` row `Unarmed` (`BaseDamage` 175) and the attacks
    /// of no weapon (`Unarmed_Punch_Attack1` and on). A player whose gear holds no weapon in
    /// the hand fights with them, not with the configured sword.
    #[test]
    fn a_player_with_no_weapon_fights_with_its_bare_hands() {
        const UNARMED_DAMAGE: f64 = 175.0;
        let mut world = fight();
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").gear =
            Some(gear::tests::gear_with_staff());
        let sword_damage = world.combat.data.weapon().base_damage;
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons.push((
            "Unarmed".to_owned(),
            nw_content::combat::WeaponRow {
                base_damage: UNARMED_DAMAGE,
                ..sword
            },
        ));
        source.item_stats.clear();
        world.combat.data = Arc::new(crate::combat::test_support::with_runner_tables(
            nw_content::combat::CombatData::build(
                source,
                &nw_content::combat::CombatRows::default(),
            )
            .expect("rows")
            .with_player_attacks(crate::combat::test_support::test_player_attacks()),
        ));
        assert!(
            world.held_weapon(entity).is_none(),
            "no weapon row in the hand"
        );
        assert_eq!(world.bare_hands(entity).base_damage, UNARMED_DAMAGE);
        assert_ne!(sword_damage, UNARMED_DAMAGE);
        let tags = |stance: Option<&Stance>| stance.map(|stance| stance.tags.clone());
        assert_eq!(
            tags(world.hand_stance(entity)),
            tags(world.combat.data.unarmed_stance())
        );
    }

    /// A passive that `column` fires and that gives `STAMINA_POINTS` stamina back.
    fn stamina_passive(column: &str) -> nw_content::generated::AbilityData {
        serde_json::from_value(serde_json::json!({
            "ability_id": format!("Passive_Test_{column}"),
            column: true,
            "stamina": STAMINA_POINTS
        }))
        .expect("row")
    }

    /// The stamina points of [`stamina_passive`].
    const STAMINA_POINTS: i64 = 10;
    /// What a test takes from the stamina first, so that a gain shows.
    const STAMINA_SPENT: f32 = 30.0;

    /// The stamina of player 1 of `world` after `event` with and without a passive that
    /// `column` fires, its stamina spent first.
    fn stamina_after(column: &str, event: impl Fn(&mut SimWorld)) -> (f32, f32) {
        let run = |with_passive: bool| {
            let mut world = fight();
            if with_passive {
                holding(&mut world, &[stamina_passive(column)]);
            }
            let entity = world.player_by_number(1).expect("player");
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .stamina
                .blocked_hit(STAMINA_SPENT);
            event(&mut world);
            player_stamina(&mut world, 1)
        };
        (run(false), run(true))
    }

    /// `AbilityData.OnHitTakenWhileInvulnerable` (32 rows, the dodge success perks): a hit that
    /// the dodge's invulnerable time took fires it.
    #[test]
    fn a_hit_in_the_dodge_s_invulnerable_time_fires_the_dodge_success_passives() {
        const INVULNERABLE_MS: u64 = 500;
        let (plain, with) = stamina_after("on_hit_taken_while_invulnerable", |world| {
            let entity = world.player_by_number(1).expect("player");
            world
                .world
                .get_mut::<Vitals>(entity)
                .expect("vitals")
                .invulnerable_ms = Some((NOW, NOW + INVULNERABLE_MS));
            assert_eq!(
                world.defend(entity, (1, mob()), (SWORD_HIT, None), blow(0.0, false), NOW),
                None,
                "the roll takes the hit"
            );
        });
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((with - plain - back).abs() < 1e-3, "{plain} then {with}");
    }

    /// `AbilityData.OnContributedKill` (`Foc_Bonus_250_1`): another player's kill of a mob
    /// fires it for a player whose hits earned credit on the mob, here or by a credit from
    /// another sim, and not for one that never hit.
    #[test]
    fn a_kill_fires_the_contributed_kill_passives_of_the_credited_players() {
        /// More than the credit share of any test mob's health.
        const CREDITED_DAMAGE: u32 = 1_000_000;
        let killed_by_two = |hit_first: bool| {
            stamina_after("on_contributed_kill", move |world| {
                join(world, 2, MOB_X + 3.0);
                if hit_first {
                    world.note_mob_damage(mob(), 1, CREDITED_DAMAGE);
                }
                world.reward_kill(mob(), 2);
            })
        };
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        let (plain, with) = killed_by_two(true);
        assert!((with - plain - back).abs() < 1e-3, "{plain} then {with}");
        let (plain, with) = killed_by_two(false);
        assert!(
            (with - plain).abs() < 1e-3,
            "no hit, no credit: {plain} then {with}"
        );
        let (plain, with) = stamina_after("on_contributed_kill", |world| {
            let credit = nw_bus::KillCredit {
                player: 1,
                vitals: world.mobs.vitals_of(mob()).expect("vitals"),
                level: 1,
                spawn_category: None,
                credited: 2,
                killer: false,
            };
            world.remote_kill_credit(&credit, NOW);
        });
        assert!(
            (with - plain - back).abs() < 1e-3,
            "a credit from another sim: {plain} then {with}"
        );
    }

    /// `AbilityData.OnWeaponSwap` (5 rows): a hand change of the player's actions that takes the
    /// other weapon in the hand fires it ([`HandMove::Swapped`]); a draw with every weapon
    /// sheathed and the weapon in the hand do not.
    #[test]
    fn a_weapon_swap_fires_the_swap_passives_and_a_draw_does_not() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        let entity = world.player_by_number(1).expect("player");
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        let gear = player.gear.as_mut().expect("gear");
        let first = gear
            .drawn()
            .map_or(0, |drawn| drawn - slot::MAIN_HAND_OPTION_1);
        let other = 1 - first;
        gear.put_away(0);
        let mut take = |option| gear.take_hands((option, true), NOW, 0);
        assert_eq!(take(first), HandMove::Drawn, "from all sheathed");
        assert_eq!(take(first), HandMove::Kept, "the weapon in the hand");
        assert_eq!(take(other), HandMove::Swapped);
        let (plain, with) = stamina_after("on_weapon_swap", |world| {
            let entity = world.player_by_number(1).expect("player");
            world.run_own_passives(entity, (Trigger::WeaponSwap, EventCause::default()), NOW);
        });
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((with - plain - back).abs() < 1e-3, "{plain} then {with}");
    }

    /// `AbilityData.OnUsedConsumable` (21 rows, the earring potion perks): an event of the
    /// player's own with no other side fires it, and its effects on the other side go nowhere.
    #[test]
    fn a_consumable_use_fires_the_consumable_passives() {
        let (plain, with) = stamina_after("on_used_consumable", |world| {
            let entity = world.player_by_number(1).expect("player");
            world.run_own_passives(
                entity,
                (Trigger::UsedConsumable, EventCause::default()),
                NOW,
            );
        });
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((with - plain - back).abs() < 1e-3, "{plain} then {with}");
    }

    /// `IsConsumableIds` and `IsNotConsumableIds`: the earring potion perks list the potions
    /// that fire them (`Ability_Perk_Earring_OnPotionDmg`: `PotionHealthT1` ... and the lowercase
    /// `serumregent5`), and food fires none of them.
    #[test]
    fn a_consumable_passive_fires_only_on_its_listed_items() {
        const POTION: &str = "PotionHealthT1";
        const SERUM: &str = "SerumRegenT5";
        const FOOD: &str = "FoodT1";
        let listed = |column: &str| -> nw_content::generated::AbilityData {
            serde_json::from_value(serde_json::json!({
                "ability_id": format!("Passive_Test_{column}"),
                "on_used_consumable": true,
                column: format!("{POTION},serumregent5"),
                "stamina": STAMINA_POINTS
            }))
            .expect("row")
        };
        let gain = |row: &nw_content::generated::AbilityData, item: &str| {
            let mut world = fight();
            holding(&mut world, std::slice::from_ref(row));
            let entity = world.player_by_number(1).expect("player");
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .stamina
                .blocked_hit(STAMINA_SPENT);
            let before = player_stamina(&mut world, 1);
            world.run_own_passives(
                entity,
                (Trigger::UsedConsumable, EventCause::used(item)),
                NOW,
            );
            player_stamina(&mut world, 1) - before
        };
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        let fires = |row, item| (gain(row, item) - back).abs() < 1e-3;
        let only = listed("is_consumable_ids");
        assert!(fires(&only, POTION));
        assert!(fires(&only, SERUM), "the ids match in any case");
        assert!(!fires(&only, FOOD), "food is not listed");
        let but = listed("is_not_consumable_ids");
        assert!(!fires(&but, POTION));
        assert!(fires(&but, FOOD));
    }

    /// The effect columns of a fired passive on the sim (`SelfApplyStatusEffect`,
    /// `OtherApplyStatusEffect`, `RemoveStatusEffects`): a hit puts its effects on the player
    /// and on the mob, and a later event takes the player's off.
    #[test]
    fn a_fired_passive_applies_its_effects_to_both_sides_and_removes_its_own() {
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        const BUFF: &str = "Status_Test_PassiveBuff";
        const DEBUFF: &str = "Status_Test_PassiveDebuff";
        let mut world = fight();
        let mut content = (*world.content).clone();
        content.status_effects = StatusEffectRules::build(StatusEffectSource {
            effects: [BUFF, DEBUFF]
                .map(|id| EffectSourceRow {
                    status_id: id.to_owned(),
                    ..EffectSourceRow::default()
                })
                .to_vec(),
            damage_types: Vec::new(),
            hit_effects: Vec::new(),
        });
        world.content = Arc::new(content);
        let rows: [nw_content::generated::AbilityData; 2] = [
            serde_json::from_value(serde_json::json!({
                "ability_id": "Passive_Test_OnHitEffects",
                "on_hit": true,
                "self_apply_status_effect": BUFF,
                "other_apply_status_effect": DEBUFF
            }))
            .expect("row"),
            serde_json::from_value(serde_json::json!({
                "ability_id": "Passive_Test_OnSwapRemove",
                "on_weapon_swap": true,
                "remove_status_effects": BUFF
            }))
            .expect("row"),
        ];
        holding(&mut world, &rows);
        let rules = world.content.status_effects.clone();
        let crc = |id: &str| rules.by_id(id).expect("rule").crc;
        let entity = world.player_by_number(1).expect("player");
        let holds = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .status_effects
                .holds(crc(BUFF))
        };
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        assert!(holds(&world), "the holder's effect");
        assert!(
            world
                .mob_effects
                .get(&mob())
                .is_some_and(|effects| effects.holds(crc(DEBUFF))),
            "the effect on the mob"
        );
        world.run_own_passives(entity, (Trigger::WeaponSwap, EventCause::default()), NOW);
        assert!(!holds(&world), "removed by the second passive");
    }

    /// Client data (build 25810808): Essence Rupture's hit puts `VoidGauntlet_EssenceRupture`
    /// on the mob, which equips `VoidGauntlet_EssenceRupture_HealAttacker` (`OnHitTaken`,
    /// `RequireReaction`, `OtherApplyStatusEffect` `VoidGauntlet_EssenceRupture_Heal`:
    /// `HealthModifierDamageBased` 0.2). A hit on the ruptured mob heals its attacker by 0.2 of
    /// the hit; a hit on a mob without it heals nothing. Before, mobs ran no ability of their
    /// effects, and the rupture healed nothing (live test, 2026-11-20).
    #[test]
    fn a_hit_on_a_ruptured_mob_heals_its_attacker_by_the_share_of_the_hit() {
        use nw_content::passive_abilities::PassiveAbilities;
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        const RUPTURE: &str = "VoidGauntlet_EssenceRupture";
        const HEAL_ATTACKER: &str = "VoidGauntlet_EssenceRupture_HealAttacker";
        const HEAL: &str = "VoidGauntlet_EssenceRupture_Heal";
        const HEAL_SHARE: f64 = 0.2;
        const HEAL_DURATION_S: f64 = 0.1;
        const HEAL_TICK_S: f64 = 1.0;
        const RUPTURE_DURATION_S: f64 = 10.0;
        const HURT: u32 = 500;
        let healed = |ruptured: bool| {
            let mut world = fight();
            let mut content = (*world.content).clone();
            content.status_effects = StatusEffectRules::build(StatusEffectSource {
                effects: vec![
                    EffectSourceRow {
                        status_id: RUPTURE.to_owned(),
                        base_duration_s: Some(RUPTURE_DURATION_S),
                        equip_ability: Some(HEAL_ATTACKER.to_owned()),
                        ..EffectSourceRow::default()
                    },
                    EffectSourceRow {
                        status_id: HEAL.to_owned(),
                        base_duration_s: Some(HEAL_DURATION_S),
                        tick_s: Some(HEAL_TICK_S),
                        hit_share: Some(HEAL_SHARE),
                        ..EffectSourceRow::default()
                    },
                ],
                damage_types: Vec::new(),
                hit_effects: Vec::new(),
            });
            let row: nw_content::generated::AbilityData =
                serde_json::from_value(serde_json::json!({
                    "ability_id": HEAL_ATTACKER,
                    "on_hit_taken": true,
                    "require_reaction": true,
                    "other_apply_status_effect": HEAL
                }))
                .expect("row");
            // In the book, held by no player: the mob's effect equips it.
            content.passive_abilities = PassiveAbilities::build(&[row], []);
            world.content = Arc::new(content);
            let rules = world.content.status_effects.clone();
            if ruptured {
                let server_ms = world.server_ms;
                assert!(
                    world
                        .mob_effects
                        .entry(mob())
                        .or_default()
                        .add_by_id(&rules, RUPTURE, 1.0, 1, server_ms)
                );
            }
            let entity = world.player_by_number(1).expect("player");
            world
                .world
                .get_mut::<Vitals>(entity)
                .expect("vitals")
                .health
                .take(HURT);
            let health = |world: &SimWorld| {
                world
                    .world
                    .get::<Vitals>(entity)
                    .expect("vitals")
                    .health
                    .current()
            };
            let before = health(&world);
            let outcome = world
                .attack(&connection(1), mob(), LIGHT, NOW)
                .expect("hit");
            let AttackOutcome::Hit { amount, .. } = outcome else {
                panic!("a hit: {outcome:?}");
            };
            world.tick_status_effects(NOW);
            (health(&world) - before, amount)
        };
        let (gained, amount) = healed(true);
        assert!(amount > 0, "the hit dealt damage");
        let share = (f64::from(amount) * HEAL_SHARE).round() as u32;
        assert!(
            gained.abs_diff(share) <= 1,
            "healed {gained} of a {amount} hit"
        );
        assert_eq!(healed(false).0, 0, "no rupture, no heal");
    }

    /// A passive that `trigger_cell` fires (`"column": true`, or `"ability_trigger": cell`) with
    /// `named` (its condition cell and ids), giving `STAMINA_POINTS` stamina back.
    fn named_stamina_passive(
        trigger: (&str, serde_json::Value),
        named: (&str, &str),
    ) -> nw_content::generated::AbilityData {
        let mut row = serde_json::json!({
            "ability_id": "Passive_Test_Named",
            "stamina": STAMINA_POINTS
        });
        row[trigger.0] = trigger.1;
        row[named.0] = serde_json::Value::from(named.1);
        serde_json::from_value(row).expect("row")
    }

    /// The stamina player 1 of `world` got back from its passives in `event`, its stamina spent
    /// first.
    fn stamina_back(world: &mut SimWorld, event: impl FnOnce(&mut SimWorld)) -> f32 {
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .blocked_hit(STAMINA_SPENT);
        let before = player_stamina(world, 1);
        event(world);
        player_stamina(world, 1) - before
    }

    /// `OnStatusEffectApplied` (137 rows) with `StatusEffectBeingApplied`: retail's
    /// `Passive_Greatsword_Off_4` added its effect a median 52 ms after
    /// `Greatsword_Stance_Offense` (3,461 times). The application of the named effect fires the
    /// row; another effect's does not.
    #[test]
    fn an_applied_status_effect_fires_the_rows_that_name_it() {
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        const STANCE: &str = "Greatsword_Stance_Offense";
        const OTHER: &str = "Status_Test_Other";
        let back_after = |applied: &str| {
            let mut world = fight();
            let mut content = (*world.content).clone();
            content.status_effects = StatusEffectRules::build(StatusEffectSource {
                effects: [STANCE, OTHER]
                    .map(|id| EffectSourceRow {
                        status_id: id.to_owned(),
                        ..EffectSourceRow::default()
                    })
                    .to_vec(),
                damage_types: Vec::new(),
                hit_effects: Vec::new(),
            });
            world.content = Arc::new(content);
            holding(
                &mut world,
                &[named_stamina_passive(
                    ("on_status_effect_applied", true.into()),
                    ("status_effect_being_applied", STANCE),
                )],
            );
            let rules = world.content.status_effects.clone();
            stamina_back(&mut world, |world| {
                let entity = world.player_by_number(1).expect("player");
                assert!(
                    world
                        .world
                        .get_mut::<Player>(entity)
                        .expect("player")
                        .status_effects
                        .add_by_id(&rules, applied, 1.0, 1, NOW)
                );
                world.run_applied_passives(NOW);
            })
        };
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((back_after(STANCE) - back).abs() < 1e-3, "the named effect");
        assert!(back_after(OTHER).abs() < 1e-3, "another effect");
    }

    /// `AbilityTrigger` `OnPerform` and `AfterPerform` with `AbilityList`: retail's
    /// `Status_SkillPerk_Rapier_Evade` came a median 180 ms after the press, the
    /// `AfterPerform` `Status_Perk_Musket_Traps_Haste` 1,367 ms after it. The use (or end) of
    /// a listed ability fires its row; another ability's does not.
    #[test]
    fn a_used_or_ended_ability_fires_the_rows_that_list_it() {
        const LISTED: &str = "Ability_Rapier_Evasion";
        const OTHER: &str = "Ability_Rapier_Flurry";
        for (cell, trigger) in [
            ("OnPerform", Trigger::Performed),
            ("AfterPerform", Trigger::AfterPerformed),
        ] {
            let back_after = |used: &str| {
                let mut world = fight();
                holding(
                    &mut world,
                    &[named_stamina_passive(
                        ("ability_trigger", cell.into()),
                        ("ability_list", LISTED),
                    )],
                );
                stamina_back(&mut world, |world| {
                    let entity = world.player_by_number(1).expect("player");
                    let ability = nw_formats::objectstream::lowercase_crc32(used);
                    world.performed_passives(entity, (trigger, ability), NOW);
                })
            };
            #[allow(clippy::cast_precision_loss, reason = "ten points")]
            let back = STAMINA_POINTS as f32;
            assert!((back_after(LISTED) - back).abs() < 1e-3, "{cell}: listed");
            assert!(back_after(OTHER).abs() < 1e-3, "{cell}: another ability");
        }
    }

    /// `OnHealed` (65 rows): retail's `StatusEffect_Infix_Flail_EmpoweringHeal_TrackingStacks`
    /// came a median 159 ms after the healer's 4298 `OnHealed` (583 of 679). A heal of another
    /// player fires the healer's row; a heal of itself does not.
    #[test]
    fn a_heal_of_another_player_fires_the_healers_healed_passives() {
        const PLAYER_2: u64 = 2;
        const HEALED: u32 = 50;
        let back_after = |target: u64| {
            let mut world = fight();
            join(&mut world, PLAYER_2, MOB_X + 3.0);
            holding(&mut world, &[stamina_passive("on_healed")]);
            stamina_back(&mut world, |world| {
                world.healed_passives((1, target), HEALED, NOW);
            })
        };
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((back_after(PLAYER_2) - back).abs() < 1e-3, "another player");
        assert!(back_after(1).abs() < 1e-3, "itself");
    }

    /// A damage row's own `StatusEffect` lands on a player it hits, as on a mob (retail rows:
    /// `2H_Spear_Skewer_Stab` puts `Spear_Skewer_Bleed` on its target).
    #[test]
    fn a_pvp_hit_puts_its_rows_status_effect_on_the_foe() {
        use nw_content::status_effects::{
            EffectSourceRow, HitEffectRow, StatusEffectRules, StatusEffectSource,
        };
        const PLAYER_2: u64 = 2;
        const BLEED: &str = "Status_Test_Bleed";
        const BLEED_S: f64 = 10.0;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        flag(&mut world, 1);
        flag(&mut world, PLAYER_2);
        let table = world
            .combat
            .data
            .attack(LIGHT)
            .expect("the light row")
            .table
            .clone();
        Arc::make_mut(&mut world.content).status_effects =
            StatusEffectRules::build(StatusEffectSource {
                effects: vec![EffectSourceRow {
                    status_id: BLEED.to_owned(),
                    base_duration_s: Some(BLEED_S),
                    ..EffectSourceRow::default()
                }],
                hit_effects: vec![HitEffectRow {
                    table,
                    damage_id: LIGHT.to_owned(),
                    status_effects: BLEED.to_owned(),
                }],
                ..StatusEffectSource::default()
            });
        assert!(matches!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Ok(AttackOutcome::Hit { .. })
        ));
        let foe = world.player_by_number(PLAYER_2).expect("foe");
        let rules = &world.content.status_effects;
        let bleed = rules.by_id(BLEED).expect("rule").crc;
        assert!(
            world
                .world
                .get::<Player>(foe)
                .expect("foe")
                .status_effects
                .holds(bleed)
        );
    }

    /// `AbilityData.OnCritTaken` (12 rows: `EquipLoad_CritDmgReduction_*` and the crit perks):
    /// a crit of another player fires the target's crit-taken passives, and their damage
    /// reduction lowers the hit.
    #[test]
    fn a_pvp_crit_fires_the_crit_taken_passives_of_its_target() {
        const PLAYER_2: u64 = 2;
        /// A crit on every hit.
        const CERTAIN: f64 = 1.0;
        const HALF: f64 = 0.5;
        let crits: nw_content::generated::AbilityData = serde_json::from_value(serde_json::json!({
            "ability_id": "Passive_Test_AlwaysCrit",
            "on_hit": true,
            "crit_chance": CERTAIN
        }))
        .expect("row");
        let halves: nw_content::generated::AbilityData =
            serde_json::from_value(serde_json::json!({
                "ability_id": "Passive_Test_CritTakenHalved",
                "on_crit_taken": true,
                "base_damage_reduction": HALF
            }))
            .expect("row");
        let dealt = |rows: &[nw_content::generated::AbilityData]| {
            let mut world = fight();
            join(&mut world, PLAYER_2, MOB_X + 3.0);
            flag(&mut world, 1);
            flag(&mut world, PLAYER_2);
            holding(&mut world, rows);
            match world.attack(&connection(1), PLAYER_2, LIGHT, NOW) {
                Ok(AttackOutcome::Hit { amount, .. }) => amount,
                other => panic!("a hit: {other:?}"),
            }
        };
        let crit = dealt(std::slice::from_ref(&crits));
        let halved = dealt(&[crits, halves]);
        /// The hit rounds to whole points.
        const ROUNDING: f64 = 1.0;
        assert!(
            (f64::from(halved) - f64::from(crit) * HALF).abs() <= ROUNDING,
            "{crit} halved: {halved}"
        );
    }

    #[test]
    fn a_blocked_mob_hit_sends_2218_blocked_in_the_tutorial() {
        let mut world = tutorial_fight();
        world.attack_input(&connection(1), &[block_held()], NOW);
        let (_, output) = until_swing(&mut world, NOW);
        assert!(output.mob_hits.is_empty(), "a blocked hit did damage");
        assert!(
            messages_to(&output.messages, 1)
                .contains(&ServerMessage::MeleeHit(MeleeHitMsg::on(1, true)))
        );
    }

    #[test]
    fn the_blocked_hit_that_takes_the_last_stamina_breaks_the_guard() {
        // Retail newchar 422387: the block took the last 24.265 stamina, the hit did half its
        // damage and `isBlockActive` went 0 while the key stayed held.
        const LOW_STAMINA: f32 = 1.0;
        let mut world = fight();
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .blocked_hit(100.0 - LOW_STAMINA);
        let block = |counter: u16, phase: Key| [block_key(counter, InputDevice::Keys, phase)];
        world.attack_input(&connection(1), &block(1, Key::Press), NOW);
        let (now, output) = until_swing(&mut world, NOW);
        let [AttackOutcome::Hit { amount, .. }] = output.mob_hits.as_slice() else {
            panic!(
                "the broken guard lets half the hit through: {:?}",
                output.mob_hits
            );
        };
        let share = world.worn_armor_share(1, mob(), DamageCategory::Physical);
        let full = mob_hit(&world.mobs.get(mob()).expect("mob").attack, share).amount;
        assert_eq!(*amount, full / BROKEN_GUARD_DAMAGE_DIVISOR);
        assert_eq!(player_stamina(&mut world, 1), 0.0);
        let vitals = |world: &mut SimWorld| *world.world.get::<Vitals>(entity).expect("vitals");
        assert!(
            !vitals(&mut world).blocking(),
            "the block is down while the key is held"
        );
        world.attack_input(&connection(1), &block(2, Key::Held), now + TICK_MS);
        assert!(
            !vitals(&mut world).blocking(),
            "holding the key does not raise it again"
        );
        // The guard break's reaction holds the keys to its free point (Observed, newchar
        // 2026-09-18: `2125` ended 14 records after its start, and only the press of its end
        // record started an attack): a new press in it raises nothing, one after it does.
        let free_ms = vitals(&mut world)
            .reaction
            .expect("the guard break's reaction")
            .free_ms;
        world.attack_input(&connection(1), &block(3, Key::Release), now + 2 * TICK_MS);
        world.attack_input(&connection(1), &block(4, Key::Press), now + 3 * TICK_MS);
        assert!(
            !vitals(&mut world).blocking(),
            "the reaction keeps the block down"
        );
        world.attack_input(&connection(1), &block(5, Key::Release), free_ms);
        world.attack_input(&connection(1), &block(6, Key::Press), free_ms + TICK_MS);
        assert!(
            !vitals(&mut world).blocking(),
            "an exhausted player raises no block"
        );
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .gain(super::super::stamina::MAX_STAMINA);
        world.attack_input(
            &connection(1),
            &block(7, Key::Release),
            free_ms + 2 * TICK_MS,
        );
        world.attack_input(&connection(1), &block(8, Key::Press), free_ms + 3 * TICK_MS);
        assert!(
            vitals(&mut world).blocking(),
            "a press at full stamina raises it"
        );
    }

    #[test]
    fn a_projectile_passes_a_block_without_can_block_ranged_and_a_sword_halves_it() {
        const BLOCK_STAMINA: f32 = 16.5;
        const AMOUNT: u32 = 40;
        // Build 25810808 swords: `RangedBlockHealthDamageScaling` and
        // `RangedBlockStaminaDamageScaling` 0.5.
        const SWORD_SCALE: f64 = 0.5;
        let blocked = |world: &mut SimWorld, ranged: bool| {
            let entity = world.player_by_number(1).expect("player");
            world.defend(
                entity,
                (1, mob()),
                (AMOUNT, None),
                blow(BLOCK_STAMINA, ranged),
                NOW,
            )
        };
        let mut world = fight();
        world.attack_input(&connection(1), &[block_held()], NOW);
        assert_eq!(blocked(&mut world, false), None, "a swing is blocked");
        let stamina = player_stamina(&mut world, 1);
        assert_eq!(
            blocked(&mut world, true),
            Some((AMOUNT, None)),
            "the test sword cannot block a projectile"
        );
        assert!((player_stamina(&mut world, 1) - stamina).abs() < f32::EPSILON);
        let held = {
            let entity = world.player_by_number(1).expect("player");
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let gear = player.gear.insert(gear::tests::gear_with_staff());
            gear.main_weapon().expect("a weapon").0.to_owned()
        };
        let mut source = crate::combat::test_support::test_source();
        let (sword_id, sword) = source.weapons[0].clone();
        source.item_stats.push((held, sword_id));
        source.weapons[0].1 = WeaponRow {
            ranged_block: Some(RangedBlock {
                health_scale: SWORD_SCALE,
                stamina_scale: SWORD_SCALE,
            }),
            ..sword
        };
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(test_data_of(source)),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        assert_eq!(
            blocked(&mut world, true),
            Some((AMOUNT / 2, Some(Guard::Held))),
            "half passes"
        );
        let taken = stamina - player_stamina(&mut world, 1);
        assert!((taken - BLOCK_STAMINA * SWORD_SCALE as f32).abs() < 0.01);
    }

    #[test]
    fn a_rend_lowers_the_armor_share_and_true_damage_takes_no_armor() {
        const SHARE: f64 = 0.5;
        assert!((rent_share(SHARE, 1.0, DamageCategory::Physical) - SHARE).abs() < 1e-12);
        // Armor 1 against 1 is half; 0.9 of it is 0.9 / 1.9.
        let rent = rent_share(SHARE, 0.9, DamageCategory::Elemental);
        assert!((rent - 0.9 / 1.9).abs() < 1e-12);
        assert_eq!(rent_share(SHARE, 1.0, DamageCategory::True), 0.0);
        assert_eq!(rent_share(0.0, 0.9, DamageCategory::Physical), 0.0);
    }

    /// A blockable blow of `stamina`.
    const fn blow(stamina: f32, ranged: bool) -> Blow {
        Blow {
            stamina,
            ranged,
            blockable: true,
            power_level: 0,
            hit_stun: 0,
            stagger: 0.0,
            breakout: 0.0,
            critical: false,
        }
    }

    #[test]
    fn an_unblockable_hit_passes_a_held_block_and_takes_no_stamina() {
        const BLOCK_STAMINA: f32 = 16.5;
        const AMOUNT: u32 = 40;
        let mut world = fight();
        world.attack_input(&connection(1), &[block_held()], NOW);
        let entity = world.player_by_number(1).expect("player");
        let unblockable = Blow {
            blockable: false,
            ..blow(BLOCK_STAMINA, false)
        };
        assert_eq!(
            world.defend(entity, (1, mob()), (AMOUNT, None), unblockable, NOW),
            Some((AMOUNT, None)),
            "a boss wipe goes through the block"
        );
        assert!((player_stamina(&mut world, 1) - 100.0).abs() < f32::EPSILON);
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, unblockable, NOW)
                .is_some(),
            "also from another sim"
        );
        assert_eq!(
            world.defend(
                entity,
                (1, mob()),
                (AMOUNT, None),
                blow(BLOCK_STAMINA, false),
                NOW
            ),
            None
        );
    }

    /// [`awake_fight`] with the great sword's reaction rows in every stance
    /// ([`crate::world::hit_reaction::test_support`]).
    fn reacting_fight() -> SimWorld {
        reacting_fight_at(MOB_X + 2.0)
    }

    /// [`reacting_fight`] with player 1 at `x`.
    fn reacting_fight_at(x: f32) -> SimWorld {
        let mut world = awake_fight_at(x);
        replace_combat_data(
            &mut world,
            Arc::new(crate::world::hit_reaction::test_support::with_reactions(
                test_data_of(crate::combat::test_support::test_source()),
            )),
        );
        world
    }

    /// A front hit of `power_level` that stuns for `hit_stun` frames.
    const fn shaking(power_level: u32, hit_stun: u32) -> Blow {
        Blow {
            power_level,
            hit_stun,
            ..blow(0.0, false)
        }
    }

    fn reaction_of(world: &mut SimWorld) -> Option<crate::world::hit_reaction::PlayerReaction> {
        reaction_of_player(world, 1)
    }

    #[test]
    fn a_stagger_refuses_the_attack_key_until_its_end_record() {
        // Retail newchar 2026-09-18 (own ledger, seqmine `attackseq3`), the great sword's `2960`
        // (`r_R2_F`) of a `HitStun` 18 hit at 87,406 ms: its state started in record 7682, the
        // presses of records 7688 and 7693 started nothing, and the press of its end record 7699
        // (536 ms after the hit) started the press start in 7700.
        const STUN: u32 = 18;
        const STARTED: u16 = 7682;
        const REFUSED: [u16; 2] = [7688, 7693];
        const END: u16 = 7699;
        const END_RECORD_MS: u64 = 536;
        let mut world = reacting_fight();
        let entity = world.player_by_number(1).expect("player");
        world.react_to_hit(entity, mob(), shaking(2, STUN), None, NOW);
        assert!(reaction_of(&mut world).is_some(), "a level 2 hit staggers");
        // The runner starts the reaction in the first record it reads after the hit: record 1.
        let record = |retail: u16| retail - STARTED + 1;
        let end = record(END);
        let presses = REFUSED.map(record);
        for counter in 1..=end + 1 {
            let key = match counter {
                _ if presses.contains(&counter) || counter == end => Key::Press,
                _ if presses.contains(&(counter - 1)) || counter == end + 1 => Key::Release,
                _ => Key::Hold,
            };
            key_input(
                &mut world,
                &connection(1),
                &message(counter, &[key]),
                NOW + END_RECORD_MS + records_ms(counter) - records_ms(end),
            );
            if presses.contains(&(counter - 1)) {
                assert!(world.player_swings.is_empty(), "a tap in the stagger");
            }
            if counter == end {
                assert_eq!(reaction_of(&mut world), None, "free at its end record");
            }
        }
        assert_eq!(
            world.player_swings.len(),
            1,
            "the press of the end record attacks"
        );
    }

    #[test]
    fn a_held_block_and_a_level_0_hit_shake_nothing_and_a_guard_break_and_level_4_do() {
        let mut world = reacting_fight();
        let entity = world.player_by_number(1).expect("player");
        world.react_to_hit(entity, mob(), shaking(2, 18), Some(Guard::Held), NOW);
        assert_eq!(reaction_of(&mut world), None, "a held block");
        world.react_to_hit(entity, mob(), shaking(0, 18), None, NOW);
        assert_eq!(
            reaction_of(&mut world),
            None,
            "level 0: the upper body only"
        );
        world.react_to_hit(entity, mob(), shaking(0, 18), Some(Guard::Broken), NOW);
        assert_eq!(
            reaction_of(&mut world).map(|reaction| reaction.free_ms - NOW),
            // `r_B0_Break`'s marker at 500 ms, less its end record.
            Some(500 - 2 * u64::from(INPUT_RECORD_MS)),
            "a guard break"
        );
        let mut world = reacting_fight();
        let entity = world.player_by_number(1).expect("player");
        world.react_to_hit(entity, mob(), shaking(4, 18), None, NOW);
        assert_eq!(
            reaction_of(&mut world).map(|reaction| reaction.free_ms - NOW),
            Some(1_667 - 2 * u64::from(INPUT_RECORD_MS)),
            "a knockdown holds to its marker"
        );
    }

    /// [`reacting_fight`] with player 1's starter weapon a great sword (`2H_Melee,Greatsword`) in
    /// the hand: the paper doll gives the tag state the weapon's tags only while it is out.
    fn greatsword_reacting_fight() -> SimWorld {
        const GREATSWORD: &str = "2H_Melee,Greatsword";
        let mut world = caster_with(
            MOB_X + 2.0,
            GREATSWORD,
            crate::combat::test_support::test_player_sequences(),
        );
        let data =
            crate::world::hit_reaction::test_support::with_reactions((*world.combat.data).clone());
        replace_combat_data(&mut world, Arc::new(data));
        let entity = world.by_connection[&connection(1)];
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        assert!(
            player
                .gear
                .as_mut()
                .expect("gear")
                .draw_to_attack(crate::world::tests::SERVER_TIME),
            "the great sword is drawn"
        );
        world
    }

    /// The great sword's front reaction of level 2 (`r_R2_F_2H_Melee_Greatsword`, newchar
    /// 2026-09-18 with the great sword drawn,
    /// [`crate::world::hit_reaction::test_support::greatsword`]).
    #[test]
    fn a_mob_hit_that_lands_staggers_and_its_reaction_goes_on_the_wire() {
        const AMOUNT: u32 = 40;
        const GREATSWORD_FRONT_REACTION: u64 = 2960;
        let mut world = greatsword_reacting_fight();
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, shaking(2, 18), NOW)
                .is_some()
        );
        assert!(reaction_of(&mut world).is_some(), "the landed hit staggers");
        let record = still_record(&world, 1);
        let state = own_states_after(&mut world, record, NOW + u64::from(INPUT_RECORD_MS))
            .into_iter()
            .find_map(|due| due.state)
            .expect("the reaction state");
        assert_eq!(
            (state.state, state.sequence),
            (Some(4), GREATSWORD_FRONT_REACTION)
        );
    }

    /// Live 2026-12-01 (VM): a stagger at 20:42:20 UTC, 57 minutes after the sim's start, of a
    /// player who had logged in long after that start: the server started no slayer state for
    /// the player's keys from then on (no move, no press start, no aim, no shot). The reaction's
    /// free time was written on the sim's clock and read on the player's own state clock, which
    /// counts from the player's first state.
    #[test]
    fn a_stagger_frees_the_keys_of_a_player_who_came_long_after_the_sim_started() {
        const AMOUNT: u32 = 40;
        const REACTION_STATE: u64 = 4;
        /// The records 3 s after the hit at the client's pace, one each record time (30 Hz):
        /// past the reaction's free time (767 ms) and its end. The script runner counts the
        /// reaction's time by the records' frame times.
        const LATER_RECORDS: u16 = 90;
        const FIRST: u16 = 50;
        const RECORDS: u16 = 6;
        /// The keys after the reaction: a press, its release, then the key up.
        const AFTER: [Key; 6] = [
            Key::Press,
            Key::Release,
            Key::Hold,
            Key::Hold,
            Key::Hold,
            Key::Hold,
        ];
        let mut world = reacting_fight();
        let server_time = |now: u64| crate::world::tests::SERVER_TIME + (now - NOW);
        let hit_ms = NOW + LONG_AFTER_MS;
        world.tick(hit_ms, server_time(hit_ms)).expect("tick");
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, shaking(2, 18), hit_ms)
                .is_some()
        );
        let entity = world.player_by_number(1).expect("player");
        let played = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.slayer.played().0)
        };
        let send = |world: &mut SimWorld, index: u16, key: Key| {
            let at = hit_ms + u64::from(index + 1) * u64::from(INPUT_RECORD_MS);
            let _ = world.move_from_input(&connection(1), &message(FIRST + index, &[key]), at);
            world.tick(at, server_time(at)).expect("tick");
        };
        for index in 0..RECORDS {
            send(&mut world, index, Key::Hold);
        }
        assert_eq!(played(&world), Some(REACTION_STATE), "the reaction plays");
        for index in RECORDS..LATER_RECORDS {
            send(&mut world, index, Key::Hold);
        }
        for (index, key) in (LATER_RECORDS..).zip(AFTER) {
            send(&mut world, index, key);
        }
        assert_ne!(
            played(&world),
            Some(REACTION_STATE),
            "the press after the reaction starts its own state"
        );
    }

    /// Player 1's input record `number` of a still client: the at-rest inputs of every retail
    /// record, its camera behind the body.
    fn still_record(world: &SimWorld, number: u16) -> InputRecord {
        let entity = world.by_connection[&connection(1)];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let level = nw_messages::LookDir {
            yaw: 0.0,
            pitch: 0.0,
        };
        camera_record(number, at, level, [0.0; 2], &standing(), &standing())
    }

    /// The own states player 1's client gets for `record`, read at `at_ms`, and the tick then:
    /// the server reads the record as an input message's ([`SimWorld::client_input`]: the
    /// script runner steps in the move, then the attack keys count), and the tick sends.
    fn own_states_after(
        world: &mut SimWorld,
        record: InputRecord,
        at_ms: u64,
    ) -> Vec<super::super::slayer::SlayerDue> {
        let entity = world.player_by_number(1).expect("player");
        let records = [record];
        let _ = world.move_from_input(&connection(1), &records, at_ms);
        let _ = world.attack_input(&connection(1), &records, at_ms);
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .slayer
            .keep_sent();
        tick(world, at_ms);
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .slayer
            .take_sent()
    }

    /// The fourth slot (state, start, sequence) of player 1's own states after its still record
    /// `number` of the retail client's frame time, read at `at_ms`, and the tick then; the
    /// default when no state sets it. The script runner counts a fragment's time by the records'
    /// frame times ([`nw_sim_core::cage_runner::RunnerState::now_ms`]): the client sends one
    /// record a frame, 30 a second.
    fn fourth_slot(world: &mut SimWorld, number: u16, at_ms: u64) -> nw_messages::SlotChange {
        const CLIENT_FRAME_S: f32 = 1.0 / 30.0;
        let mut record = still_record(world, number);
        record.bit_5 = Some(CLIENT_FRAME_S);
        own_states_after(world, record, at_ms)
            .into_iter()
            .rev()
            .find_map(|due| due.slots)
            .map(|slots| slots.fourth)
            .unwrap_or_default()
    }

    #[test]
    fn a_level_0_hit_shakes_the_upper_body_in_the_fourth_slot_and_holds_nothing() {
        // Retail newchar 2026-09-18 at 94.211 s: `22=20 23=0851 24=b533` (3317) in the next own
        // state, `22=00 23=0861 24=00` 16 records later (`unarmed_r0_f`, 567 ms).
        const AMOUNT: u32 = 40;
        const SHAKE: u64 = 3317;
        /// Records from the shake's start record to its clear's (`23=0851` to `23=0861`).
        const END_RECORDS: u16 = 16;
        /// Far from the mob: its own attacks do not reach the player while the shake plays
        /// (two metres away it hits again 16 records later, from the side, and that hit starts
        /// a second shake, `r_R0_L`; retail took no second hit there).
        const AWAY_M: f32 = 12.0;
        let mut world = reacting_fight_at(MOB_X + AWAY_M);
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, shaking(0, 0), NOW)
                .is_some()
        );
        assert!(reaction_of(&mut world).is_none(), "no full-body reaction");
        // The records come at retail's pace, one each record time from the hit on: the runner
        // counts the shake's time by their frame times.
        let record_ms = u64::from(INPUT_RECORD_MS);
        let start = fourth_slot(&mut world, 1, NOW + record_ms);
        let own_number = |counter| {
            crate::world::members::own_state_counter(
                crate::world::tests::TEST_OWN_STATE_LEAD,
                counter,
            )
        };
        assert_eq!(
            (start.state, start.started, start.sequence),
            (Some(0x20), Some(own_number(1)), Some(SHAKE))
        );
        let clear = (2..=1 + 2 * END_RECORDS).find_map(|number| {
            let fourth = fourth_slot(&mut world, number, NOW + u64::from(number) * record_ms);
            (fourth.state == Some(0)).then_some((number, fourth.started, fourth.sequence))
        });
        let end = 1 + END_RECORDS;
        assert_eq!(clear, Some((end, Some(own_number(end)), Some(0))));
    }

    #[test]
    fn a_held_block_shakes_the_upper_body_with_the_blocks_entry() {
        // Retail newchar 2026-09-18 at 414.090 s: the great sword's blocked hit, `24=aa1d` (1898,
        // `grtswrd_b0_f`, the block shake `r_B0` of the drawn great sword).
        const BLOCK_STAMINA: f32 = 16.5;
        const AMOUNT: u32 = 40;
        const BLOCK_SHAKE: u64 = 1898;
        let mut world = greatsword_reacting_fight();
        let block = |world: &SimWorld, number, phase: Key| {
            let mut record = still_record(world, number);
            record.slots = block_key(number, InputDevice::Keys, phase).slots;
            record
        };
        let first = block(&world, 1, Key::Press);
        let _ = own_states_after(&mut world, first, NOW);
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, blow(BLOCK_STAMINA, false), NOW)
                .is_none(),
            "the block takes the whole hit"
        );
        assert!(reaction_of(&mut world).is_none());
        let held = block(&world, 2, Key::Held);
        let start = own_states_after(&mut world, held, NOW + u64::from(INPUT_RECORD_MS))
            .into_iter()
            .rev()
            .find_map(|due| due.slots)
            .map(|slots| slots.fourth)
            .unwrap_or_default();
        assert_eq!(start.sequence, Some(BLOCK_SHAKE));
    }

    #[test]
    fn a_dodge_breaks_a_reaction_out_once_the_count_reached_two_and_resets_it() {
        const AMOUNT: u32 = 10;
        let breaking = Blow {
            breakout: 1.0,
            ..shaking(2, 18)
        };
        let mut world = reacting_fight();
        world.remote_mob_hit(1, mob(), AMOUNT, breaking, NOW);
        world.attack_input(&connection(1), &[dodge_record(Key::Press)], NOW + TICK_MS);
        assert!(
            reaction_of(&mut world).is_some(),
            "a count of 1 holds the dodge"
        );
        world.attack_input(
            &connection(1),
            &[dodge_record(Key::Release)],
            NOW + 2 * TICK_MS,
        );
        world.remote_mob_hit(1, mob(), AMOUNT, breaking, NOW + 3 * TICK_MS);
        world.attack_input(
            &connection(1),
            &[dodge_record(Key::Press)],
            NOW + 4 * TICK_MS,
        );
        assert!(
            reaction_of(&mut world).is_none(),
            "a count of 2 lets the dodge break out"
        );
        let entity = world.player_by_number(1).expect("player");
        assert_eq!(
            world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .reaction_count,
            crate::world::hit_reaction::ReactionCount::NONE,
            "the dodge resets the count"
        );
    }

    #[test]
    fn a_mob_hit_from_another_sim_takes_the_block_here() {
        const BLOCK_STAMINA: f32 = 16.5;
        const AMOUNT: u32 = 40;
        let mut world = fight();
        world.attack_input(&connection(1), &[block_held()], NOW);
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, blow(BLOCK_STAMINA, false), NOW)
                .is_none(),
            "a blocked hit takes no health"
        );
        assert_eq!(health_of(&mut world, 1).current(), TEST_PLAYER_HEALTH);
        assert!((player_stamina(&mut world, 1) - (100.0 - BLOCK_STAMINA)).abs() < 0.01);
        world.attack_input(&connection(1), &[InputRecord::default()], NOW + TICK_MS);
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, blow(BLOCK_STAMINA, false), NOW + TICK_MS)
                .is_some(),
            "an open player takes it"
        );
        assert_eq!(
            health_of(&mut world, 1).current(),
            TEST_PLAYER_HEALTH - AMOUNT
        );
    }

    fn player_stamina(world: &mut SimWorld, number: u64) -> f32 {
        let entity = world.player_by_number(number).expect("player");
        world
            .world
            .get::<Player>(entity)
            .expect("player")
            .stamina
            .current()
    }

    #[test]
    fn a_block_without_stamina_lets_the_hit_through() {
        let mut world = fight();
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .blocked_hit(LETHAL as f32);
        let blocking = block_held();
        world.attack_input(&connection(1), &[blocking], NOW);
        let mut now = NOW;
        while now < NOW + LONG_AFTER_MS {
            let output = tick(&mut world, now);
            let messages = messages_to(&output.messages, 1);
            assert!(
                !messages.contains(&ServerMessage::MeleeHit(MeleeHitMsg::on(1, true))),
                "no block at 0 stamina"
            );
            if !output.mob_hits.is_empty() {
                assert!(health_of(&mut world, 1).current() < TEST_PLAYER_HEALTH);
                return;
            }
            now += TICK_MS;
        }
        panic!("the mob never hit");
    }

    /// The starter mystic's chest (`HeavyChest_Balanced`: 0.35 of a set).
    const CHEST: &str = "MysticArchetypeChest";
    const CHEST_STATS: &str = "HeavyChest_Balanced";
    /// The chest's physical and elemental set scales.
    const SET_SCALE: f64 = 0.874_996_5;
    const ELEMENTAL_SCALE: f64 = 0.5;
    /// The gear score of the starter kit's armor and of the level 1 mob.
    const KIT_GEAR_SCORE: u32 = 75;
    const MOB_GEAR_SCORE: u32 = 50;

    /// The fight world with player 1 in the starter kit, whose chest is [`CHEST_STATS`], against
    /// mobs of gear score [`MOB_GEAR_SCORE`]; the player's entity.
    fn armored_fight() -> (SimWorld, Entity) {
        let mut source = crate::combat::test_support::test_source();
        source.levels[0].1.gear_score = MOB_GEAR_SCORE;
        source
            .item_stats
            .push((CHEST.to_owned(), CHEST_STATS.to_owned()));
        let chest = nw_content::combat::ArmorRow {
            rating_share: 0.35,
            physical_scale: SET_SCALE,
            elemental_scale: ELEMENTAL_SCALE,
        };
        source.armors.push((CHEST_STATS.to_owned(), chest));
        let mut world = fight();
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(test_data_of(source)),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = gear::tests::starter_gear();
        (world, entity)
    }

    /// A player's worn armor rates by its pieces (`ArmorItemDefinitions` of the kit chest,
    /// `HeavyChest_Balanced`: 0.35 of a set, physical scale 0.875) against the mob's level gear
    /// score (retail level 1: 50), physical and elemental apart; without the chest it takes
    /// nothing off.
    #[test]
    fn worn_armor_takes_its_share_of_a_mob_hit() {
        let (mut world, entity) = armored_fight();
        let against = |scale: f64| {
            let armor = 0.35 * scale * armor_rating(KIT_GEAR_SCORE);
            armor_share(armor, MOB_GEAR_SCORE)
        };
        let physical = world.worn_armor_share(1, mob(), DamageCategory::Physical);
        assert!((physical - against(SET_SCALE)).abs() < 1e-9, "{physical}");
        let elemental = world.worn_armor_share(1, mob(), DamageCategory::Elemental);
        assert!((elemental - against(ELEMENTAL_SCALE)).abs() < 1e-9);
        world.world.get_mut::<Player>(entity).expect("player").gear = None;
        assert_eq!(
            world.worn_armor_share(1, mob(), DamageCategory::Physical),
            0.0
        );
    }

    /// A shield worn in the off-hand slot rates with the armor, sheathed on the back as in the
    /// hand (`WeaponItemDefinitions` `1hShieldAT2`: 0.25 of a set, set scales 0.055).
    #[test]
    fn a_worn_shield_rates_with_the_armor_on_the_back() {
        const SHIELD: &str = "1hShieldAT2";
        const SHIELD_SHARE: f64 = 0.25;
        const SHIELD_SCALE: f64 = 0.055;
        let mut source = crate::combat::test_support::test_source();
        source.levels[0].1.gear_score = MOB_GEAR_SCORE;
        source
            .item_stats
            .push((SHIELD.to_owned(), SHIELD.to_owned()));
        source.armors.push((
            SHIELD.to_owned(),
            nw_content::combat::ArmorRow {
                rating_share: SHIELD_SHARE,
                physical_scale: SHIELD_SCALE,
                elemental_scale: SHIELD_SCALE,
            },
        ));
        let mut world = fight();
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(test_data_of(source)),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        let kits = gear::tests::kits_with(&[(SHIELD, "Weapon+EquippableOffHand+Shield")]);
        let mut gear = Gear::starter(&kits, gear::tests::CHARACTER, Some(gear::tests::BACKSTORY))
            .expect("kit");
        assert!(gear.add(kits.item(SHIELD).expect("shield"), 1, ItemReason::GmGive));
        gear.equip(
            gear.bag_slot_of(SHIELD).expect("in the bag"),
            slot::OFF_HAND_OPTION_1,
            1,
            gear::instance_id(gear::tests::CHARACTER, SHIELD),
            gear::tests::none_disabled,
        )
        .expect("worn");
        assert_eq!(gear.hands().off_hand, None, "on the back");
        let gear_score = gear
            .visible_items()
            .iter()
            .find(|item| item.slot == slot::OFF_HAND_OPTION_1)
            .and_then(|item| item.item)
            .expect("the shield")
            .gear_score;
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Some(gear);
        let armor = SHIELD_SHARE * SHIELD_SCALE * armor_rating(gear_score);
        let share = world.worn_armor_share(1, mob(), DamageCategory::Physical);
        assert!(share > 0.0, "the shield rates");
        assert!(
            (share - armor_share(armor, MOB_GEAR_SCORE)).abs() < 1e-9,
            "{share}"
        );
    }

    /// A siege area's hit on a player takes the worn armor's share against its row's category
    /// off and carries its row's damage type and the share kept in the 3601 (a T1 barrel's
    /// `FireBarrelDropper_DoT`: `Fire`, elemental, 1,200 x 1.325); a mob takes it whole.
    #[test]
    fn a_siege_area_hit_on_a_player_takes_its_row_type_and_the_armor_share() {
        const FIRE_TAG: u8 = 9;
        const BARREL_COEFFICIENT: f64 = 1.325;
        // A tenth of the barrel's hit: the test player and the test mob hold about 1,000 health.
        const BARREL_HEALTH: f64 = 1_200.0 * BARREL_COEFFICIENT / 10.0;
        let (mut world, _) = armored_fight();
        let mut row = crate::combat::test_support::test_source().attacks[0].clone();
        row.damage_type = Some(FIRE_TAG);
        row.category = DamageCategory::Elemental;
        row.coefficient = BARREL_COEFFICIENT;
        row.affix = None;
        let style = MobHitStyle::of_area(&row);
        let kept = 1.0 - world.worn_armor_share(1, mob(), DamageCategory::Elemental);
        assert!(kept < 1.0, "the chest takes a share: {kept}");
        let expected = (BARREL_HEALTH * kept).round() as u32;
        world.take_messages();
        assert_eq!(
            world.area_hit(1, mob(), BARREL_HEALTH, Some(&style), NOW),
            Some(AttackOutcome::Hit {
                target: 1,
                amount: expected
            })
        );
        let damage: Vec<OnDamageMsg> = messages_to(&world.take_messages(), 1)
            .into_iter()
            .filter_map(|message| match message {
                ServerMessage::OnDamage(damage) => Some(damage),
                _ => None,
            })
            .collect();
        assert_eq!(damage.len(), 1, "{damage:?}");
        let item = &damage[0].items[0];
        assert_eq!(item.tag, FIRE_TAG, "the row's damage type");
        assert!((item.amount - amount(expected)).abs() < f32::EPSILON);
        assert!(
            (f64::from(item.scale) - kept).abs() < 1e-6,
            "the share kept"
        );
        let before = mob_health(&mut world).current();
        world.area_hit(mob(), 1, BARREL_HEALTH, Some(&style), NOW);
        assert_eq!(
            before - mob_health(&mut world).current(),
            BARREL_HEALTH.round() as u32,
            "a mob takes it whole"
        );
    }

    #[test]
    fn a_paced_swing_lands_after_its_hit_delay() {
        const DELAY_MS: u64 = 456;
        let mut world = fight();
        let pace = crate::mobs::Pace {
            attack_factor: 1.0,
            swing_gap_ms: (2_500, 4_000),
            speed_mps: 5.5,
            hit_delay_ms: DELAY_MS,
            attack: BOSS_ATTACK,
            gait: nw_sim_core::Gait {
                swing_start_m: 3.0,
                run_beyond_m: 3.0,
                walk_speed_mps: 5.5,
            },
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: crate::mobs::DEFAULT_MOB_CAPSULE,
            reach: None,
            moves: &[],
            phase_two: None,
        };
        let mob = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, Some(pace), None, NOW)
            .expect("rows");
        let swing = MobAttackIntent {
            mob,
            target: 1,
            target_at: Position {
                x: MOB_X + 2.0,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: None,
        };
        assert!(
            world
                .swings_landing(vec![swing.clone()], NOW, SERVER_TIME)
                .is_empty()
        );
        assert!(
            world
                .swings_landing(Vec::new(), NOW + DELAY_MS - 1, SERVER_TIME)
                .is_empty()
        );
        assert_eq!(
            world.swings_landing(Vec::new(), NOW + DELAY_MS, SERVER_TIME),
            [(swing, None)]
        );
        assert!(
            world
                .swings_landing(Vec::new(), NOW + DELAY_MS + 1, SERVER_TIME)
                .is_empty(),
            "once"
        );
    }

    /// A strike of the test tree's damage row (`mob_ai::test_support`) with a reach that lunges
    /// up to 2 m; its shape reaches 0.8 m in front of the body.
    fn test_strike() -> crate::mob_ai::Strike {
        use crate::mob_ai::test_support::{TEST_MOB_ROW, TEST_MOB_TABLE};
        const SHAPE_REACH_M: f32 = 0.8;
        const LUNGE_M: f32 = 2.0;
        crate::mob_ai::Strike {
            table: TEST_MOB_TABLE.to_owned(),
            row: TEST_MOB_ROW.to_owned(),
            weapon: None,
            reach: MobReach {
                lunge_max_m: LUNGE_M,
                lunge_turn_rad: std::f32::consts::PI,
                reach_m: SHAPE_REACH_M,
            },
            ranged: None,
            open_until_ms: None,
            hit: None,
        }
    }

    #[test]
    fn a_swing_at_a_player_out_of_reach_misses() {
        let mut world = fight();
        join(&mut world, 2, MOB_X + 10.0);
        let swing = |target, x| MobAttackIntent {
            mob: mob(),
            target,
            target_at: Position {
                x,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: Some(test_strike()),
        };
        assert!(
            world
                .mob_hits(vec![(swing(2, MOB_X + 10.0), None)], NOW)
                .is_empty(),
            "10 m away"
        );
        assert!(messages_to(&world.take_messages(), 2).is_empty());
        assert_eq!(
            world
                .mob_hits(vec![(swing(1, MOB_X + 2.0), None)], NOW)
                .len(),
            1,
            "2 m away"
        );
    }

    /// The damage windows of one swing with one `DamageKey` are one hit: the two `atk1` capsules
    /// of a thunderous phantom's stab hit a player once (live 2026-12-11 21:35: twice in one
    /// tick). Another key of the swing hits again, and so does the next swing.
    #[test]
    fn a_swing_lands_one_hit_per_damage_key_on_a_target() {
        let mut world = fight();
        let window = |swing, key: &str| MobAttackIntent {
            mob: mob(),
            target: 1,
            target_at: Position {
                x: MOB_X + 2.0,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: Some(crate::mob_ai::Strike {
                hit: Some(crate::mob_ai::SwingHit {
                    swing,
                    key: key.to_owned(),
                }),
                ..test_strike()
            }),
        };
        let both = vec![(window(1, "atk1"), None), (window(1, "atk1"), None)];
        assert_eq!(
            world.mob_hits(both, NOW).len(),
            1,
            "the two windows hit once"
        );
        assert!(
            world
                .mob_hits(vec![(window(1, "atk1"), None)], NOW)
                .is_empty(),
            "nor later in the swing"
        );
        assert_eq!(
            world.mob_hits(vec![(window(1, "atk2"), None)], NOW).len(),
            1,
            "another key"
        );
        assert_eq!(
            world.mob_hits(vec![(window(2, "atk1"), None)], NOW).len(),
            1,
            "the next swing"
        );
    }

    /// A mob's structure attack on a supply of the Preiddeu Farms defence takes the supply's
    /// health by the mob's hit after the armor of the supply's vitals level (Inferred; the test
    /// level has no armor), it hits no player, and a broken supply takes no more hits.
    #[test]
    fn a_mob_s_swing_at_a_defended_object_takes_its_health_until_it_breaks() {
        use crate::world::encounter_roots::tests::{
            SUPPLY_HEALTH, SUPPLY_LEVEL, SUPPLY_SLICE, supply_table,
        };
        let mut world = fight();
        let mut source = crate::combat::test_support::test_source();
        let level = source.levels[0].1;
        source.levels.push((SUPPLY_LEVEL, level));
        replace_combat_data(
            &mut world,
            Arc::new(crate::combat::test_support::with_runner_tables(
                CombatData::build(source, &CombatRows::default()).expect("rows"),
            )),
        );
        world.encounter_objects = EncounterObjects::build(&supply_table());
        let at = [MOB_X + 1.0, 10.0, 50.0];
        let supply = world
            .encounter_objects
            .spawn(SUPPLY_SLICE, at, 0.0)
            .expect("supply");
        let swing = MobAttackIntent {
            mob: mob(),
            target: supply,
            target_at: Position {
                x: at[0],
                y: at[1],
                z: at[2],
            },
            mob_move: None,
            strike: Some(test_strike()),
        };
        let style = world.mob_hit_style(&swing, None, None);
        let (amount, _) = world
            .mob_hit_through(&swing, &style, 0.0)
            .expect("the mob's hit");
        assert!(amount > 0);
        assert!(
            world.mob_hits(vec![(swing.clone(), None)], NOW).is_empty(),
            "no player takes it"
        );
        assert_eq!(
            world.encounter_objects.defended_health(supply),
            Some(SUPPLY_HEALTH - amount)
        );
        let mut swings = 1;
        while world.encounter_objects.defended_place(supply).is_some() {
            world.mob_hits(vec![(swing.clone(), None)], NOW);
            swings += 1;
            assert!(swings <= SUPPLY_HEALTH / amount + 1, "it breaks");
        }
        assert_eq!(world.encounter_objects.defended_health(supply), Some(0));
        world.mob_hits(vec![(swing, None)], NOW);
        assert_eq!(world.encounter_objects.defended_health(supply), Some(0));
        assert!(
            world.encounter_objects.stands(supply),
            "it stands for its delay"
        );
    }

    #[test]
    fn a_swing_reaches_a_player_who_comes_in_reach_while_its_window_is_open() {
        const OPEN_MS: u64 = 400;
        const TICK_MS: u64 = 33;
        let swing = |x| MobAttackIntent {
            mob: mob(),
            target: 1,
            target_at: Position {
                x,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: Some(crate::mob_ai::Strike {
                open_until_ms: Some(NOW + OPEN_MS),
                ..test_strike()
            }),
        };
        // The window closes before the player is in reach: one miss.
        let mut late = fight();
        join(&mut late, 2, MOB_X + 10.0);
        let far = MobAttackIntent {
            target: 2,
            ..swing(MOB_X + 10.0)
        };
        assert!(
            late.mob_hits(vec![(far, None)], NOW).is_empty(),
            "10 m away"
        );
        assert_eq!(
            late.open_swings.len(),
            1,
            "it waits while the window is open"
        );
        assert!(late.mob_hits(Vec::new(), NOW + OPEN_MS).is_empty());
        assert!(late.open_swings.is_empty(), "the window closed");
        // The same swing judged again in its window, with the target in reach then.
        let mut world = fight();
        let waiting = OpenMobSwing {
            swing: swing(MOB_X + 2.0),
            hit: None,
            since_ms: world.server_ms,
        };
        world.open_swings.push(waiting);
        assert_eq!(
            world.mob_hits(Vec::new(), NOW + TICK_MS).len(),
            1,
            "2 m away"
        );
        assert!(world.open_swings.is_empty(), "it hits once");
    }

    #[test]
    fn a_mob_with_a_reach_lunges_to_the_player_and_hits() {
        const REACH: crate::mobs::MobReach = crate::mobs::MobReach {
            lunge_max_m: 2.0,
            lunge_turn_rad: std::f32::consts::FRAC_PI_4,
            reach_m: 1.4,
        };
        let pace = crate::mobs::Pace {
            attack_factor: 1.0,
            swing_gap_ms: (2_500, 4_000),
            speed_mps: 5.5,
            hit_delay_ms: 0,
            attack: BOSS_ATTACK,
            gait: nw_sim_core::Gait {
                swing_start_m: 3.0,
                run_beyond_m: 3.0,
                walk_speed_mps: 5.5,
            },
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: crate::mobs::DEFAULT_MOB_CAPSULE,
            reach: Some(REACH),
            moves: &[],
            phase_two: None,
        };
        // Player 1 stands 3 m east of the paced mob: out of its 1.4 m reach until it lunges.
        let mut world = fight_at(MOB_X + 3.0);
        let mob = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, Some(pace), None, NOW)
            .expect("rows");
        let at = |x| Position {
            x,
            y: 10.0,
            z: 50.0,
        };
        let swing = |aimed_x| MobAttackIntent {
            mob,
            target: 1,
            target_at: at(aimed_x),
            mob_move: None,
            strike: None,
        };
        assert_eq!(
            world.mob_hits(vec![(swing(MOB_X + 3.0), None)], NOW).len(),
            1
        );
        // It lunges until a gap is left between the bodies: 0.5 + 0.4 + the gap.
        let stop_m = crate::mobs::DEFAULT_MOB_CAPSULE.radius_m
            + crate::world::hit_shape::PLAYER_CAPSULE.radius_m
            + LUNGE_GAP_M;
        let lunged = world.mobs.get_mut(mob).expect("mob").position;
        assert!((at(MOB_X + 3.0).horizontal_distance(lunged) - stop_m).abs() < 1e-3);
        // Already there, it stays: it never steps into the player.
        assert_eq!(
            world.mob_hits(vec![(swing(MOB_X + 3.0), None)], NOW).len(),
            1
        );
        let again = world.mobs.get_mut(mob).expect("mob").position;
        assert!((at(MOB_X + 3.0).horizontal_distance(again) - stop_m).abs() < 1e-3);
        // Aimed west of itself, the player east is beyond its lunge turn and behind its wedge.
        assert!(
            world
                .mob_hits(vec![(swing(MOB_X - 10.0), None)], NOW)
                .is_empty()
        );
    }

    #[test]
    fn a_swing_into_a_dodge_roll_misses() {
        let mut world = fight();
        let dodge = dodge_record(Key::Press);
        let mut now = NOW;
        assert!(
            world
                .attack_input(&connection(1), std::slice::from_ref(&dodge), now)
                .is_empty()
        );
        let [_, invulnerable_until] = sword().dodge_invulnerable_ms.expect("a roll");
        while now < NOW + invulnerable_until {
            let output = tick(&mut world, now);
            assert!(output.mob_hits.is_empty(), "a hit landed in the roll");
            assert!(
                messages_to(&output.messages, 1)
                    .iter()
                    .all(|message| !matches!(message, ServerMessage::MeleeHit(_)))
            );
            now += TICK_MS;
        }
        // Holding the key does not roll again; only a new press does.
        assert!(world.attack_input(&connection(1), &[dodge], now).is_empty());
        while now < NOW + LONG_AFTER_MS {
            if !tick(&mut world, now).mob_hits.is_empty() {
                return;
            }
            now += TICK_MS;
        }
        panic!("the mob never hit after the roll");
    }

    /// Retail's sword light attack (`player_sword.adb`, `1H_Melee+Sword` `Attack_Primary`):
    /// `CanDodgeCancel` 0-200 ms and from 500 ms, `CanDodgeBuffer` between.
    fn sword_light_playing(started_ms: u64) -> PlayingAttack {
        PlayingAttack {
            started_ms,
            length_ms: 1_420,
            dodge_cancel_ms: Some(vec![[0, 200], [500, 1_420]]),
            block_disabled_ms: vec![[200, 533]],
            grit: Vec::new(),
        }
    }

    /// An input record of a keyboard player that does `phase` with the dodge key.
    fn dodge_record(phase: Key) -> InputRecord {
        key_record(ClientKey::Dodge, phase)
    }

    fn stamina_of(world: &mut SimWorld) -> f32 {
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get::<Player>(entity)
            .expect("player")
            .stamina
            .current()
    }

    #[test]
    fn a_dodge_drops_the_buffered_step_of_the_attack_key() {
        const BUFFERED_START_MS: u64 = 400;
        const DUE_RECORD: u16 = 13;
        let mut world = fight();
        let entity = world.player_by_number(1).expect("player");
        let buffered = KeyAttack {
            step: 1,
            kind: AttackKind::Light,
            started_ms: NOW + BUFFERED_START_MS,
            pressed_ms: NOW,
        };
        world.world.get_mut::<Vitals>(entity).expect("vitals").keys = AttackKeys {
            queued: Some(QueuedStep {
                attack: buffered,
                due: DUE_RECORD,
                continues_combo: true,
            }),
            ..AttackKeys::NONE
        };
        let full = stamina_of(&mut world);
        world.attack_input(&connection(1), &[dodge_record(Key::Press)], NOW);
        assert!(stamina_of(&mut world) < full, "rolled");
        assert_eq!(
            world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .keys
                .queued,
            None,
            "the dodge cleared the attack inputs"
        );
    }

    #[test]
    fn a_dodge_in_an_attack_waits_for_its_cancel_window_held_or_let_go_within_its_buffer() {
        let mut world = fight();
        let entity = world.player_by_number(1).expect("player");
        let attack_at = |world: &mut SimWorld, started_ms: u64| {
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .attack_playing = Some(sword_light_playing(started_ms));
        };
        attack_at(&mut world, NOW);
        let full = stamina_of(&mut world);
        world.attack_input(&connection(1), &[dodge_record(Key::Press)], NOW + 300);
        assert!(
            (stamina_of(&mut world) - full).abs() < f32::EPSILON,
            "waits"
        );
        // Dodge study 2026-11-29: 947 retail presses let go before the window rolled there.
        world.attack_input(&connection(1), &[dodge_record(Key::Release)], NOW + 400);
        assert!(
            (stamina_of(&mut world) - full).abs() < f32::EPSILON,
            "still waits"
        );
        world.attack_input(&connection(1), &[dodge_record(Key::Hold)], NOW + 520);
        assert!(
            stamina_of(&mut world) < full,
            "let go: rolled at the window"
        );
        // Held into the window, it rolls there.
        let rolled = stamina_of(&mut world);
        attack_at(&mut world, NOW + 2_000);
        world.attack_input(&connection(1), &[dodge_record(Key::Press)], NOW + 2_300);
        world.attack_input(&connection(1), &[dodge_record(Key::Held)], NOW + 2_520);
        assert!(stamina_of(&mut world) < rolled, "rolled at the window");
        // Let go and no window within the buffer: the press is gone.
        let rolled = stamina_of(&mut world);
        attack_at(&mut world, NOW + 4_000);
        world.attack_input(&connection(1), &[dodge_record(Key::Release)], NOW + 4_200);
        world.attack_input(&connection(1), &[dodge_record(Key::Press)], NOW + 4_210);
        world.attack_input(&connection(1), &[dodge_record(Key::Release)], NOW + 4_250);
        attack_at(&mut world, NOW + 4_210 + DODGE_BUFFER_MS);
        world.attack_input(
            &connection(1),
            &[dodge_record(Key::Hold)],
            NOW + 4_510 + DODGE_BUFFER_MS,
        );
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .attack_playing = None;
        world.attack_input(
            &connection(1),
            &[dodge_record(Key::Hold)],
            NOW + 4_600 + DODGE_BUFFER_MS,
        );
        assert!(
            (stamina_of(&mut world) - rolled).abs() < f32::EPSILON,
            "past the buffer: no roll"
        );
    }

    #[test]
    fn a_stunned_player_cannot_block_or_dodge_and_a_rooted_one_only_blocks() {
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        const STUN: &str = "AI_Stun_2sec";
        const ROOT: &str = "AI_Isabella_Solo_Root";
        let mut world = fight();
        let mut content = (*world.content).clone();
        let control = |control: Control, id: &str| EffectSourceRow {
            status_id: id.to_owned(),
            control,
            ..EffectSourceRow::default()
        };
        content.status_effects = StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                control(
                    Control {
                        stunned: true,
                        ..Control::default()
                    },
                    STUN,
                ),
                control(
                    Control {
                        no_dodge: true,
                        ..Control::default()
                    },
                    ROOT,
                ),
            ],
            damage_types: Vec::new(),
            hit_effects: Vec::new(),
        });
        world.content = Arc::new(content);
        let rules = world.content.status_effects.clone();
        let entity = world.player_by_number(1).expect("player");
        let hold = |world: &mut SimWorld, id: &str, held: bool| {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let crc = rules.by_id(id).expect("rule").crc;
            if held {
                assert!(player.status_effects.add_by_id(&rules, id, 1.0, 1, NOW));
            } else {
                player.status_effects.remove(crc);
            }
        };
        let vitals = |world: &mut SimWorld| *world.world.get::<Vitals>(entity).expect("vitals");
        hold(&mut world, STUN, true);
        let full = stamina_of(&mut world);
        world.attack_input(&connection(1), &[block_held()], NOW);
        assert!(
            !vitals(&mut world).blocking(),
            "a stun keeps the block down"
        );
        world.attack_input(&connection(1), &[dodge_record(Key::Press)], NOW + TICK_MS);
        assert!(
            (stamina_of(&mut world) - full).abs() < f32::EPSILON,
            "no dodge"
        );
        hold(&mut world, STUN, false);
        hold(&mut world, ROOT, true);
        world.attack_input(&connection(1), &[InputRecord::default()], NOW + 2 * TICK_MS);
        world.attack_input(&connection(1), &[block_held()], NOW + 3 * TICK_MS);
        assert!(vitals(&mut world).blocking(), "a root lets the block up");
        world.attack_input(
            &connection(1),
            &[dodge_record(Key::Press)],
            NOW + 4 * TICK_MS,
        );
        assert!(
            (stamina_of(&mut world) - full).abs() < f32::EPSILON,
            "but no dodge"
        );
        hold(&mut world, ROOT, false);
        world.attack_input(
            &connection(1),
            &[dodge_record(Key::Release)],
            NOW + 5 * TICK_MS,
        );
        world.attack_input(
            &connection(1),
            &[dodge_record(Key::Press)],
            NOW + 6 * TICK_MS,
        );
        assert!(stamina_of(&mut world) < full, "free again: it rolls");
    }

    #[test]
    fn a_dodge_is_free_in_the_cancel_windows_and_after_the_attack() {
        let playing = sword_light_playing(NOW);
        // Retail: taken at 17, 566 and 1182 ms.
        for elapsed in [17, 566, 1_182, 1_500] {
            assert!(playing.dodge_free(NOW + elapsed), "{elapsed} ms");
        }
        for elapsed in [252, 400, 414] {
            assert!(!playing.dodge_free(NOW + elapsed), "{elapsed} ms");
        }
        let unmarked = PlayingAttack {
            dodge_cancel_ms: None,
            ..sword_light_playing(NOW)
        };
        assert!(unmarked.dodge_free(NOW + 300));
        // The sword light attack's `BlockDisabled` is 200-533 ms.
        assert!(!playing.block_disabled(NOW + 150));
        assert!(playing.block_disabled(NOW + 300));
        assert!(!playing.block_disabled(NOW + 533));
    }

    #[test]
    fn a_mob_hit_sends_the_player_a_3601() {
        let mut world = fight();
        let mut now = NOW;
        loop {
            let output = tick(&mut world, now);
            if let Some(AttackOutcome::Hit {
                target,
                amount: hit,
            }) = output.mob_hits.first()
            {
                assert_eq!(*target, 1);
                let messages = messages_to(&output.messages, 1);
                assert!(
                    messages.iter().any(|message| matches!(
                        message,
                        ServerMessage::OnDamage(damage)
                            if damage.items[0].amount == amount(*hit)
                                && damage.u64_c == nw_messages::facet_entity(mob())
                    )),
                    "{messages:?}"
                );
                assert!(
                    messages
                        .iter()
                        .all(|message| !matches!(message, ServerMessage::MeleeHit(_))),
                    "retail sends no 2218 in the open world: {messages:?}"
                );
                return;
            }
            now += TICK_MS;
            assert!(now < NOW + LONG_AFTER_MS, "the mob never hit");
        }
    }

    #[test]
    fn a_mob_hit_sends_2218_unblocked_in_the_tutorial() {
        let mut world = tutorial_fight();
        let (_, output) = until_swing(&mut world, NOW);
        assert_eq!(output.mob_hits.len(), 1);
        assert!(
            messages_to(&output.messages, 1)
                .contains(&ServerMessage::MeleeHit(MeleeHitMsg::on(1, false)))
        );
    }

    /// The damage table, rows and weapon of the test paces: the plain swing (slash, block mod
    /// 0.2), a hit of half its coefficient, and a hit with a half fire affix.
    const BOSS_TABLE: &str = "BossDamageTable";
    const BOSS_WEAPON: &str = "BossSword";
    const BOSS_ATTACK: crate::mobs::PaceAttack = crate::mobs::PaceAttack {
        table: BOSS_TABLE,
        row: "Boss_Swing",
        weapon: BOSS_WEAPON,
    };
    /// `DamageTypeData`: Slash 4, Fire 9.
    const SLASH: u8 = 4;
    const FIRE: u8 = 9;

    /// [`fight`] with the rows of [`BOSS_ATTACK`]: its weapon's `BlockStaminaDamage`
    /// `block_damage` and the player's sword's `BlockStability` `stability`.
    fn boss_rows_fight(block_damage: f64, stability: f64) -> SimWorld {
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons[0].1 = WeaponRow {
            block_stability: stability,
            ..sword
        };
        source.weapons.push((
            BOSS_WEAPON.to_owned(),
            WeaponRow {
                block_stamina_damage: block_damage,
                ..sword
            },
        ));
        source
            .item_stats
            .push((BOSS_WEAPON.to_owned(), BOSS_WEAPON.to_owned()));
        for (row, coefficient, affix) in [
            ("Boss_Swing", 1.0, None),
            ("Boss_Half", 0.5, None),
            (
                "Boss_Fire",
                1.0,
                Some(nw_content::combat::AffixDamage {
                    share: 0.5,
                    damage_type: FIRE,
                }),
            ),
        ] {
            source.attacks.push(nw_content::combat::AttackRow {
                damage_id: row.to_owned(),
                coefficient,
                can_crit: false,
                threat: 0,
                damage_type: Some(SLASH),
                table: BOSS_TABLE.to_owned(),
                block_stamina_mod: 0.2,
                blockable: true,
                category: DamageCategory::Physical,
                affix,
                backstab: true,
                headshot: true,
                rune_charge: nw_content::combat::RuneChargeRow::default(),
                power_level: 0,
                hit_stun: 0,
                creature_hit_stun: 0,
                stagger_mod: 0.0,
                stun_breakout: 0.0,
                pull: nw_content::combat::PullRow::default(),
            });
        }
        let mut world = fight();
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(test_data_of(source)),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        world
    }

    /// Reap's pull row (`GreatAxe_JudgementsReach_Pull`, `ImpactDistanceY` -2; build 25810808)
    /// brings the mob it hits 2 m toward the player, and a pull longer than the gap stops where
    /// the bodies meet. Before, live 2026-12-03: the pull row hit and the mob stayed.
    #[test]
    fn a_hit_of_a_pull_row_brings_the_mob_toward_the_player() {
        const PULL_ROW: &str = "Test_Pull";
        const PULL_M: f64 = 2.0;
        const LONG_PULL_M: f64 = 9.0;
        const PLAYER_GAP_M: f32 = 5.0;
        let pull_world = |metres: f64| {
            let mut source = crate::combat::test_support::test_source();
            let mut row = source.attacks[0].clone();
            row.damage_id = PULL_ROW.to_owned();
            row.can_crit = false;
            row.pull = nw_content::combat::PullRow {
                hit_m: metres,
                blocked_m: metres,
                crit_m: metres,
            };
            source.attacks.push(row);
            let mut world = fight_at(MOB_X + PLAYER_GAP_M);
            replace_combat(
                &mut world,
                committed().combat_settings(
                    Arc::new(test_data_of(source)),
                    Arc::from([]),
                    crate::combat::tests::test_mob_ai(),
                ),
            );
            world
        };
        let mob = mob_entity(0);
        let mut world = pull_world(PULL_M);
        let hit = world.hit_paced(&connection(1), mob, PULL_ROW, None, Pace::of(false), NOW);
        assert!(matches!(hit, Ok(AttackOutcome::Hit { .. })), "{hit:?}");
        let at = world.mobs.get(mob).expect("mob").position;
        #[allow(clippy::cast_possible_truncation, reason = "a pull of a few metres")]
        let pulled_x = MOB_X + PULL_M as f32;
        assert!((at.x - pulled_x).abs() < 1e-3, "{at:?}");
        let mut world = pull_world(LONG_PULL_M);
        let _ = world.hit_paced(&connection(1), mob, PULL_ROW, None, Pace::of(false), NOW);
        let at = world.mobs.get(mob).expect("mob").position;
        let touch_m = PLAYER_CAPSULE.radius_m + world.mobs.capsule(mob).radius_m;
        assert!(
            (at.x - (MOB_X + PLAYER_GAP_M - touch_m)).abs() < 1e-3,
            "it stops at the player's body: {at:?}"
        );
    }

    /// A fight with a boss beside player 1: one move of two hits, the second of half the
    /// coefficient, and a second phase with double damage whose move's row has a fire half.
    fn boss_fight() -> (SimWorld, u64, MobAttackIntent) {
        const HITS: [MoveHit; 2] = [
            MoveHit {
                at_ms: 300,
                row: "Boss_Swing",
            },
            MoveHit {
                at_ms: 900,
                row: "Boss_Half",
            },
        ];
        const MOVE: crate::mobs::MobMove = crate::mobs::MobMove {
            fragment: crate::mobs::MoveFragment {
                fragment: 53,
                action: 19,
                tail: 0x8e,
            },
            length_ms: 2_800,
            hits: &HITS,
        };
        const FIRE_HITS: [MoveHit; 1] = [MoveHit {
            at_ms: 300,
            row: "Boss_Fire",
        }];
        const FIRE_MOVE: crate::mobs::MobMove = crate::mobs::MobMove {
            hits: &FIRE_HITS,
            ..MOVE
        };
        const MOVES: [crate::mobs::MobMove; 1] = [MOVE];
        const FIRE_MOVES: [crate::mobs::MobMove; 1] = [FIRE_MOVE];
        let pace = crate::mobs::Pace {
            attack_factor: 1.0,
            swing_gap_ms: (1_000, 1_000),
            speed_mps: 5.5,
            hit_delay_ms: 0,
            attack: BOSS_ATTACK,
            gait: nw_sim_core::Gait {
                swing_start_m: 3.0,
                run_beyond_m: 3.0,
                walk_speed_mps: 5.5,
            },
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: crate::mobs::DEFAULT_MOB_CAPSULE,
            reach: None,
            moves: &MOVES,
            phase_two: Some(crate::mobs::PhaseTwo {
                moves: &FIRE_MOVES,
                damage_mult: 2.0,
            }),
        };
        let mut world = boss_rows_fight(0.0, 0.0);
        let boss = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, Some(pace), None, NOW)
            .expect("rows");
        let swing = MobAttackIntent {
            mob: boss,
            target: 1,
            target_at: Position {
                x: MOB_X + 2.0,
                y: 10.0,
                z: 50.0,
            },
            mob_move: Some(MOVE),
            strike: None,
        };
        (world, boss, swing)
    }

    #[test]
    fn each_hit_of_a_move_lands_at_its_time() {
        let (mut world, _, swing) = boss_fight();
        assert!(
            world
                .swings_landing(vec![swing], NOW, SERVER_TIME)
                .is_empty()
        );
        let first = world.swings_landing(Vec::new(), NOW + 300, SERVER_TIME);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1.map(|hit| hit.at_ms), Some(300));
        assert!(
            world
                .swings_landing(Vec::new(), NOW + 899, SERVER_TIME)
                .is_empty()
        );
        let second = world.swings_landing(Vec::new(), NOW + 900, SERVER_TIME);
        assert_eq!(second[0].1.map(|hit| hit.at_ms), Some(900));
    }

    #[test]
    fn a_second_phase_hit_is_larger_and_half_fire() {
        let (mut world, boss, swing) = boss_fight();
        let hit = swing.mob_move.expect("move").hits[0];
        let half_hit = swing.mob_move.expect("move").hits[1];
        let halved = world.mob_hits(vec![(swing.clone(), Some(half_hit))], NOW);
        world.take_messages();
        let first_phase = world.mob_hits(vec![(swing.clone(), Some(hit))], NOW);
        let [AttackOutcome::Hit { amount: base, .. }] = first_phase.as_slice() else {
            panic!("a hit: {first_phase:?}");
        };
        let damage_items = |world: &mut SimWorld| -> Vec<(u8, f32)> {
            messages_to(&world.take_messages(), 1)
                .into_iter()
                .find_map(|message| match message {
                    ServerMessage::OnDamage(damage) => Some(
                        damage
                            .items
                            .iter()
                            .map(|item| (item.tag, item.amount))
                            .collect(),
                    ),
                    _ => None,
                })
                .expect("a 3601")
        };
        assert_eq!(damage_items(&mut world), vec![(SLASH, amount(*base))]);
        assert!(
            matches!(halved.as_slice(), [AttackOutcome::Hit { amount, .. }] if 2 * amount == *base),
            "the coefficient over the attack row's: {halved:?}"
        );
        world.mobs.enter_phase_two(boss);
        let fire_hit = MoveHit {
            at_ms: 300,
            row: "Boss_Fire",
        };
        let second_phase = world.mob_hits(vec![(swing, Some(fire_hit))], NOW);
        let [
            AttackOutcome::Hit {
                amount: doubled, ..
            },
        ] = second_phase.as_slice()
        else {
            panic!("a hit: {second_phase:?}");
        };
        assert_eq!(*doubled, 2 * base);
        let half = amount(*doubled) / 2.0;
        assert_eq!(damage_items(&mut world), vec![(SLASH, half), (FIRE, half)]);
    }

    #[test]
    fn a_blocked_hit_takes_the_attackers_weapon_and_row_stamina() {
        // Retail tutorial: the legionnaire's `Legionnaire_LightStab` (block mod 0.2) with
        // `Legion_1HSpear` (`BlockStaminaDamage` 100) on a warhammer of `BlockStability` 27 took
        // 14.6 stamina.
        const RETAIL_LOSS: f32 = 14.6;
        let mut world = boss_rows_fight(100.0, 27.0);
        let pace = crate::mobs::Pace {
            attack_factor: 1.0,
            swing_gap_ms: (1_000, 1_000),
            speed_mps: 5.5,
            hit_delay_ms: 0,
            attack: BOSS_ATTACK,
            gait: nw_sim_core::Gait {
                swing_start_m: 3.0,
                run_beyond_m: 3.0,
                walk_speed_mps: 5.5,
            },
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: crate::mobs::DEFAULT_MOB_CAPSULE,
            reach: None,
            moves: &[],
            phase_two: None,
        };
        let mob = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, Some(pace), None, NOW)
            .expect("rows");
        let blocking = block_held();
        world.attack_input(&connection(1), &[blocking], NOW);
        let swing = MobAttackIntent {
            mob,
            target: 1,
            target_at: Position {
                x: MOB_X + 2.0,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: None,
        };
        assert!(
            world.mob_hits(vec![(swing, None)], NOW).is_empty(),
            "blocked"
        );
        let loss = 100.0 - player_stamina(&mut world, 1);
        assert!((loss - RETAIL_LOSS).abs() < 1e-3, "{loss}");
    }

    #[test]
    fn spawn_protection_stops_mobs_until_the_client_spawns() {
        let hit_on_one = |outcome: &AttackOutcome| {
            matches!(outcome,
                AttackOutcome::Hit { target, .. } | AttackOutcome::Killed { target } if *target == 1)
        };
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        // A fresh login (not a handoff): spawn-protected until its client spawns.
        world
            .admit(&admit_at(1, MOB_X + 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let mut now = NOW;
        while now < NOW + LONG_AFTER_MS {
            let output = tick(&mut world, now);
            assert!(
                !output.mob_hits.iter().any(hit_on_one),
                "a mob hit the player before it spawned",
            );
            now += TICK_MS;
        }
        assert_eq!(
            health_of(&mut world, 1).current(),
            TEST_PLAYER_HEALTH,
            "the protected player kept full health",
        );
        // The spawn (the client's first time sync request after the card) ends the
        // protection, so the same mob can now hit it. A move would not: the client
        // sends movement before the level has loaded (live 2026-09-22).
        world.heard_from(&connection(1));
        loop {
            let output = tick(&mut world, now);
            if output.mob_hits.iter().any(hit_on_one) {
                return;
            }
            now += TICK_MS;
            assert!(
                now < NOW + 2 * LONG_AFTER_MS,
                "the mob never hit after the spawn"
            );
        }
    }

    #[test]
    fn a_remote_mob_hit_sends_the_player_a_3601() {
        let mut world = border();
        assert!(world.apply_hit(1, mob(), SWORD_HIT, 0, NOW).is_some());
        let messages = messages_to(&world.take_messages(), 1);
        let [ServerMessage::OnDamage(damage)] = messages.as_slice() else {
            panic!("{messages:?}");
        };
        assert_eq!(damage.items[0].amount, amount(SWORD_HIT));
        assert_eq!(
            damage.u64_c,
            nw_messages::facet_entity(mob()),
            "the attacker's facet entity"
        );
        assert_eq!(damage.raw_2, [0x02, 0x00], "a direct hit");
    }

    #[test]
    fn a_hit_ends_the_player_s_road_boost() {
        /// Records of 1/30 s past the road boost's sprint delay (3 s).
        const SPRINT_RECORDS: usize = 95;
        const FRAME_S: f32 = 1.0 / 30.0;
        const SEA_M: f32 = -100.0;
        let mut body = nw_sim_core::TrackedBody::new(Position {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        });
        let sprint = nw_sim_core::TrackInput {
            character: nw_sim_core::CharacterInput {
                intent: nw_sim_core::Intent {
                    forward: 1,
                    ..nw_sim_core::Intent::default()
                },
                yaw: 0.0,
                dt_s: FRAME_S,
            },
            action_started: false,
        };
        for _ in 0..SPRINT_RECORDS {
            body.record(sprint, &nw_sim_core::test_support::FlatRoad(0.0), SEA_M);
        }
        assert!(body.has_road_boost());
        let mut world = border();
        let entity = world.player_by_number(1).expect("player 1");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .tracked = body;
        assert!(world.apply_hit(1, mob(), SWORD_HIT, 0, NOW).is_some());
        let player = world.world.get::<Player>(entity).expect("player");
        assert!(!player.tracked.has_road_boost());
    }

    #[test]
    fn a_death_sends_a_4299() {
        let mut world = fight();
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        let messages = messages_to(&world.take_messages(), 1);
        assert_eq!(
            messages.last(),
            Some(&ServerMessage::DeathRecap(DeathRecapMsg::of(1)))
        );
        assert!(matches!(messages[0], ServerMessage::OnDamage(_)));
    }

    #[test]
    fn a_death_puts_the_drawn_weapon_away() {
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        let gear = |world: &mut SimWorld| {
            world
                .world
                .get_mut::<Player>(entity)
                .and_then(|mut player| player.gear.as_mut().map(|gear| gear.draw_to_attack(1)))
        };
        assert_eq!(gear(&mut world), Some(true), "drawn");
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        assert_eq!(drawn(&world), None, "put away at the death");
    }

    /// The frame time of the records of the hand tests ([`hand_record`]): 30 records a second.
    const HAND_FRAME_S: f32 = 1.0 / 30.0;
    /// The most records a hand test waits for an action of the player to end.
    const HAND_SETTLE_RECORDS: u16 = 60;

    /// The message of one record of counter `counter` of a `device` player that does `phase`
    /// with `key` (the packet catalog inputs of [`nw_messages::client_keys`]), one frame of
    /// [`HAND_FRAME_S`].
    fn hand_record(
        device: InputDevice,
        key: ClientKey,
        counter: u16,
        phase: Key,
    ) -> Vec<InputRecord> {
        let mut records = held_message(device, (key, &[]), counter, &[phase]);
        records[0].bit_5 = Some(HAND_FRAME_S);
        records
    }

    /// Player 1 of `world` moves by the record of [`hand_record`] at the time of its counter
    /// ([`INPUT_RECORD_MS`] each); the main-hand option drawn after it.
    fn read_key(
        world: &mut SimWorld,
        (device, key): (InputDevice, ClientKey),
        counter: u16,
        phase: Key,
    ) -> Option<u32> {
        let at = NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        let _ = world.move_from_input(
            &connection(1),
            &hand_record(device, key, counter, phase),
            at,
        );
        drawn(world)
    }

    /// Player 1 of `world` reads records with no key from counter `from` on, enough for the
    /// actions of a key before to end; the next counter.
    fn settle(world: &mut SimWorld, from: u16) -> u16 {
        let idle = (InputDevice::Keys, ClientKey::Attack);
        for counter in from..from + HAND_SETTLE_RECORDS {
            read_key(world, idle, counter, Key::Hold);
        }
        from + HAND_SETTLE_RECORDS
    }

    /// A runner world ([`caster_at`]) whose player wears the sword in main-hand option 1 and
    /// the life staff in option 2, every weapon sheathed.
    fn sword_and_staff() -> SimWorld {
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear =
            Some(gear::tests::gear_with_staff());
        world
    }

    /// The second main-hand option slot.
    const OPTION_2: u32 = slot::MAIN_HAND_OPTION_1 + 1;

    /// A talk and a lore note put the drawn weapon away through the player's own
    /// `CommittedInteraction` (its `IsRequestingInteraction` ids hold `OpenConversation` and
    /// `OpenRead`; it sheathes the active main hand as it starts) in the request's record. Retail,
    /// 721 ledgers ([`Gear::put_away`]): the own paperdoll put the weapon away after 246 of 247
    /// talks and 115 of 116 lore notes.
    #[test]
    fn a_talk_and_a_lore_note_put_the_weapon_away_through_the_player_s_actions() {
        const ACTION: &str = "CommittedInteraction";
        for kind in [
            nw_messages::client_input::TALK_KIND,
            nw_messages::client_input::LORE_KIND,
        ] {
            let (mut world, entity, _) = drawn_sword();
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .interaction = Some(kind);
            let idle = (InputDevice::Keys, ClientKey::Attack);
            assert_eq!(
                read_key(&mut world, idle, 1, Key::Hold),
                None,
                "kind {kind}"
            );
            let player = world.world.get::<Player>(entity).expect("player");
            assert!(
                world.cage_runner.runs(player.slayer.cage_state(), ACTION),
                "kind {kind}"
            );
        }
    }

    /// A talk plays `CommittedInteraction`'s case `Idle` in the action's own state 23, not in
    /// `Idle`'s own state 30, with keyboard and controller. Live 2026-12-08 (quest talk): the
    /// client held state 23 with `Idle`'s sequence while the server sent 30, and each E press
    /// of the talk was a take-over that replayed it (the talk line played again).
    #[test]
    fn a_talk_plays_its_idle_case_in_the_interaction_state() {
        const ACTION: &str = "CommittedInteraction";
        const CASE_FRAGMENT: &str = "Idle";
        const INTERACTION_STATE: u8 = 23;
        const TALK_RECORDS: u16 = 4;
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let (mut world, entity, _) = drawn_sword();
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .interaction = Some(nw_messages::client_input::TALK_KIND);
            for counter in 1..=TALK_RECORDS {
                read_key(&mut world, (device, ClientKey::Attack), counter, Key::Hold);
                let player = world.world.get::<Player>(entity).expect("player");
                assert!(
                    world.cage_runner.runs(player.slayer.cage_state(), ACTION),
                    "{device:?} record {counter}"
                );
                let base = player
                    .slayer
                    .cage_plays()
                    .iter()
                    .find(|play| play.layer == 0)
                    .expect("base layer");
                assert_eq!(
                    (base.fragment.as_str(), base.state),
                    (CASE_FRAGMENT, INTERACTION_STATE),
                    "{device:?} record {counter}"
                );
            }
        }
    }

    /// The weapon keys draw and swap through the player's own actions
    /// (`Unsheathe_MainHand_<n>_UB`), in the key's record. Retail (1,221 ledgers, the first own
    /// state that showed the new weapon, against the record of each press out of a hit
    /// reaction): the key's own record for 967 of 1,274 first and 837 of 1,276 second weapon
    /// keys (`EXP-The-Depths` at 161,764 ms, record 4604: the second weapon key, 0 records).
    #[test]
    fn the_weapon_keys_draw_and_swap_in_their_own_record() {
        let mut world = sword_and_staff();
        let key = |key| (InputDevice::Keys, key);
        assert_eq!(
            read_key(&mut world, key(ClientKey::Weapon1), 1, Key::Press),
            Some(slot::MAIN_HAND_OPTION_1),
            "from all sheathed"
        );
        let next = settle(&mut world, 2);
        assert_eq!(
            read_key(&mut world, key(ClientKey::Weapon2), next, Key::Press),
            Some(OPTION_2),
            "the swap to the second"
        );
        let next = settle(&mut world, next + 1);
        assert_eq!(
            read_key(&mut world, key(ClientKey::Weapon1), next, Key::Press),
            Some(slot::MAIN_HAND_OPTION_1),
            "back to the first"
        );
    }

    /// A game pad's swap weapon key swaps through the player's own actions in the record of its
    /// `quickslot-weaponSwap` (the key's release, [`nw_messages::client_keys::PAD_SWAP_WEAPON_KEYS`]).
    /// Retail: the own state of that record showed the other weapon for 328 of 508 swaps out of
    /// a hit reaction (`CK_offensive_war_2` at 56,668 ms, record 1433: 0 records).
    #[test]
    fn the_pad_swap_key_swaps_in_its_own_record() {
        let mut world = sword_and_staff();
        let swap = (InputDevice::Pad, ClientKey::SwapWeapon);
        read_key(
            &mut world,
            (InputDevice::Keys, ClientKey::Weapon1),
            1,
            Key::Press,
        );
        let next = settle(&mut world, 2);
        read_key(&mut world, swap, next, Key::Press);
        assert_eq!(
            read_key(&mut world, swap, next + 1, Key::Release),
            Some(OPTION_2),
            "the swap"
        );
        let next = settle(&mut world, next + 2);
        read_key(&mut world, swap, next, Key::Press);
        assert_eq!(
            read_key(&mut world, swap, next + 1, Key::Release),
            Some(slot::MAIN_HAND_OPTION_1),
            "and back"
        );
    }

    /// `AbilityData.OnWeaponSwap` (5 rows): a weapon key that takes the other weapon in the hand
    /// fires it once; a draw with every weapon sheathed does not.
    #[test]
    fn a_weapon_key_swap_fires_the_swap_passives_and_its_draw_does_not() {
        let mut world = sword_and_staff();
        holding(&mut world, &[stamina_passive("on_weapon_swap")]);
        let entity = world.by_connection[&connection(1)];
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .blocked_hit(STAMINA_SPENT);
        let key = |key| (InputDevice::Keys, key);
        let spent = player_stamina(&mut world, 1);
        read_key(&mut world, key(ClientKey::Weapon1), 1, Key::Press);
        assert!(
            (player_stamina(&mut world, 1) - spent).abs() < 1e-3,
            "a draw fires no swap passive"
        );
        let next = settle(&mut world, 2);
        let before = player_stamina(&mut world, 1);
        assert_eq!(
            read_key(&mut world, key(ClientKey::Weapon2), next, Key::Press),
            Some(OPTION_2)
        );
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        let after = player_stamina(&mut world, 1);
        assert!(
            (after - before - back).abs() < 1e-3,
            "{before} then {after}"
        );
    }

    /// The record of counter `counter` of a `device` player that does `phase` with the block
    /// key.
    fn block_key(counter: u16, device: InputDevice, phase: Key) -> InputRecord {
        held_message(device, (ClientKey::Block, &[]), counter, &[phase]).remove(0)
    }

    /// Live 2026-11-18: the other player saw no block when a keyboard player blocked with the
    /// spear on his back; retail starts the weapon's block from a sheath
    /// ([`SimWorld::attack_input`]).
    #[test]
    fn a_block_press_draws_the_selected_weapon_for_keys_and_pads() {
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let mut world = caster_at(
                MOB_X + SWORD_REACH_M,
                crate::combat::test_support::TEST_SWORD_STANCE,
            );
            world.attack_input(&connection(1), &[block_key(1, device, Key::Press)], NOW);
            assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1), "{device:?}");
            assert!(
                world.player_swings.is_empty(),
                "{device:?}: a block, no swing"
            );
        }
    }

    #[test]
    fn a_held_block_draws_nothing_after_the_weapon_is_put_away() {
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        world.attack_input(
            &connection(1),
            &[block_key(1, InputDevice::Keys, Key::Press)],
            NOW,
        );
        assert_eq!(
            drawn(&world),
            Some(slot::MAIN_HAND_OPTION_1),
            "the press drew"
        );
        let put_away = world
            .world
            .get_mut::<Player>(entity)
            .and_then(|mut player| player.gear.as_mut().map(|gear| gear.sheathe(NOW, 0)));
        assert_eq!(put_away, Some(true));
        world.tick_hands(NOW, SERVER_TIME);
        assert_eq!(drawn(&world), None, "put away");
        world.attack_input(
            &connection(1),
            &[block_key(2, InputDevice::Keys, Key::Held)],
            NOW,
        );
        assert_eq!(drawn(&world), None, "the block was held: no new press");
    }

    /// Live 2026-12-16: with block bound apart from aim, the aim key drew a sheathed sword and
    /// shield with no block action, and the next block played the wrong animation. A sword draws
    /// by the block key alone; the aim key alone draws nothing.
    #[test]
    fn a_sword_draws_by_the_block_key_and_not_by_the_aim_key() {
        use nw_messages::client_keys::{AIM_HELD_INPUT, BLOCK_HELD_INPUT};
        let drawn_by = |let_go: u32, device: InputDevice| {
            let mut world = caster_at(
                MOB_X + SWORD_REACH_M,
                crate::combat::test_support::TEST_SWORD_STANCE,
            );
            let key = without_input(block_key(1, device, Key::Press), let_go);
            world.attack_input(&connection(1), &[key], NOW);
            drawn(&world)
        };
        for device in [InputDevice::Keys, InputDevice::Pad] {
            assert_eq!(
                drawn_by(AIM_HELD_INPUT, device),
                Some(slot::MAIN_HAND_OPTION_1),
                "{device:?}: the block key drew"
            );
            assert_eq!(
                drawn_by(BLOCK_HELD_INPUT, device),
                None,
                "{device:?}: the aim key alone drew"
            );
        }
    }

    #[test]
    fn a_weapon_key_in_a_hit_reaction_draws_its_weapon() {
        // Live 2026-11-26 00:22: a player pressed a weapon key in a hit reaction; the client
        // changed its weapon, the server did not, and the ability keys used the wrong weapon.
        // Retail (1,221 ledgers): the own state of the key's record showed the new weapon for 19
        // of 20 first and 27 of 29 second weapon keys pressed in an own hit reaction. The
        // server's reaction holds the attack keys, not the player's own actions.
        const REACTION_MS: u64 = 800;
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .reaction = Some(crate::world::hit_reaction::PlayerReaction {
            free_ms: NOW + REACTION_MS,
        });
        assert_eq!(
            read_key(
                &mut world,
                (InputDevice::Keys, ClientKey::Weapon1),
                1,
                Key::Press
            ),
            Some(slot::MAIN_HAND_OPTION_1)
        );
    }

    /// A sword fight with the sword drawn: the world, the player and the sword's put-away time.
    fn drawn_sword() -> (SimWorld, Entity, u64) {
        /// `Sheathe_UpperBody` `From_1H_Melee_Sword` of `player.adb`: `sheathe_weapon` at 0.4 s.
        const SWORD_SHEATHE_MS: u64 = 400;
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        let player = world.world.get_mut::<Player>(entity);
        assert!(
            player
                .and_then(|mut player| player.gear.as_mut().map(|gear| gear.draw_to_attack(1)))
                .expect("gear")
        );
        assert_eq!(sword().sheathe_ms, Some(SWORD_SHEATHE_MS));
        (world, entity, SWORD_SHEATHE_MS)
    }

    /// The sheathe key puts the drawn weapon away through the player's own action
    /// (`Sheathe_MainHand_1_UB`) in the record whose fragment time reaches its `sheathe_weapon`
    /// marker, and with every weapon sheathed draws the selected one (`Unsheathe_MainHand_1_UB`)
    /// in its own record. Retail, 707 ledgers: the life staff (marker 733 ms) went away 704 to
    /// 784 ms after 53 of 141 presses, never before 674 ms but once; the spear (marker 900 ms)
    /// at 1,031 ms and later (16 of 17) ([`Gear::sheathe`]).
    #[test]
    fn the_sheathe_key_puts_the_weapon_away_at_its_marker_and_draws_it_again() {
        let (mut world, _, marker_ms) = drawn_sword();
        let sheathe = (InputDevice::Keys, ClientKey::Sheathe);
        let frame_ms = f64::from(HAND_FRAME_S) * 1_000.0;
        assert_eq!(
            read_key(&mut world, sheathe, 1, Key::Press),
            Some(slot::MAIN_HAND_OPTION_1),
            "in the hand at the key"
        );
        let mut counter = 1;
        while drawn(&world).is_some() {
            counter += 1;
            assert!(counter < HAND_SETTLE_RECORDS, "put away");
            read_key(&mut world, sheathe, counter, Key::Hold);
        }
        let away_ms = f64::from(counter - 1) * frame_ms;
        #[allow(clippy::cast_precision_loss, reason = "a marker of some hundred ms")]
        let marker_ms = marker_ms as f64;
        assert!(
            away_ms >= marker_ms - frame_ms && away_ms <= marker_ms + 2.0 * frame_ms,
            "away {away_ms} ms after the key, the marker at {marker_ms} ms"
        );
        let next = settle(&mut world, counter + 1);
        assert_eq!(
            read_key(&mut world, sheathe, next, Key::Press),
            Some(slot::MAIN_HAND_OPTION_1),
            "the sheathe key draws the selected weapon"
        );
    }

    #[test]
    fn the_sheathe_key_starts_the_sheathe_state_in_its_own_record() {
        // Client trace 2026-12-02: the client plays the sheathe in the record of its key; a
        // server state of that record without it draws the weapon again on the client.
        const SHEATHE_STATE: u64 = 44;
        const BEFORE: u16 = 1;
        const KEY: u16 = 2;
        let (mut world, entity, marker_ms) = drawn_sword();
        let _ = world.move_from_input(&connection(1), &message(BEFORE, &[Key::Hold]), NOW);
        assert_eq!(
            read_key(
                &mut world,
                (InputDevice::Keys, ClientKey::Sheathe),
                KEY,
                Key::Press
            ),
            Some(slot::MAIN_HAND_OPTION_1),
            "the hand holds it until the marker ({marker_ms} ms)"
        );
        let at = NOW + u64::from(KEY) * u64::from(INPUT_RECORD_MS);
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        let number =
            crate::world::members::own_state_counter(crate::world::tests::TEST_OWN_STATE_LEAD, KEY);
        player.slayer.advance(number, at);
        let slots = player.slayer.take_due().slots.expect("the sheathe");
        assert_eq!(
            (slots.second.state, slots.second.started),
            (Some(SHEATHE_STATE), Some(number))
        );
    }

    /// Client data: the actions that go prone put a drawn main-hand weapon that is no rifle
    /// away with no sheathe of its own (`SheatheWeapon`) and set `AutoUnsheathe`; once the body
    /// holds no `Prone` tag, `Unsheathe_MainHand_<n>_UB` draws it again
    /// (`playeractions_sheathe.actionlist`, build 25810808), when the stand-up's transition
    /// lets the upper body go (client trace 2026-12-03 01:11:01 UTC: ours kept the flail drawn,
    /// so its standing sprint `2615` played on the crawling body).
    #[test]
    fn a_change_to_prone_puts_the_weapon_away_and_standing_up_draws_it_again() {
        const SHEATHE_STATE: u64 = 44;
        const FRAME_S: f32 = 1.0 / 30.0;
        /// Past the change's marker, after which the body takes the next toggle.
        const SETTLE_RECORDS: u16 = 60;
        /// The records the draw may take after the stand-up: within the stand-up's transition.
        const DRAW_RECORDS: u16 = 30;
        const DRAW_ACTION: &str = "Unsheathe_MainHand_1_UB";
        let (mut world, entity, _) = drawn_sword();
        let record = |counter: u16, phase: Key| {
            let mut records = held_message(
                InputDevice::Keys,
                (ClientKey::Prone, &[]),
                counter,
                &[phase],
            );
            records[0].bit_5 = Some(FRAME_S);
            records
        };
        let at = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        let posture = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .tracked
                .posture()
        };
        let _ = world.move_from_input(&connection(1), &record(1, Key::Press), at(1));
        assert_eq!(posture(&world), nw_sim_core::Posture::Prone);
        assert_eq!(drawn(&world), None, "put away at the change");
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        player.slayer.advance(
            crate::world::members::own_state_counter(crate::world::tests::TEST_OWN_STATE_LEAD, 1),
            at(1),
        );
        let sheathe = player
            .slayer
            .take_due()
            .slots
            .is_some_and(|slots| slots.second.state == Some(SHEATHE_STATE));
        assert!(!sheathe, "no sheathe of its own");
        for counter in 2..SETTLE_RECORDS {
            let phase = if counter == 2 {
                Key::Release
            } else {
                Key::Hold
            };
            let _ = world.move_from_input(&connection(1), &record(counter, phase), at(counter));
        }
        let _ = world.move_from_input(
            &connection(1),
            &record(SETTLE_RECORDS, Key::Press),
            at(SETTLE_RECORDS),
        );
        assert_ne!(posture(&world), nw_sim_core::Posture::Prone);
        assert_eq!(
            drawn(&world),
            None,
            "the stand-up's transition holds the upper body"
        );
        let draws = |world: &SimWorld| {
            let player = world.world.get::<Player>(entity).expect("player");
            world
                .cage_runner
                .runs(player.slayer.cage_state(), DRAW_ACTION)
        };
        let drawn_again = (SETTLE_RECORDS + 1..=SETTLE_RECORDS + DRAW_RECORDS).any(|counter| {
            let phase = if counter == SETTLE_RECORDS + 1 {
                Key::Release
            } else {
                Key::Hold
            };
            let _ = world.move_from_input(&connection(1), &record(counter, phase), at(counter));
            drawn(&world).is_some()
        });
        assert!(drawn_again, "drawn again after the stand-up");
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1));
        assert!(draws(&world), "by the list's own draw");
    }

    #[test]
    fn deep_water_puts_the_drawn_weapon_away_at_the_marker() {
        /// Above the swim floor: wading, not swimming.
        const WADE_M: f32 = 0.5;
        let (mut world, entity, marker_ms) = drawn_sword();
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let swim = swim_floor(world.settings.ocean_level_m);
        world.sheathe_in_deep_water(
            entity,
            Position {
                z: swim + WADE_M,
                ..at
            },
            NOW,
        );
        world.tick_hands(NOW + marker_ms, SERVER_TIME);
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1), "not deep");
        let later = NOW + marker_ms;
        world.sheathe_in_deep_water(entity, Position { z: swim, ..at }, later);
        world.tick_hands(later + marker_ms, SERVER_TIME);
        assert_eq!(drawn(&world), None, "put away while swimming");
    }

    /// A fight whose player died at `NOW`.
    fn dead_fight() -> SimWorld {
        let mut world = fight();
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        world.take_messages();
        world
    }

    #[test]
    fn a_request_after_the_wait_respawns() {
        let mut world = dead_fight();
        assert!(
            world
                .request_respawn(&connection(1), None, NOW + MIN_RESPAWN_MS)
                .is_ok()
        );
        assert_eq!(health_of(&mut world, 1).current(), TEST_PLAYER_HEALTH);
    }

    #[test]
    fn a_request_too_soon_is_refused() {
        let mut world = dead_fight();
        assert_eq!(
            world.request_respawn(&connection(1), None, NOW + MIN_RESPAWN_MS - 1),
            Err(RespawnRefusal::TooSoon)
        );
        assert!(health_of(&mut world, 1).is_dead());
    }

    #[test]
    fn a_request_while_alive_is_refused() {
        let mut world = fight();
        assert_eq!(
            world.request_respawn(&connection(1), None, NOW),
            Err(RespawnRefusal::NotDead)
        );
        assert_eq!(
            world.request_respawn(&connection(7), None, NOW),
            Err(RespawnRefusal::NotInWorld)
        );
    }

    #[test]
    fn a_second_request_does_not_respawn_twice() {
        let mut world = dead_fight();
        let later = NOW + MIN_RESPAWN_MS;
        world
            .request_respawn(&connection(1), None, later)
            .expect("respawn");
        world.apply_hit(1, mob(), SWORD_HIT, 0, later);
        assert_eq!(
            world.request_respawn(&connection(1), None, later),
            Err(RespawnRefusal::NotDead)
        );
        assert_eq!(
            health_of(&mut world, 1).current(),
            TEST_PLAYER_HEALTH - SWORD_HIT,
            "no refill"
        );
    }

    /// The Syndicate and the Marauders (`FactionData`).
    const SYNDICATE: u8 = 1;
    const MARAUDERS: u8 = 2;

    /// Puts the PvP flag on player `number`, a member of `faction`.
    fn flag_of(world: &mut SimWorld, number: u64, faction: u8) {
        let entity = world.player_by_number(number).expect("player");
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        player.pvp_flagged = true;
        player.faction.faction = faction;
    }

    /// Puts the PvP flag on player `number`: player 1 is of the Syndicate, the others of the
    /// Marauders.
    fn flag(world: &mut SimWorld, number: u64) {
        let faction = if number == 1 { SYNDICATE } else { MARAUDERS };
        flag_of(world, number, faction);
    }

    /// Retail `duel_capture`: the two players of a duel can hurt each other from the end of
    /// its countdown, with no PvP flag; the one whose health reaches 0 goes down, stands up
    /// with its whole health 3 s later, and both leave the duel 8 s after its end.
    #[test]
    fn a_duel_lets_its_two_players_fight_and_the_loser_stands_up() {
        const PLAYER_2: u64 = 2;
        const COUNTDOWN_MS: u64 = 6_000;
        const STAND_UP_MS: u64 = 3_000;
        const LEAVE_MS: u64 = 8_000;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        let first = world.player_by_number(1).expect("player");
        let second = world.player_by_number(PLAYER_2).expect("player");
        assert!(world.start_duel([vec![first], vec![second]]));
        assert!(
            !world.start_duel([vec![first], vec![second]]),
            "one duel at a time"
        );
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget),
            "no hit in the countdown"
        );
        world.server_ms += COUNTDOWN_MS;
        world.tick_duels();
        assert!(world.pvp_foes(first, second) && world.pvp_foes(second, first));
        let outcome = world
            .attack(&connection(1), PLAYER_2, LIGHT, NOW)
            .expect("a duel hit");
        assert!(matches!(outcome, AttackOutcome::Hit { .. }), "{outcome:?}");
        let max = health_of(&mut world, PLAYER_2).max();
        world
            .world
            .get_mut::<Vitals>(second)
            .expect("vitals")
            .health = Health::at(1, max);
        world
            .attack(&connection(1), PLAYER_2, LIGHT, NOW + 1_000)
            .expect("the last hit");
        let vitals = *world.world.get::<Vitals>(second).expect("vitals");
        assert!(
            vitals.downed() && vitals.dead_since_ms.is_none(),
            "down, not dead"
        );
        assert!(!world.pvp_foes(first, second), "the duel ended");
        assert!(world.duels.dueling(1), "the players are still in the mode");
        assert_eq!(winner(&world), Some(0), "the team left standing wins");
        world.server_ms += STAND_UP_MS;
        world.tick_duels();
        let vitals = *world.world.get::<Vitals>(second).expect("vitals");
        assert!(!vitals.fallen());
        assert_eq!(vitals.health.current(), max, "its whole health");
        world.server_ms += LEAVE_MS - STAND_UP_MS;
        world.tick_duels();
        assert!(!world.duels.dueling(1) && !world.duels.dueling(PLAYER_2));
        assert!(
            world.start_duel([vec![first], vec![second]]),
            "a new duel can start"
        );
    }

    /// The status of a duelist that is out (Observed: retail `duel_capture`).
    const DUEL_LOST_STATUS: u8 = 11;

    /// Takes player `target`'s health to 1 and lands player `attacker`'s hit on it at `at_ms`.
    fn last_hit(world: &mut SimWorld, attacker: u64, target: u64, at_ms: u64) {
        let entity = world.player_by_number(target).expect("player");
        let max = health_of(world, target).max();
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .health = Health::at(1, max);
        world
            .attack(&connection(attacker), target, LIGHT, at_ms)
            .expect("the last hit");
    }

    /// Retail (4 of 4 duel ends by health, 2 losers on each team): `WinningTeamIdx` is the team
    /// of the player left standing; before, it was always 0, so a loser of team 0 saw a victory.
    #[test]
    fn a_duel_won_by_the_second_team_names_it_the_winner() {
        const PLAYER_2: u64 = 2;
        const COUNTDOWN_MS: u64 = 6_000;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        let first = world.player_by_number(1).expect("player");
        let second = world.player_by_number(PLAYER_2).expect("player");
        assert!(world.start_duel([vec![first], vec![second]]));
        world.server_ms += COUNTDOWN_MS;
        world.tick_duels();
        last_hit(&mut world, PLAYER_2, 1, NOW);
        assert!(world.world.get::<Vitals>(first).expect("vitals").downed());
        assert_eq!(winner(&world), Some(1));
        assert_eq!(
            statuses(&world),
            [DUEL_LOST_STATUS, PLAYING_STATUS],
            "the loser's status"
        );
    }

    /// A group duel: a duelist that goes down is out (status 11) and its mate fights on; the
    /// duel ends when the whole team is down.
    #[test]
    fn a_group_duel_ends_when_its_last_standing_foe_goes_down() {
        const PLAYERS: [u64; 4] = [1, 2, 3, 4];
        const COUNTDOWN_MS: u64 = 6_000;
        let cap = u32::try_from(PLAYERS.len()).expect("four players");
        let mut world = fight_in(
            world_with_spawns_in(settings(MANY, cap), vec![test_spawn(MOB_X)]),
            MOB_X + 2.0,
        );
        for number in &PLAYERS[1..] {
            join(&mut world, *number, MOB_X + 3.0);
        }
        let [one, two, three, four] =
            PLAYERS.map(|number| world.player_by_number(number).expect("player"));
        assert!(world.start_duel([vec![one, three], vec![two, four]]));
        world.server_ms += COUNTDOWN_MS;
        world.tick_duels();
        last_hit(&mut world, 1, 2, NOW);
        assert!(!world.pvp_foes(one, two), "it is out");
        assert!(world.pvp_foes(one, four), "its mate fights on");
        assert_eq!(winner(&world), None);
        assert_eq!(
            statuses(&world),
            [
                PLAYING_STATUS,
                PLAYING_STATUS,
                DUEL_LOST_STATUS,
                PLAYING_STATUS
            ]
        );
        last_hit(&mut world, 1, 4, NOW + 1_000);
        assert_eq!(winner(&world), Some(0));
        assert_eq!(
            statuses(&world),
            [
                PLAYING_STATUS,
                PLAYING_STATUS,
                DUEL_LOST_STATUS,
                DUEL_LOST_STATUS
            ]
        );
    }

    /// The duelists cannot hurt each other in the countdown even when open-world PvP would let
    /// them (the duel module doc).
    #[test]
    fn flagged_duelists_cannot_hurt_each_other_in_the_countdown() {
        const PLAYER_2: u64 = 2;
        const COUNTDOWN_MS: u64 = 6_000;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        flag(&mut world, 1);
        flag(&mut world, PLAYER_2);
        let first = world.player_by_number(1).expect("player");
        let second = world.player_by_number(PLAYER_2).expect("player");
        assert!(world.pvp_foes(first, second), "open-world foes");
        assert!(world.start_duel([vec![first], vec![second]]));
        assert!(!world.pvp_foes(first, second) && !world.pvp_foes(second, first));
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget),
            "no hit in the countdown"
        );
        world.server_ms += COUNTDOWN_MS;
        world.tick_duels();
        assert!(world.pvp_foes(first, second), "the fight");
    }

    /// A backstab row from behind a foe's facing crits, as it does on a mob; from in front it
    /// does not (a weapon with no crit chance).
    #[test]
    fn a_backstab_on_a_foe_from_behind_crits() {
        const PLAYER_2: u64 = 2;
        const BACKSTAB: &str = "Test_Backstab";
        const CRIT_MULTIPLIER: f64 = 1.5;
        /// Player 2's yaw away from player 1 (east, +x) and toward it (west).
        const FACING_AWAY: f32 = -std::f32::consts::FRAC_PI_2;
        const FACING_TOWARD: f32 = std::f32::consts::FRAC_PI_2;
        let hit_from = |yaw: f32| {
            let mut source = crate::combat::test_support::test_source();
            let sword = source.weapons[0].1;
            source.weapons[0].1 = WeaponRow {
                crit_chance: 0.0,
                crit_multiplier: CRIT_MULTIPLIER,
                ..sword
            };
            let mut row = source.attacks[0].clone();
            row.damage_id = BACKSTAB.to_owned();
            row.can_crit = true;
            row.backstab = true;
            source.attacks.push(row);
            let mut world = fight();
            replace_combat(
                &mut world,
                committed().combat_settings(
                    Arc::new(test_data_of(source)),
                    Arc::from([]),
                    crate::combat::tests::test_mob_ai(),
                ),
            );
            join(&mut world, PLAYER_2, MOB_X + 5.0);
            flag(&mut world, 1);
            flag(&mut world, PLAYER_2);
            let target = world.player_by_number(PLAYER_2).expect("player");
            world
                .world
                .get_mut::<Player>(target)
                .expect("player")
                .facing
                .yaw = Some(yaw);
            match world.hit_paced(
                &connection(1),
                PLAYER_2,
                BACKSTAB,
                None,
                Pace::of(false),
                NOW,
            ) {
                Ok(AttackOutcome::Hit { amount, .. }) => amount,
                other => panic!("{other:?}"),
            }
        };
        let behind = f64::from(hit_from(FACING_AWAY));
        let front = f64::from(hit_from(FACING_TOWARD));
        assert!(behind > front, "behind {behind}, front {front}");
    }

    #[test]
    fn flagged_players_of_one_faction_are_no_foes() {
        const PLAYER_2: u64 = 2;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        flag_of(&mut world, 1, SYNDICATE);
        flag_of(&mut world, PLAYER_2, SYNDICATE);
        let attacker = world.player_by_number(1).expect("player");
        assert!(world.foe_places(attacker).is_empty(), "one faction");
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget)
        );
        flag_of(&mut world, PLAYER_2, MARAUDERS);
        let foes = world.foe_places(attacker);
        assert_eq!(foes.len(), 1, "the other faction is a foe");
        assert_eq!(foes[0].0, PLAYER_2);
        assert_eq!(
            world.attack_places(attacker).len(),
            world.target_places().len() + 1,
            "an attack meets the mobs and the foe"
        );
    }

    /// Anti-cheat notes 2026-11-28, step 5: a hit on a player has the ceiling of a hit on a
    /// mob; before, a PvP hit (a weapon's or an ability's) went through unchecked.
    #[test]
    fn a_pvp_hit_above_its_ceiling_is_clamped_and_flagged() {
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        const PLAYER_2: u64 = 2;
        const PASSIVE: &str = "Passive_Test_StackedPastEveryRetailOne";
        /// A passive `BaseDamage` far past every retail modifier sum.
        const BASE_DAMAGE: f64 = 50.0;
        let rows: [nw_content::generated::AbilityData; 1] =
            [serde_json::from_value(serde_json::json!({
                "ability_id": PASSIVE,
                "on_hit": true,
                "base_damage": BASE_DAMAGE,
                "damage_table_row": LIGHT,
            }))
            .expect("row")];
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        flag(&mut world, 1);
        flag(&mut world, PLAYER_2);
        let plain = world
            .attack(&connection(1), PLAYER_2, LIGHT, NOW)
            .expect("a plain PvP hit");
        let AttackOutcome::Hit { amount: plain, .. } = plain else {
            panic!("a hit: {plain:?}");
        };
        assert!(
            world.take_audit_rows(NOW).is_empty(),
            "a plain hit flags nothing"
        );
        let mut content = (*world.content).clone();
        content.attribute_bonuses = AttributeBonuses::build([(0, 0, PASSIVE.to_owned())], []);
        content.passive_abilities = PassiveAbilities::build(&rows, []);
        world.content = Arc::new(content);
        let later = NOW + INTERVAL_MS;
        let before = health_of(&mut world, PLAYER_2).current();
        world
            .attack(&connection(1), PLAYER_2, LIGHT, later)
            .expect("a stacked PvP hit");
        let after = health_of(&mut world, PLAYER_2).current();
        let unclamped = f64::from(plain) * (1.0 + BASE_DAMAGE);
        assert!(
            f64::from(before) < unclamped && after > 0,
            "clamped below the kill: {before} to {after}, unclamped about {unclamped}"
        );
        let rows = world.take_audit_rows(later);
        assert!(
            rows.iter()
                .any(|row| (row.command.as_str(), row.target.as_str())
                    == ("damage", "above_ceiling")),
            "flagged: {rows:?}"
        );
    }

    #[test]
    fn a_flagged_player_hurts_another_flagged_player_with_the_rolled_hit() {
        const PLAYER_2: u64 = 2;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget),
            "no PvP without the flag"
        );
        flag(&mut world, 1);
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget),
            "an unflagged target is no target"
        );
        flag(&mut world, PLAYER_2);
        let outcome = world
            .attack(&connection(1), PLAYER_2, LIGHT, NOW)
            .expect("a PvP hit");
        let AttackOutcome::Hit { amount, .. } = outcome else {
            panic!("a hit: {outcome:?}");
        };
        assert!(amount > 1, "the weapon's damage, not one point: {amount}");
        assert_eq!(
            health_of(&mut world, PLAYER_2).current(),
            TEST_PLAYER_HEALTH - amount
        );
        let messages = world.take_messages();
        let to = |who: u64| {
            messages
                .iter()
                .filter(|out| out.connection == connection(who))
                .count()
        };
        assert_eq!(to(1), 1, "the attacker gets its 2071");
        assert_eq!(to(PLAYER_2), 1, "the target gets its 3601");
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW + 1),
            Err(AttackRefusal::TooFast),
            "the attack interval applies"
        );
    }

    /// `C10A_Q6_KillPlayers` waits for game event `PlayerKill`: a flagged player's kill of a
    /// foe counts it for the killer, not for the one killed.
    #[test]
    fn a_player_s_kill_of_a_foe_is_the_killer_s_player_kill_event() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        const PLAYER_2: u64 = 2;
        const QUEST: &str = "C10A_Q6_Citadel";
        const KILLS: &str = "C10A_Q6_KillPlayers";
        const NEEDED: i64 = 3;
        /// Past the death's door delay, past the attack interval.
        const LATER_MS: u64 = 10_000;
        const TRIES: u64 = 4;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        let content = Arc::make_mut(&mut world.content);
        content.quests = QuestBook::build(
            [ObjectiveRow {
                id: QUEST.to_owned(),
                root: "root".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                TaskRow {
                    task_id: "root".to_owned(),
                    kind: "ConsecutiveTaskContainer".to_owned(),
                    sub_tasks: vec![KILLS.to_owned()],
                    ..TaskRow::default()
                },
                TaskRow {
                    task_id: KILLS.to_owned(),
                    kind: "TaskGameEvent".to_owned(),
                    kill_enemy_type: Some(PLAYER_KILL_EVENT.to_owned()),
                    target_qty: Some(NEEDED),
                    ..TaskRow::default()
                },
            ]),
        );
        for number in [1, PLAYER_2] {
            world.accept_quest(number, QUEST, None, NOW).expect("quest");
        }
        flag(&mut world, 1);
        flag(&mut world, PLAYER_2);
        let target = world.player_by_number(PLAYER_2).expect("player");
        let max = health_of(&mut world, PLAYER_2).max();
        world
            .world
            .get_mut::<Vitals>(target)
            .expect("vitals")
            .health = Health::at(1, max);
        let killed = (0..TRIES).any(|index| {
            matches!(
                world.attack(&connection(1), PLAYER_2, LIGHT, NOW + index * LATER_MS),
                Ok(AttackOutcome::Killed { .. })
            )
        });
        assert!(killed, "the foe died");
        let kills = |world: &SimWorld, number: u64| {
            world
                .quests_of_player(number)
                .iter()
                .find(|quest| quest.def.id == QUEST)
                .and_then(|quest| {
                    quest
                        .run
                        .progress()
                        .into_iter()
                        .find(|task| task.task == lowercase_crc32(&KILLS.to_lowercase()))
                })
                .map(|task| task.progress)
        };
        assert_eq!(kills(&world, 1), Some(1), "the killer's kill");
        assert_eq!(kills(&world, PLAYER_2), None, "no kill for the one killed");
    }

    /// Two flagged players 3 m apart whose light row shakes by power level `power_level`
    /// for a `HitStun` of `hit_stun` frames, with the great sword's reaction rows in every
    /// stance ([`crate::world::hit_reaction::test_support::with_reactions`]).
    fn pvp_fight(power_level: u32, hit_stun: u32) -> SimWorld {
        let mut source = crate::combat::test_support::test_source();
        for row in source
            .attacks
            .iter_mut()
            .filter(|row| row.damage_id == LIGHT)
        {
            row.power_level = power_level;
            row.hit_stun = hit_stun;
        }
        let mut world = fight();
        replace_combat_data(
            &mut world,
            Arc::new(crate::world::hit_reaction::test_support::with_reactions(
                test_data_of(source),
            )),
        );
        join(&mut world, PVP_TARGET, MOB_X + 3.0);
        flag(&mut world, 1);
        flag(&mut world, PVP_TARGET);
        world
    }

    /// The target of [`pvp_fight`].
    const PVP_TARGET: u64 = 2;

    /// The hit reaction that holds player `number`.
    fn reaction_of_player(
        world: &mut SimWorld,
        number: u64,
    ) -> Option<crate::world::hit_reaction::PlayerReaction> {
        let entity = world.player_by_number(number).expect("player");
        world.world.get::<Vitals>(entity).expect("vitals").reaction
    }

    #[test]
    fn a_players_hit_shakes_a_player_by_its_rows_power_level_and_a_held_block_stops_it() {
        const STAGGER_LEVEL: u32 = 2;
        const STUN_FRAMES: u32 = 18;
        let mut world = pvp_fight(STAGGER_LEVEL, STUN_FRAMES);
        assert!(matches!(
            world.attack(&connection(1), PVP_TARGET, LIGHT, NOW),
            Ok(AttackOutcome::Hit { .. })
        ));
        assert!(
            reaction_of_player(&mut world, PVP_TARGET).is_some(),
            "a level 2 hit staggers the target"
        );
        assert!(
            reaction_of_player(&mut world, 1).is_none(),
            "not the attacker"
        );
        let mut calm = pvp_fight(0, 0);
        assert!(matches!(
            calm.attack(&connection(1), PVP_TARGET, LIGHT, NOW),
            Ok(AttackOutcome::Hit { .. })
        ));
        assert!(
            reaction_of_player(&mut calm, PVP_TARGET).is_none(),
            "a level 0 hit does not"
        );
        let mut blocked = pvp_fight(STAGGER_LEVEL, STUN_FRAMES);
        blocked.attack_input(&connection(PVP_TARGET), &[block_held()], NOW);
        assert_eq!(
            blocked.attack(&connection(1), PVP_TARGET, LIGHT, NOW),
            Ok(AttackOutcome::Missed),
            "the held block takes the whole hit"
        );
        assert_eq!(
            health_of(&mut blocked, PVP_TARGET).current(),
            TEST_PLAYER_HEALTH
        );
        assert!(reaction_of_player(&mut blocked, PVP_TARGET).is_none());
    }

    #[test]
    fn a_refused_attack_sends_no_hit_message() {
        let mut world = fight();
        join(&mut world, 2, MOB_X + 4.5);
        assert_eq!(
            world.attack(&connection(2), mob(), LIGHT, NOW),
            Err(AttackRefusal::OutOfReach)
        );
        world.apply_hit(mob(), 9, LETHAL, 0, NOW);
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::TargetDead)
        );
        assert!(world.take_messages().is_empty());
    }

    #[test]
    fn a_dead_player_cannot_attack() {
        let mut world = fight();
        assert!(matches!(
            world.apply_hit(1, mob(), LETHAL, 0, NOW),
            Some(AttackOutcome::Killed { .. })
        ));
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::Dead)
        );
    }

    /// God mode stops the damage to its player only: the player's key swing still lands on the
    /// mob, and the mob's hit on the player does nothing (live test, 2026-11-18: with god
    /// mode on the player could not attack until a relog).
    #[test]
    fn a_player_in_god_mode_attacks_and_takes_no_hit() {
        use crate::world::admin::GodMode;
        let mut world = close_fight();
        let entity = world.player_by_number(1).expect("player");
        world.world.entity_mut(entity).insert(GodMode);
        let tap = message(1, &[Key::Press, Key::Release]);
        assert!(key_input(&mut world, &connection(1), &tap, NOW).is_empty());
        let due = world
            .player_swings
            .first()
            .expect("the light swing")
            .due_ms();
        let landed = world.player_swings_due(due);
        assert!(
            matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()),
            "{landed:?}"
        );
        assert_eq!(
            world.apply_hit(1, mob(), LETHAL, 0, due),
            None,
            "no hit on it"
        );
        assert!(
            !world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .health
                .is_dead()
        );
    }

    #[test]
    fn an_unknown_target_is_refused() {
        let mut world = fight();
        assert_eq!(
            world.attack(&connection(1), mob_entity(99), LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget)
        );
        assert_eq!(
            world.attack(&connection(7), mob(), LIGHT, NOW),
            Err(AttackRefusal::NotInWorld)
        );
    }

    #[test]
    fn a_returning_mob_is_refused() {
        // Past its leash the test tree walks home under `ResetAI` (as DistanceLeash).
        const PAST_LEASH_M: f32 = crate::mob_ai::test_support::TEST_LEASH_M + 5.0;
        let mut world = fight();
        world.mobs.get_mut(mob()).expect("mob").position.x += PAST_LEASH_M;
        join(&mut world, 2, MOB_X + PAST_LEASH_M + 1.0);
        tick(&mut world, NOW + TICK_MS);
        assert_eq!(world.mobs.state(mob()), Some(MobState::Return));
        assert_eq!(
            world.attack(&connection(2), mob(), LIGHT, NOW + TICK_MS),
            Err(AttackRefusal::Returning)
        );
    }

    #[test]
    fn an_attack_not_of_the_weapon_is_refused() {
        let mut world = fight();
        assert_eq!(
            world.attack(&connection(1), mob(), "Spoon_Attack", NOW),
            Err(AttackRefusal::NotWeaponAttack)
        );
    }

    #[test]
    fn an_attack_out_of_reach_is_refused() {
        let mut world = fight();
        join(&mut world, 2, MOB_X + 4.5);
        join(&mut world, 3, MOB_X + 3.9);
        assert_eq!(
            world.attack(&connection(2), mob(), LIGHT, NOW),
            Err(AttackRefusal::OutOfReach)
        );
        assert!(
            world.attack(&connection(3), mob(), LIGHT, NOW).is_ok(),
            "reach plus margin"
        );
    }

    #[test]
    fn attacks_faster_than_the_interval_are_refused() {
        let mut world = fight();
        assert!(world.attack(&connection(1), mob(), LIGHT, NOW).is_ok());
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW + INTERVAL_MS - 1),
            Err(AttackRefusal::TooFast)
        );
        assert!(
            world
                .attack(&connection(1), mob(), LIGHT, NOW + INTERVAL_MS)
                .is_ok()
        );
    }

    #[test]
    fn a_player_cannot_attack_a_player() {
        let mut world = fight();
        join(&mut world, 2, MOB_X + 1.0);
        assert_eq!(
            world.attack(&connection(1), 2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget)
        );
        assert_eq!(
            world.attack(&connection(1), 1, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget)
        );
    }

    /// Player `number` hits the mob every interval from `from` until it dies; returns the time
    /// of the killing hit and the number of hits.
    fn kill(world: &mut SimWorld, number: u64, from: u64) -> (u64, u32) {
        let mut now = from;
        for hits in 1..=MOB_HEALTH {
            match world
                .attack(&connection(number), mob(), LIGHT, now)
                .expect("hit")
            {
                AttackOutcome::Killed { target } => {
                    assert_eq!(target, mob());
                    return (now, hits);
                }
                AttackOutcome::Hit { amount, .. } => assert_eq!(amount, SWORD_HIT),
                other => panic!("a hit on a local mob, not {other:?}"),
            }
            now += INTERVAL_MS;
        }
        panic!("the mob never died");
    }

    #[test]
    fn a_player_kills_a_mob_and_it_respawns() {
        let mut world = fight();
        let (killed_at, hits) = kill(&mut world, 1, NOW);
        assert_eq!(hits, MOB_HEALTH.div_ceil(SWORD_HIT));
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, killed_at + INTERVAL_MS),
            Err(AttackRefusal::TargetDead)
        );
        tick(&mut world, killed_at + MOB_RESPAWN_MS - 1);
        assert!(mob_health(&mut world).is_dead());
        tick(&mut world, killed_at + MOB_RESPAWN_MS);
        assert_eq!(mob_health(&mut world).current(), MOB_HEALTH);
    }

    /// `OnExecuted` (18 rows): retail's `OnKill` perk effects came a median 139 ms after an own
    /// kill (7,983 of 9,253 within 1 s). The killing hit fires the row; the hits before do not.
    #[test]
    fn the_killing_hit_fires_the_executed_passives() {
        let mut world = fight();
        holding(&mut world, &[stamina_passive("on_executed")]);
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .blocked_hit(STAMINA_SPENT);
        let mut now = NOW;
        while mob_health(&mut world).current() > SWORD_HIT {
            let before = player_stamina(&mut world, 1);
            world
                .attack(&connection(1), mob(), LIGHT, now)
                .expect("hit");
            assert!(
                (player_stamina(&mut world, 1) - before).abs() < 1e-3,
                "no kill yet"
            );
            now += INTERVAL_MS;
        }
        let before = player_stamina(&mut world, 1);
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, now),
            Ok(AttackOutcome::Killed { target: mob() })
        );
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((player_stamina(&mut world, 1) - before - back).abs() < 1e-3);
    }

    #[test]
    fn hits_on_a_dying_mob_kill_it_once() {
        let mut world = fight();
        join(&mut world, 2, MOB_X - 2.0);
        let mut now = NOW;
        while mob_health(&mut world).current() > SWORD_HIT {
            world
                .attack(&connection(1), mob(), LIGHT, now)
                .expect("hit");
            now += INTERVAL_MS;
        }
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, now),
            Ok(AttackOutcome::Killed { target: mob() })
        );
        assert_eq!(
            world.attack(&connection(2), mob(), LIGHT, now),
            Err(AttackRefusal::TargetDead)
        );
        assert_eq!(
            world.apply_hit(mob(), 2, SWORD_HIT, 0, now),
            None,
            "a late remote hit too"
        );
    }

    #[test]
    fn a_mob_kills_a_player_who_then_respawns_at_a_respawn_point_not_where_it_died() {
        let mut world = fight();
        let mut deaths = Vec::new();
        let mut now = NOW;
        while deaths.is_empty() && now < NOW + 60_000 {
            deaths = tick(&mut world, now).deaths;
            now += TICK_MS;
        }
        assert_eq!(deaths.len(), 1, "killed once");
        assert_eq!(deaths[0].connection, connection(1));
        assert_eq!(deaths[0].position.x, MOB_X + 2.0, "saved where it died");
        let died_at = now - TICK_MS;
        let later = died_at + LONG_AFTER_MS;
        tick(&mut world, later);
        assert!(
            health_of(&mut world, 1).is_dead(),
            "no respawn without a request"
        );
        // The client named no point: the known respawn point nearest the death.
        let at = world
            .request_respawn(&connection(1), None, later)
            .expect("respawn");
        assert_eq!(health_of(&mut world, 1).current(), TEST_PLAYER_HEALTH);
        let entity = world.player_by_number(1).expect("player");
        let body = world.world.get::<Body>(entity).expect("body");
        assert_eq!(body.motion.position(), at);
        let nearest = nearest_respawn_point([MOB_X + 2.0, 0.0, 0.0]);
        assert_eq!([at.x, at.y, at.z], nearest, "not where it died");
        assert!(world.world.get::<Player>(entity).expect("player").moved);
    }

    /// A retail respawn point (FFA_LightningStrikeDeath).
    const CHOSEN_POINT: u64 = 14_639_843_741_699_618_923;

    #[test]
    fn a_respawn_goes_to_the_point_the_client_chose() {
        /// Where the player died: within the reach of the point.
        const OFF_POINT_M: f32 = RESPAWN_REACH_M - 100.0;
        let mut world = dead_fight();
        let [x, y, z] = respawn_point(CHOSEN_POINT).expect("point");
        let entity = world.player_by_number(1).expect("player");
        let died_at = Position {
            x: x + OFF_POINT_M,
            y,
            z,
        };
        world.place_player(entity, died_at, None, Placement::Stand, NOW);
        let at = world
            .request_respawn(&connection(1), Some(CHOSEN_POINT), NOW + MIN_RESPAWN_MS)
            .expect("respawn");
        assert_eq!([at.x, at.y, at.z], [x, y, z]);
    }

    #[test]
    fn a_respawn_point_far_from_the_death_place_is_not_taken() {
        let mut world = dead_fight();
        let entity = world.player_by_number(1).expect("player");
        let died_at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let [x, y, _] = respawn_point(CHOSEN_POINT).expect("point");
        assert!(
            died_at.horizontal_distance(Position { x, y, z: died_at.z }) > RESPAWN_REACH_M,
            "the test's death place is far from the point"
        );
        let at = world
            .request_respawn(&connection(1), Some(CHOSEN_POINT), NOW + MIN_RESPAWN_MS)
            .expect("respawn");
        assert_eq!(
            [at.x, at.y, at.z],
            nearest_respawn_point([died_at.x, died_at.y, died_at.z]),
            "the point nearest the death instead"
        );
        assert!(
            world.take_audit_rows(NOW + MIN_RESPAWN_MS).is_empty(),
            "one try is no flag"
        );
    }

    #[test]
    fn a_dead_player_cannot_move() {
        let mut world = fight();
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        let next = Position {
            x: MOB_X + 2.5,
            y: 10.0,
            z: 50.0,
        };
        assert_eq!(
            world.move_to(&connection(1), next, NOW + 100),
            Err(MoveError::Dead)
        );
    }

    #[test]
    fn a_dead_player_is_forgotten_by_mobs() {
        let mut world = fight();
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        tick(&mut world, NOW + TICK_MS);
        assert_eq!(world.mobs.target(mob()), Some(1), "its attacker");
        world.apply_hit(1, mob(), LETHAL, 0, NOW + TICK_MS);
        tick(&mut world, NOW + 2 * TICK_MS);
        assert_eq!(world.mobs.target(mob()), None);
        assert_eq!(world.mobs.state(mob()), Some(MobState::Idle));
    }

    #[test]
    fn a_death_is_saved_at_once() {
        let mut world = fight();
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        let deaths = tick(&mut world, NOW + TICK_MS).deaths;
        assert_eq!(deaths.len(), 1);
        assert_eq!(deaths[0].connection, connection(1));
        assert!(
            tick(&mut world, NOW + 2 * TICK_MS).deaths.is_empty(),
            "once"
        );
    }

    fn sim_b() -> BusId {
        slot("sim-b").id
    }

    /// A mob ghost of sim-b at `x`.
    fn mob_ghost(x: f32, health: u32, returning: bool) -> Ghost {
        Ghost {
            entity: mob(),
            position: Point {
                x,
                y: 10.0,
                z: 50.0,
            },
            mob: Some(MobGhost {
                health,
                max_health: MOB_HEALTH,
                returning,
                vitals_id: 0,
                category_id: 0,
                level: 0,
                asset: None,
            }),
            player: None,
        }
    }

    /// A world of sim-a with player 1 just west of the border.
    fn border() -> SimWorld {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 1.5);
        world
    }

    #[test]
    fn an_attack_on_a_ghost_goes_to_its_owner() {
        let mut world = border();
        world.set_ghosts(
            &sim_b(),
            vec![mob_ghost(BORDER_X + 1.0, MOB_HEALTH, false)],
            NOW,
        );
        let outcome = world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("remote hit");
        let AttackOutcome::Remote(remote) = outcome else {
            panic!("not remote: {outcome:?}");
        };
        assert_eq!(remote.owner, sim_b());
        assert_eq!((remote.hit.target, remote.hit.attacker), (mob(), 1));
        assert_eq!(remote.hit.amount, SWORD_HIT);
        assert_eq!(remote.hit.attacker_sim, slot("sim-a").id);
    }

    #[test]
    fn a_ghost_mob_is_checked_like_a_local_one() {
        let mut world = border();
        world.set_ghosts(
            &sim_b(),
            vec![mob_ghost(BORDER_X + 1.0, MOB_HEALTH, true)],
            NOW,
        );
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::Returning)
        );
        world.set_ghosts(&sim_b(), vec![mob_ghost(BORDER_X + 1.0, 0, false)], NOW);
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::TargetDead)
        );
        world.set_ghosts(
            &sim_b(),
            vec![mob_ghost(BORDER_X + 9.0, MOB_HEALTH, false)],
            NOW,
        );
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::OutOfReach)
        );
    }

    #[test]
    fn a_mob_hits_a_ghost_player_through_its_sim() {
        /// The coefficient of the test mob's damage row: a ghost player takes it too.
        const ROW_FACTOR: f64 = 3.0;
        let mut world = world_with_spawns(vec![test_spawn(BORDER_X - 1.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut source = crate::combat::test_support::test_source();
        for row in &mut source.attacks {
            if row.damage_id == crate::mob_ai::test_support::TEST_MOB_ROW {
                row.coefficient = ROW_FACTOR;
            }
        }
        replace_combat_data(&mut world, Arc::new(test_data_of(source)));
        let player = Ghost {
            entity: 9,
            position: Point {
                x: BORDER_X + 1.0,
                y: 10.0,
                z: 50.0,
            },
            mob: None,
            player: None,
        };
        // The test tree's damage window comes this long into its attack.
        let window_ticks = (crate::mob_ai::test_support::TEST_HIT_S * 1000.0) as u64 / TICK_MS + 2;
        let mut remote = None;
        for tick_number in 0..window_ticks {
            let now = NOW + tick_number * TICK_MS;
            world.set_ghosts(&sim_b(), vec![player], now);
            remote = tick(&mut world, now)
                .mob_hits
                .into_iter()
                .find_map(|outcome| match outcome {
                    AttackOutcome::Remote(remote) => Some(remote),
                    _ => None,
                });
            if remote.is_some() {
                break;
            }
        }
        let remote = remote.expect("the mob hit the ghost player");
        assert_eq!(remote.owner, sim_b());
        assert_eq!((remote.hit.target, remote.hit.attacker), (9, mob()));
        let share = world.worn_armor_share(9, mob(), DamageCategory::Physical);
        let unscaled = (crate::combat::test_support::TEST_LEVEL_DAMAGE * (1.0 - share)).round();
        assert_eq!(
            f64::from(remote.hit.amount),
            (unscaled * ROW_FACTOR).round(),
            "the same hit as on a player of this sim"
        );
    }

    #[test]
    fn a_hit_for_a_mob_of_a_lost_cell_is_dropped() {
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world.set_table(&table(&["sim-b", "sim-a"])).expect("table");
        assert_eq!(world.apply_hit(mob(), 1, SWORD_HIT, 0, NOW), None);
    }

    #[test]
    fn a_hit_on_a_dead_mob_is_dropped() {
        let mut world = fight();
        world.apply_hit(mob(), 1, LETHAL, 0, NOW);
        assert_eq!(world.apply_hit(mob(), 1, SWORD_HIT, 0, NOW), None);
    }

    /// Ground at one height everywhere.
    struct Flat;

    impl nw_sim_core::Ground for Flat {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(STRESS_HEIGHT)
        }
    }

    const STRESS_HEIGHT: f32 = 50.0;
    const STRESS_FIGHTS: u32 = 1000;
    /// Fights along one row, this far apart: a mob sees the players of its neighbours too.
    const STRESS_SPACING_M: f32 = 14.0;
    const STRESS_TICKS: u64 = 1800;
    const STRESS_THREADS: usize = 4;
    const STRESS_MOB_RESPAWN_MS: u64 = 5_000;
    const STRESS_VISIBLE: usize = 47;
    const ONE_TICK_MS: f64 = 33.0;
    const P99: f64 = 0.99;

    /// M6-A spec section 12.2: run with
    /// `cargo test --release -p sim fight_stress -- --ignored --nocapture`.
    #[test]
    #[ignore = "release-mode stress test of the M6-A exit"]
    fn fight_stress_keeps_ticks_under_one_tick() {
        let mut combat = test_combat();
        combat.mob_respawn_ms = STRESS_MOB_RESPAWN_MS;
        let x_of = |fight: u32| STRESS_SPACING_M * (1.0 + fight as f32);
        combat.spawns = (0..STRESS_FIGHTS)
            .map(|fight| test_spawn(x_of(fight)))
            .collect();
        let mut world = SimWorld::new(
            WorldSettings {
                tick_threads: STRESS_THREADS,
                ..crate::world::tests::settings(STRESS_VISIBLE, STRESS_FIGHTS * 2)
            },
            crate::login::WorldIds::random(0).expect("ids"),
            std::sync::Arc::new(Flat),
            slot("sim-a"),
            combat,
            std::sync::Arc::default(),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        for fight in 0..STRESS_FIGHTS {
            join(&mut world, u64::from(fight) + 1, x_of(fight) + 2.0);
        }
        let mut next_attack = vec![NOW; STRESS_FIGHTS as usize];
        let mut times: Vec<f64> = Vec::new();
        let (mut hits, mut kills, mut respawns) = (0_u64, 0_u64, 0_u64);
        for tick_number in 0..STRESS_TICKS {
            let now = NOW + tick_number * TICK_MS;
            let started = std::time::Instant::now();
            for fight in 0..STRESS_FIGHTS {
                if next_attack[fight as usize] > now {
                    continue;
                }
                next_attack[fight as usize] = now + INTERVAL_MS;
                let attacker = connection(u64::from(fight) + 1);
                match world.attack(&attacker, mob_entity(fight), LIGHT, now) {
                    Ok(AttackOutcome::Killed { .. }) => kills += 1,
                    Ok(_) => hits += 1,
                    Err(AttackRefusal::Dead) => {
                        respawns += u64::from(world.request_respawn(&attacker, None, now).is_ok());
                    }
                    Err(_) => {}
                }
            }
            world.tick(now, 0).expect("tick");
            world.take_messages();
            times.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(f64::total_cmp);
        let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
        let (p50, p99, max) = (at(0.5), at(P99), times[times.len() - 1]);
        println!(
            "fight stress: {STRESS_FIGHTS} fights, {STRESS_TICKS} ticks, {hits} hits, {kills} kills, {respawns} respawns; tick ms p50 {p50:.2}, p99 {p99:.2}, max {max:.2}"
        );
        assert!(kills > 0, "mobs died and respawned");
        assert!(p99 < ONE_TICK_MS, "tick p99 {p99:.2} ms");
    }

    #[test]
    fn a_dead_player_is_not_handed_off() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X + 50.0);
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        assert!(
            tick(&mut world, NOW).handoffs.is_empty(),
            "it stays until its respawn"
        );
        world
            .request_respawn(&connection(1), None, NOW + MIN_RESPAWN_MS)
            .expect("respawn");
        // The respawn is a server move of three states. The handoff waits until that move
        // has gone out. The nearest known point is still past this sim's margin.
        /// The spawn card can take the first tick, then the move is three states.
        const SERVER_MOVE_TICKS: u64 = 4;
        let respawned = NOW + MIN_RESPAWN_MS;
        assert!(
            tick(&mut world, respawned).handoffs.is_empty(),
            "the server move goes before the handoff"
        );
        let mut handed_off = 0;
        for step in 1..=SERVER_MOVE_TICKS {
            handed_off = tick(&mut world, respawned + step).handoffs.len();
        }
        assert_eq!(handed_off, 1);
    }

    #[test]
    fn a_hit_on_a_frozen_player_is_dropped() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X + 50.0);
        let offer = tick(&mut world, NOW).handoffs[0].offer.clone();
        assert_eq!(
            world.apply_hit(1, mob(), LETHAL, 0, NOW),
            None,
            "the offer has its health"
        );
        assert_eq!(health_of(&mut world, 1).current(), offer.health);
    }

    #[test]
    fn a_dead_player_is_no_ghost() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 50.0);
        assert_eq!(tick(&mut world, NOW).ghosts[0].1.len(), 1);
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        let ghosts = tick(&mut world, NOW + TICK_MS).ghosts;
        assert!(
            ghosts.iter().all(|(_, entities)| entities.is_empty()),
            "{ghosts:?}"
        );
    }

    #[test]
    fn a_handoff_keeps_the_players_health() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X + 50.0);
        world.apply_hit(1, mob(), SWORD_HIT, 0, NOW);
        let offer = tick(&mut world, NOW).handoffs[0].offer.clone();
        assert_eq!(offer.health, TEST_PLAYER_HEALTH - SWORD_HIT);
        let mut next = world_with_spawns(Vec::new());
        next.take(&offer, NOW, SERVER_TIME).expect("take");
        assert_eq!(
            health_of(&mut next, 1).current(),
            TEST_PLAYER_HEALTH - SWORD_HIT
        );
    }

    #[test]
    fn food_in_the_quick_slot_is_eaten_as_from_the_bag() {
        // Live 2026-10-29: the light ration (`FoodHealthRecoveryT1`, `MannequinTag` `Eat`, no
        // heal) in quick slot 1 gave no buff and stayed. Here flint stands in for the food.
        use nw_content::item_rules::{
            ConsumableRow, EffectRow, ItemRuleRow, ItemRuleSource, ItemRules,
        };
        const FOOD: &str = gear::tests::FLINT;
        const RATIONS: u32 = 2;
        let mut world = fight_at(MOB_X);
        Arc::make_mut(&mut world.content).item_rules = ItemRules::build(ItemRuleSource {
            items: vec![ItemRuleRow {
                item_id: FOOD.to_owned(),
                stats_ref: None,
                consume_on_use: true,
                not_droppable: false,
                nonremovable: false,
            }],
            consumables: vec![ConsumableRow {
                id: FOOD.to_owned(),
                add_status_effects: Some("FoodRecoveryT1".to_owned()),
                potency: Some(1.0),
                duration_override_s: Some(0.0),
                cooldown_id: None,
                cooldown_s: None,
                disabled_in_combat: false,
                use_tag: Some("Eat".to_owned()),
                mount_only: false,
                required_inactive_limit: None,
                remove_categories: None,
            }],
            effects: vec![EffectRow {
                status_id: "FoodRecoveryT1".to_owned(),
                base_duration_s: Some(1_200.0),
                tick_s: Some(2.0),
                delay_s: None,
                health: Some(10.0),
                health_share: Some(0.0),
                stamina: None,
                remove_on_death: true,
                has_fx: false,
            }],
        });
        let kits = gear::tests::kits();
        let mut gear = Gear::starter(&kits, gear::tests::CHARACTER, Some(gear::tests::BACKSTORY))
            .expect("gear");
        gear.renew(
            kits.item(FOOD).expect("food"),
            (RATIONS, slot::QUICK_SLOT_1),
            0,
            ItemReason::GmGive,
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Some(gear);
        world.drink(1, slot::QUICK_SLOT_1, NOW, SERVER_TIME);
        let rations: u32 = world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.gear.as_ref())
            .map(Gear::carried)
            .unwrap_or_default()
            .iter()
            .filter(|stack| stack.item_id == FOOD)
            .map(|stack| stack.quantity)
            .sum();
        assert_eq!(rations, RATIONS - 1, "one ration eaten");
    }

    /// The test potions in quick slot 1 of player 1.
    const POTIONS: u32 = 2;

    /// A fight whose player 1 has [`POTIONS`] healing potions in quick slot 1, their class
    /// `disabled` or not.
    fn potion_world(disabled: bool) -> (SimWorld, Entity) {
        const HEAL_EFFECT: &str = "TestHeal";
        let mut source = crate::combat::test_support::test_source();
        source.consumables.push(nw_content::combat::ConsumableRow {
            id: gear::tests::POTION.to_owned(),
            cooldown_s: 1,
            cooldown_id: gear::tests::POTION.to_owned(),
            status_effects: HEAL_EFFECT.to_owned(),
            use_tag: String::new(),
        });
        source.heals.push((HEAL_EFFECT.to_owned(), 1.0, 0.0));
        let mut world = fight_at(MOB_X);
        replace_combat(
            &mut world,
            committed().combat_settings(
                Arc::new(test_data_of(source)),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
        );
        if disabled {
            Arc::make_mut(&mut world.content)
                .disabled_items
                .insert(gear::tests::POTION.to_lowercase());
        }
        let kits = gear::tests::kits();
        let mut gear = Gear::starter(&kits, gear::tests::CHARACTER, Some(gear::tests::BACKSTORY))
            .expect("gear");
        gear.renew(
            kits.item(gear::tests::POTION).expect("potion"),
            (POTIONS, slot::QUICK_SLOT_1),
            0,
            ItemReason::GmGive,
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Some(gear);
        (world, entity)
    }

    #[test]
    fn a_potion_of_a_disabled_class_is_not_drunk() {
        for (disabled, left) in [(false, POTIONS - 1), (true, POTIONS)] {
            let (mut world, entity) = potion_world(disabled);
            world.drink(1, slot::QUICK_SLOT_1, NOW, SERVER_TIME);
            let potions: u32 = world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|stack| stack.item_id == gear::tests::POTION)
                .map(|stack| stack.quantity)
                .sum();
            assert_eq!(potions, left, "disabled: {disabled}");
        }
    }

    /// Retail `newchar-linux-2026-09-12`: the potion's 608 at 517.215 s, the health 548.35 to
    /// 865.59 at 517.231 s, and no 4298 in the whole ledger.
    #[test]
    fn a_drunk_potion_heals_with_its_visual_script_and_no_heal_number() {
        const HURT: u32 = 500;
        let (mut world, entity) = potion_world(false);
        let health = |world: &SimWorld| {
            world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .health
                .current()
        };
        let max = health(&world);
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .health
            .take(HURT);
        let _ = world.take_messages();
        world.drink(1, slot::QUICK_SLOT_1, NOW, SERVER_TIME);
        assert!(health(&world) > max - HURT, "healed");
        let messages = messages_to(&world.take_messages(), 1);
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, ServerMessage::AdjustFxScripts(_)))
        );
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, ServerMessage::OnHealed(_))),
            "no heal number"
        );
    }

    /// The counters of the magic key tests ([`magic_key_casts`]): one record each, of
    /// [`HAND_FRAME_S`].
    const MAGIC_FIRST_PRESS: u16 = 41;
    /// The release of the tap: the light starts.
    const MAGIC_TAP_RELEASE: u16 = 43;
    /// The second press, late in the light, as the ice gauntlet's press of record 8201 (VM
    /// 2026-12-10): the key is held on to the heavy.
    const MAGIC_LATE_PRESS: u16 = 70;
    /// The release of the held key, 12 records into the heavy (which the runner starts at
    /// record 89), as the release of record 8238 was 12 records after record 8226.
    const MAGIC_HELD_RELEASE: u16 = 101;
    /// The last record read: every action of the keys ended.
    const MAGIC_LAST_RECORD: u16 = 200;
    /// The player weapons of a magic stance ([`KeyFire::casts_only`]): the fire staff, the life
    /// staff, the ice gauntlet and the void gauntlet.
    const MAGIC_WEAPONS: usize = 4;

    /// Names, each with the counter of its record.
    type CountedNames = Vec<(u16, String)>;

    /// The basic attacks the server casts for player 1 of a runner world ([`caster_with`],
    /// with the retail player sequence table) that holds the player weapon of the stance
    /// `tags`, drawn, and whose `device` presses the attack key as `phase` says for each
    /// counter up to [`MAGIC_LAST_RECORD`]: the damage row of each attack the key path
    /// starts and of each spell with a damage row that the runner casts, with its counter;
    /// and the counter of each fragment the runner starts on the upper body.
    fn magic_key_casts(
        tags: &str,
        device: InputDevice,
        phase: impl Fn(u16) -> Key,
    ) -> (CountedNames, CountedNames) {
        /// The runner's upper body layer.
        const UPPER_LAYER: u8 = 1;
        let mut world = caster_with(
            MOB_X + SWORD_REACH_M,
            tags,
            crate::combat::test_support::test_player_sequences(),
        );
        let entity = world.by_connection[&connection(1)];
        if let Some(gear) = world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .gear
            .as_mut()
        {
            gear.draw_to_attack(unix_ns(SERVER_TIME));
        }
        let mut casts = Vec::new();
        let mut started: CountedNames = Vec::new();
        for counter in 1..=MAGIC_LAST_RECORD {
            let at = NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
            let swings = world.player_swings.len();
            let input = nw_messages::ClientInputMsg {
                records: hand_record(device, ClientKey::Attack, counter, phase(counter)),
                ..Default::default()
            };
            let _ = world.client_input(&connection(1), &input, at);
            casts.extend(
                world.player_swings[swings..]
                    .iter()
                    .map(|swing| (counter, swing.attack.damage_row.clone())),
            );
            {
                let mut player = world.world.get_mut::<Player>(entity).expect("player");
                casts.extend(
                    player
                        .abilities
                        .take_events()
                        .into_iter()
                        .filter_map(|event| match event {
                            super::super::abilities::AbilityEvent::Cast { spell, .. } => {
                                Some((counter, spell.damage_row?))
                            }
                            _ => None,
                        }),
                );
                let upper = player
                    .slayer
                    .cage_plays()
                    .iter()
                    .find(|play| play.layer == UPPER_LAYER)
                    .map(|play| play.fragment.clone())
                    .filter(|fragment| !fragment.is_empty());
                if let Some(fragment) = upper
                    && started.last().is_none_or(|(_, last)| *last != fragment)
                {
                    started.push((counter, fragment));
                }
            }
            tick(&mut world, at);
        }
        (casts, started)
    }

    /// The ice gauntlet's key: a tap, then a press late in the light that is held on to the
    /// heavy and let go in it (Observed, VM 2026-12-10, `ice-digest`: the release of record
    /// 8199, the press of record 8201, the runner and the client played
    /// `Ability_IceMagic_Heavy` from record 8226, the release at 8238). The server casts the
    /// light once and then the heavy in the record the runner starts it, never a second light.
    /// Before, the keys made a light at the release and the server cast `IceMagic_Primary`
    /// (12:48:50.298).
    #[test]
    fn a_held_ice_gauntlet_key_casts_the_heavy_the_runner_plays() {
        let ice = crate::combat::test_support::ICE_GAUNTLET;
        let tags = ice.tags.join(",");
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let (casts, started) = magic_key_casts(&tags, device, |counter| match counter {
                MAGIC_FIRST_PRESS | MAGIC_LATE_PRESS => Key::Press,
                MAGIC_TAP_RELEASE | MAGIC_HELD_RELEASE => Key::Release,
                counter if counter > MAGIC_LATE_PRESS && counter < MAGIC_HELD_RELEASE => Key::Held,
                _ => Key::Hold,
            });
            let data = crate::combat::test_support::test_data();
            let stance = data
                .stance(ice.stance())
                .expect("the ice gauntlet's stance");
            // The heavy on screen is the stance's charged attack (`Ability_IceMagic_Heavy`).
            let [light, heavy] = [AttackKind::Light, AttackKind::Charged]
                .map(|kind| stance.attack(kind).expect("a basic attack").clone());
            let start_of = |fragment: &str| {
                started
                    .iter()
                    .find(|(_, played)| played.eq_ignore_ascii_case(fragment))
                    .map(|(counter, _)| *counter)
                    .unwrap_or_else(|| panic!("{device:?}: the runner plays {fragment}"))
            };
            assert_eq!(
                casts,
                [
                    (start_of(&light.fragment), light.damage_row.clone()),
                    (start_of(&heavy.fragment), heavy.damage_row.clone()),
                ],
                "{device:?}: the runner played {started:?}"
            );
        }
    }

    /// A tap of the attack key of each magic weapon ([`KeyFire::casts_only`]) casts its light
    /// once, with keyboard and controller: the gauntlets' shot that the runner fires, the
    /// staffs' spell that the runner casts.
    #[test]
    fn a_tapped_magic_weapon_key_casts_its_light_once() {
        let data = crate::combat::test_support::test_data();
        let magic: Vec<_> = crate::combat::test_support::WEAPONS
            .into_iter()
            .filter(|weapon| {
                data.stance(weapon.stance())
                    .is_some_and(KeyFire::casts_only)
            })
            .collect();
        assert_eq!(magic.len(), MAGIC_WEAPONS);
        for weapon in magic {
            let tags = weapon.tags.join(",");
            let light = data
                .stance(weapon.stance())
                .and_then(|stance| stance.attack(AttackKind::Light))
                .expect("a light")
                .damage_row
                .clone();
            for device in [InputDevice::Keys, InputDevice::Pad] {
                let (casts, _) = magic_key_casts(&tags, device, |counter| match counter {
                    MAGIC_FIRST_PRESS => Key::Press,
                    MAGIC_TAP_RELEASE => Key::Release,
                    _ => Key::Hold,
                });
                let rows: Vec<&str> = casts.iter().map(|(_, row)| row.as_str()).collect();
                assert_eq!(rows, [light.as_str()], "{tags} {device:?}");
            }
        }
    }
}

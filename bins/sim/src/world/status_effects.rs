// SPDX-License-Identifier: AGPL-3.0-or-later
//! The status effects of the players and the mobs (run-15 combat study): buffs, debuffs, damage
//! and heals over time, stacks, durations, immunities and the crowd-control effects, from the
//! `StatusEffectData` rules ([`StatusEffectRules`]), and the owner's
//! `StatusEffectsComponentReplicatedState` (4236, own component 44).
//!
//! Effects come from attack rows (`DamageData.StatusEffect`: a mob's hit on a player, a player's
//! hit on a mob), from used consumables (`AddStatusEffects`; their health and stamina changes
//! stay with [`super::item_calls`]), from other effects (`OnTickStatusEffect`,
//! `OnEndStatusEffect`), from the equip load (`EquipLoad_*` effects, retail newchar spawn) and
//! from the player's action lists (`ModifyStatusEffects`, which the script runner runs: such as
//! the global list's out-of-combat regen `Status_OutOfCombat_PassiveRegen`).
//!
//! Retail sends the owner's state on each change only (no periodic resend), in the own group;
//! this server sends the whole map at each change (a full list is what the client reads when
//! it has no base, and it reads one at any time; the retail writer sends one when the delta
//! would be empty or too long).

use std::sync::Arc;

use bevy_ecs::entity::Entity;
use nw_bus::{EffectRepeat, PlayerStatusEffect};
use nw_content::item_rules::Consumable;
use nw_content::passive_abilities::EffectMatch;
use nw_content::perk_effects::PerkEffects;
use nw_content::status_effects::{
    Control, JumpModifier, RowKey, StatusEffectRule, StatusEffectRules,
};
use nw_formats::mannequin::StatusTest;
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::keyed_list::KeyedList;
use nw_messages::{
    BundleMember, DamageDealtMsg, DamageItem, EffectMap, HIT_TAG, LocalEffect, MemberState,
    NEUTRAL_SCALE, OnDamageMsg, RemoteEffect, STATUS_EFFECTS_COMPONENT, ServerMessage,
    StatusEffectsState,
};
use nw_sim_core::EquipLoad;

use super::attack::Vitals;
use super::gear::{server_ms_of, unix_ns};
use super::governance::claim_of;
use super::tradeskill::ONE_FIRING;
use super::{EQUIP_LOAD_SLOTS, Player, SimWorld, send_now};
use crate::combat::AttackOutcome;
use crate::mob_ai::HeldEffects;
use crate::objectives::Event;

/// The effect of a hurt player out of combat (`BaseDuration` 180, `Health` 40 a second; retail
/// removed it at the first hit taken). It starts out of combat below the max health (retail
/// `newchar-retail-2026-09-18`: 32 to 66 ms after the combat flag went to 0 at 766.472 s,
/// 791.036 s and 806.387 s) and ends at the max health: retail removed it with or after the heal
/// that filled the health, 0 to 68 ms later (`newchar-retail-2026-09-18` 767.570 s, 792.120 s,
/// 808.469 s; `general-other-01` 148.707 s, 227.769 s, 504.178 s, 694.308 s, 746.453 s,
/// 1216.654 s, 1244.685 s).
const OUT_OF_COMBAT_REGEN: &str = "Status_OutOfCombat_PassiveRegen";
/// The equip-load effects: the prefix of each, then the load's suffix (retail newchar spawn:
/// `EquipLoad_CCDurReduction_Heavy` and `EquipLoad_CritDmgReduction_Heavy` on a slow load; an
/// open-world light load had the two `_Light` ones).
const EQUIP_LOAD_EFFECTS: [&str; 2] = ["EquipLoad_CCDurReduction_", "EquipLoad_CritDmgReduction_"];
const LIGHT_LOAD: &str = "Light";
const MEDIUM_LOAD: &str = "Medium";
const HEAVY_LOAD: &str = "Heavy";
/// The tick rate of a predicted lightweight value (Observed: 30 a second, median error 0.5 tick
/// over 1,242 pairs of retail values).
const TICKS_PER_SECOND: u64 = 30;
/// The tick of the own spawn (retail: `65507` = tick 1 less 30 at the newchar spawn).
const SPAWN_TICK: u64 = 1;
/// How far a predicted lightweight effect without an end reads before its add, in ticks.
const NO_END_LEAD_TICKS: u64 = 30;
/// Predicted lightweight values are 16-bit ticks (retail never above 65535).
const TICK_WRAP: u64 = 1 << 16;
/// Milliseconds per second.
const MS_PER_SECOND: u64 = 1_000;
/// The version of the state a player gets before the first change.
const FIRST_VERSION: u64 = 1;
/// The potency of an effect that nothing scales.
const PLAIN_POTENCY: f64 = 1.0;

/// What added an effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    /// A used consumable: its health and stamina changes are [`super::item_calls`]'.
    Consumable,
    /// A hit, another effect or a rule of the world.
    World,
}

/// The kind of a categorical progression gain, for the bonus columns of its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GainKind {
    /// A tradeskill, a weapon mastery or another progression.
    Progression,
    /// A territory's standing.
    Standing,
    /// A faction's reputation.
    FactionReputation,
    /// A faction's tokens.
    FactionTokens,
    /// The azoth currency.
    Azoth,
}

/// One application of an effect.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Application {
    /// The entity number of what applied it (the holder itself for its own effects).
    pub(super) source: u64,
    /// What added it.
    pub(super) origin: Origin,
    /// The potency of one stack (`StatusEffectMod`; 1 for a hit).
    pub(super) potency: f64,
    /// A duration that replaces the effect's own (`DurationOverrides`).
    pub(super) duration_ms: Option<u64>,
    /// The hit that applied it, for `HealthModifierDamageBased`.
    pub(super) hit_amount: f64,
}

impl Application {
    /// An application by `source` of plain potency, without a hit.
    const fn plain(source: u64) -> Self {
        Self {
            source,
            origin: Origin::World,
            potency: PLAIN_POTENCY,
            duration_ms: None,
            hit_amount: 0.0,
        }
    }
}

/// One effect a holder has.
#[derive(Debug, Clone, PartialEq)]
struct Held {
    crc: u32,
    key: u16,
    source: u64,
    origin: Origin,
    /// When it was added (server ms).
    added_ms: u64,
    /// When it ends; `None`: until something removes it.
    ends_ms: Option<u64>,
    /// The potency of one stack.
    potency: f64,
    stacks: u8,
    applications: u8,
    /// When its next vitals change comes.
    next_tick_ms: Option<u64>,
    hit_amount: f64,
    hits_taken: u32,
    /// What a save and a handoff keep of it: set for a used consumable's effect.
    kept: Option<Kept>,
}

/// What a save and a handoff keep of a used consumable's or a spent token's effect (world
/// migration 0026; retail `target-lock-test`: `FoodRecoveryT2` held with 303.5 s left 1.5 s
/// after the login; the `Token_*` boosts have `ReapplyAfterPersistenceReload`, and
/// `Playthrough_Part_02` held a `Token_Proficiency_1` from an earlier session).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    /// The `ConsumableID` of the consumable that added it, the entitlement of the token, or
    /// the game event ([`SimWorld::add_event_effect`]).
    consumable_id: String,
    /// Its `StatusID`.
    status_id: String,
    /// `DisablePauseOnPersist`.
    runs_offline: bool,
}

/// One vitals change of a holder's effect.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct VitalsTick {
    /// What applied the effect.
    pub(super) source: u64,
    /// The health it gives (below 0: it takes).
    pub(super) health: f64,
    /// The stamina it gives.
    pub(super) stamina: f64,
    /// The `IntID` of its damage type.
    pub(super) damage_type: Option<u8>,
}

/// The clock of the owner's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EffectClock {
    /// The server time of the own spawn (the start of the own clock).
    pub(super) spawned_ms: Option<u64>,
}

impl EffectClock {
    /// The 30 Hz own tick at server time `at_ms`, below 2^16.
    fn tick(self, at_ms: u64) -> u64 {
        let since_ms = self
            .spawned_ms
            .map_or(0, |spawned| at_ms.saturating_sub(spawned));
        (SPAWN_TICK + since_ms * TICKS_PER_SECOND / MS_PER_SECOND) % TICK_WRAP
    }
}

/// The status effects of one holder.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct StatusEffects {
    held: Vec<Held>,
    /// The effects changed since the last state.
    changed: bool,
    /// The holder was dead at the last tick.
    dead: bool,
    /// The equip load whose effects it holds.
    equip_load: Option<EquipLoad>,
    /// The effects its worn perks hold (effect, potency), by effect.
    perk_effects: Vec<(u32, f64)>,
    /// The effects the trophies of its houses hold (effect, potency), by effect.
    trophy_effects: Vec<(u32, f64)>,
    /// The newest state, and whether its client has not got it yet.
    state: Option<StatusEffectsState>,
    state_due: bool,
    /// The running lifestyle buffs of the territory the holder is in (CRC-32 of the lowercase
    /// buff id, end in ns since 1970-01-01), by end; `None` outside every territory.
    territory_effects: Option<Vec<(u32, u64)>>,
    /// The maps of the newest state were not empty: an emptied map is sent once more, empty.
    local_shown: bool,
    lightweight_shown: bool,
    /// The effects applied since the last [`Self::take_applied`], by CRC-32, one per application.
    applied: Vec<u32>,
}

impl StatusEffects {
    fn index(&self, crc: u32) -> Option<usize> {
        self.held.iter().position(|held| held.crc == crc)
    }

    /// Whether it holds effect `crc`.
    pub(super) fn holds(&self, crc: u32) -> bool {
        self.index(crc).is_some()
    }

    /// It passes the status effect test `test` (`IfHasStatusEffect`) of the player whose
    /// number is `owner`: the stacks of the effects the test names (by id, else by category; a
    /// test with neither names none), of those the player applied when the test asks for its
    /// own, compare with the test's stack size as it says, or are more than none.
    pub(super) fn holds_test(
        &self,
        rules: &StatusEffectRules,
        test: &StatusTest,
        owner: u64,
    ) -> bool {
        EffectMatch::of_test(test).is_some_and(|matched| {
            test.holds_stacks(self.stacks_of(rules, &matched, test.owned_only.then_some(owner)))
        })
    }

    /// The stacks of its effects that `matched` names (by `StatusID` or category), of those
    /// `source` applied when it names one.
    pub(super) fn stacks_of(
        &self,
        rules: &StatusEffectRules,
        matched: &EffectMatch,
        source: Option<u64>,
    ) -> u32 {
        self.held
            .iter()
            .filter(|held| source.is_none_or(|source| held.source == source))
            .filter(|held| matched.matches(rules, held.crc))
            .map(|held| u32::from(held.stacks))
            .sum()
    }

    /// The equip load whose effects it holds.
    pub(super) const fn equip_load(&self) -> Option<EquipLoad> {
        self.equip_load
    }

    /// The rules of the effects it holds.
    fn rules<'a>(
        &'a self,
        rules: &'a StatusEffectRules,
    ) -> impl Iterator<Item = &'a StatusEffectRule> {
        self.held.iter().filter_map(move |held| rules.get(held.crc))
    }

    /// The duration `ms` of `rule` after the `EffectDurationMods` of the held effects for its
    /// categories, at most its `DurationMax`.
    fn scaled_duration(&self, rules: &StatusEffectRules, rule: &StatusEffectRule, ms: u64) -> u64 {
        let factor: f64 = self
            .rules(rules)
            .flat_map(|held| &held.duration_mods)
            .filter(|(category, _)| rule.has_category(category))
            .map(|(_, value)| 1.0 + value)
            .product();
        // A duration of hours at most.
        let scaled = (ms as f64 * factor.max(0.0)).round() as u64;
        rule.duration_max_ms.map_or(scaled, |max| scaled.min(max))
    }

    /// The potency of `held` (of `rule`): one stack's times the stacks, at most `PotencyMax`,
    /// times its [`Self::potency_factor`].
    fn potency(&self, rules: &StatusEffectRules, held: &Held, rule: &StatusEffectRule) -> f64 {
        let stacked = held.potency * f64::from(held.stacks);
        let stacked = rule.potency_max.map_or(stacked, |max| stacked.min(max));
        stacked * self.potency_factor(rules, rule)
    }

    /// One plus the `EffectPotencyMods` of the held effects other than `rule`'s for its
    /// categories, multiplied.
    fn potency_factor(&self, rules: &StatusEffectRules, rule: &StatusEffectRule) -> f64 {
        self.held
            .iter()
            .filter(|other| other.crc != rule.crc)
            .filter_map(|other| rules.get(other.crc))
            .flat_map(|other| &other.potency_mods)
            .filter(|(category, _)| rule.has_category(category))
            .map(|(_, value)| 1.0 + value)
            .product()
    }

    /// The multiple the held effects give the vitals changes of the effect named `id` (a
    /// `StatusID`): its [`Self::potency_factor`], 1 for an id the data does not have. Retail
    /// `general-other-01`: a `FoodRecoveryT2` heal was 187.03 at 502.111 s and 561.10 (3 times)
    /// at 1212.654 s and 1214.685 s, while `Status_OutOfCombat_PassiveRegen` (`PassiveFoodRegen=2`)
    /// ran.
    pub(super) fn potency_scale(&self, rules: &StatusEffectRules, id: &str) -> f64 {
        rules
            .by_id(id)
            .map_or(PLAIN_POTENCY, |rule| self.potency_factor(rules, rule))
    }

    /// Adds effect `crc` by `application` at server time `now_ms`: a new effect, or one more
    /// stack and application of a held one. `false`, changing nothing, for an unknown effect, a
    /// dead holder the effect does not allow, or an effect a held one blocks (its
    /// `AntirequisiteEffectCategories`: the holder's immunity). Its application ends the held
    /// effects it removes (`RemoveStatusEffects`, `RemoveStatusEffectCategories`).
    pub(super) fn add(
        &mut self,
        rules: &StatusEffectRules,
        crc: u32,
        application: Application,
        now_ms: u64,
    ) -> bool {
        let Some(rule) = rules.get(crc) else {
            return false;
        };
        if self.dead && !rule.allow_add_if_dead {
            return false;
        }
        let blocked = self.rules(rules).any(|held| {
            held.categories
                .iter()
                .any(|category| rule.blocked_by.contains(category))
        });
        if blocked {
            return false;
        }
        self.held.retain(|held| {
            held.crc == crc
                || !rules.get(held.crc).is_some_and(|held_rule| {
                    rule.remove_effects.contains(&held_rule.crc)
                        || held_rule
                            .categories
                            .iter()
                            .any(|category| rule.remove_categories.contains(category))
                })
        });
        let duration_ms = application
            .duration_ms
            .or(rule.duration_ms)
            .map(|ms| self.scaled_duration(rules, rule, ms));
        let ends_ms = duration_ms.map(|ms| now_ms.saturating_add(ms));
        match self.index(crc) {
            Some(index) => {
                let held = &mut self.held[index];
                held.stacks = held.stacks.saturating_add(1).min(rule.stack_max);
                // The wire count is one byte.
                held.applications = held.applications.wrapping_add(1);
                if rule.stack_duration {
                    held.ends_ms = match (held.ends_ms, duration_ms) {
                        (Some(end), Some(ms)) => Some(end.max(now_ms).saturating_add(ms)),
                        (_, _) => ends_ms,
                    };
                } else if rule.refresh_duration {
                    held.ends_ms = ends_ms;
                }
                held.source = application.source;
                held.potency = application.potency;
                held.hit_amount = application.hit_amount;
            }
            None => self.held.push(Held {
                crc,
                key: rule.key,
                source: application.source,
                origin: application.origin,
                added_ms: now_ms,
                ends_ms,
                potency: application.potency,
                stacks: rule.initial_stacks.unwrap_or(1).min(rule.stack_max),
                applications: 1,
                next_tick_ms: rule
                    .tick_ms
                    .map(|_| now_ms.saturating_add(rule.first_tick_ms)),
                hit_amount: application.hit_amount,
                hits_taken: 0,
                kept: None,
            }),
        }
        self.changed = true;
        self.applied.push(crc);
        true
    }

    /// The effects applied since the last call, one per application, oldest first: the
    /// `OnStatusEffectApplied` events of the holder's passives
    /// ([`SimWorld::run_applied_passives`]).
    pub(super) fn take_applied(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.applied)
    }

    /// The abilities its held effects equip (`EquipAbility`), one per held effect.
    pub(super) fn equip_abilities<'a>(&self, rules: &'a StatusEffectRules) -> Vec<&'a str> {
        self.held
            .iter()
            .filter_map(|held| rules.get(held.crc)?.equip_ability.as_deref())
            .collect()
    }

    /// When the held effect `crc` ends (server ms); `None` when it is not held or has no end.
    pub(super) fn ends_ms(&self, crc: u32) -> Option<u64> {
        self.held
            .iter()
            .find(|held| held.crc == crc)
            .and_then(|held| held.ends_ms)
    }

    /// How many times the held effect `crc` was applied (the wire's count); `None` when it is
    /// not held.
    #[cfg(test)]
    pub(super) fn applications(&self, crc: u32) -> Option<u8> {
        self.held
            .iter()
            .find(|held| held.crc == crc)
            .map(|held| held.applications)
    }

    /// Marks the held effect of `rule` as one that consumable `consumable_id` (or the token of
    /// that entitlement) added: a save and a handoff keep it.
    fn keep(&mut self, rule: &StatusEffectRule, consumable_id: &str) {
        if let Some(index) = self.index(rule.crc) {
            self.held[index].kept = Some(Kept {
                consumable_id: consumable_id.to_owned(),
                status_id: rule.id.clone(),
                runs_offline: rule.runs_offline,
            });
        }
    }

    /// The held effects of used consumables that have an end, as a save and a handoff keep
    /// them; `repeat` gives the next change and the end (server ms) of the running repeats of
    /// the consumable's vitals change of a `StatusID`.
    pub(super) fn kept(
        &self,
        repeat: impl Fn(&str) -> Option<(u64, u64)>,
    ) -> Vec<PlayerStatusEffect> {
        self.held
            .iter()
            .filter_map(|held| {
                let kept = held.kept.as_ref()?;
                Some(PlayerStatusEffect {
                    consumable_id: kept.consumable_id.clone(),
                    status_id: kept.status_id.clone(),
                    ends_ns: unix_ns(held.ends_ms?),
                    stacks: held.stacks,
                    runs_offline: kept.runs_offline,
                    repeat: repeat(&kept.status_id).map(|(next_ms, ends_ms)| EffectRepeat {
                        next_ns: unix_ns(next_ms),
                        ends_ns: unix_ns(ends_ms),
                    }),
                })
            })
            .collect()
    }

    /// Holds again, from server time `now_ms`, the kept effect `kept` that a consumable or a
    /// token added, as it was: its end, stacks and the potency `potency` of one stack, applied
    /// by `source`. `false`, changing nothing, for an effect the data does not have, one that
    /// ended, or one it already holds.
    fn restore(
        &mut self,
        rules: &StatusEffectRules,
        kept: &PlayerStatusEffect,
        potency: f64,
        source: u64,
        now_ms: u64,
    ) -> bool {
        let Some(rule) = rules.by_id(&kept.status_id) else {
            return false;
        };
        let ends_ms = server_ms_of(kept.ends_ns);
        if ends_ms <= now_ms || self.holds(rule.crc) {
            return false;
        }
        self.held.push(Held {
            crc: rule.crc,
            key: rule.key,
            source,
            origin: Origin::Consumable,
            added_ms: now_ms,
            ends_ms: Some(ends_ms),
            potency,
            stacks: kept.stacks.clamp(1, rule.stack_max.max(1)),
            applications: 1,
            next_tick_ms: rule
                .tick_ms
                .map(|_| now_ms.saturating_add(rule.first_tick_ms)),
            hit_amount: 0.0,
            hits_taken: 0,
            kept: Some(Kept {
                consumable_id: kept.consumable_id.clone(),
                status_id: rule.id.clone(),
                runs_offline: rule.runs_offline,
            }),
        });
        self.changed = true;
        true
    }

    /// Adds the effect `id` (a `StatusID`) that `source` starts (the entitlement of a spent
    /// token, or a game event: [`SimWorld::add_event_effect`]), applied by `holder` at server
    /// time `now_ms` ([`Self::add`]); a save and a handoff keep it as `source`'s. `false` for
    /// an id the data does not have.
    pub(super) fn add_kept(
        &mut self,
        rules: &StatusEffectRules,
        source: &str,
        id: &str,
        holder: u64,
        now_ms: u64,
    ) -> bool {
        let Some(rule) = rules.by_id(id) else {
            return false;
        };
        let added = self.add(rules, rule.crc, Application::plain(holder), now_ms);
        if added {
            self.keep(rule, source);
        }
        added
    }

    /// Holds the effect `id` (a `StatusID`) while `on`, applied by `holder` at server time
    /// `now_ms`, and ends it otherwise (a rule of the world, such as `PvP_Flag_Bonus` while a PvP
    /// flag is on).
    pub(super) fn hold_while(
        &mut self,
        rules: &StatusEffectRules,
        id: &str,
        on: bool,
        holder: u64,
        now_ms: u64,
    ) {
        let Some(rule) = rules.by_id(id) else {
            return;
        };
        match (on, self.holds(rule.crc)) {
            (true, false) => {
                self.add(rules, rule.crc, Application::plain(holder), now_ms);
            }
            (false, true) => self.remove(rule.crc),
            _ => {}
        }
    }

    /// Adds the effect named `id` (a `StatusID`) of potency `potency`, applied by `source`, at
    /// server time `now_ms` ([`Self::add`]); `false` for an id the data does not have.
    pub(super) fn add_by_id(
        &mut self,
        rules: &StatusEffectRules,
        id: &str,
        potency: f64,
        source: u64,
        now_ms: u64,
    ) -> bool {
        let application = Application {
            potency,
            ..Application::plain(source)
        };
        self.add_named(rules, id, application, now_ms)
    }

    /// Adds the effect named `id` of a spell of `source` at server time `now_ms`
    /// ([`Self::add`]); `false` for an id the data does not have. `hit_amount` is the spell's
    /// hit: an effect with `HealthModifierDamageBased` (the life staff heals) changes the
    /// health by its share of it.
    pub(super) fn add_spell_effect(
        &mut self,
        rules: &StatusEffectRules,
        id: &str,
        source: u64,
        hit_amount: f64,
        now_ms: u64,
    ) -> bool {
        let application = Application {
            hit_amount,
            ..Application::plain(source)
        };
        self.add_named(rules, id, application, now_ms)
    }

    /// Adds the effect named `id` of `source` that a hit of `hit_amount` set off at server time
    /// `now_ms` ([`Self::add`]): an effect with `HealthModifierDamageBased` changes the health by
    /// its share of that hit. `false` for an id the data does not have.
    pub(super) fn add_by_hit(
        &mut self,
        rules: &StatusEffectRules,
        id: &str,
        (source, hit_amount): (u64, f64),
        now_ms: u64,
    ) -> bool {
        let application = Application {
            hit_amount,
            ..Application::plain(source)
        };
        self.add_named(rules, id, application, now_ms)
    }

    /// Adds the effect named `id` by `application` ([`Self::add`]); `false` for an id the data
    /// does not have.
    fn add_named(
        &mut self,
        rules: &StatusEffectRules,
        id: &str,
        application: Application,
        now_ms: u64,
    ) -> bool {
        rules
            .by_id(id)
            .is_some_and(|rule| self.add(rules, rule.crc, application, now_ms))
    }

    /// Ends held effect `crc` at server time `now_ms`, before its time: its `OnEndStatusEffect`
    /// effects follow, applied by `source` (Inferred: an action's `EffectsToRemoveOnExit`
    /// ends its effect as its time would). Nothing for an effect it does not hold.
    pub(super) fn end(&mut self, rules: &StatusEffectRules, crc: u32, source: u64, now_ms: u64) {
        let Some(rule) = rules.get(crc).filter(|_| self.holds(crc)) else {
            return;
        };
        self.remove(crc);
        for follow in &rule.on_end {
            self.add(rules, *follow, Application::plain(source), now_ms);
        }
    }

    /// Takes held effect `crc` off `holder` at server time `now_ms` as an action's
    /// `ModifyStatusEffects` removal asks: with `one_stack` (`OnlyRemoveOneStack`) one stack
    /// comes off and the effect stays while it has stacks left; with `owned_only`
    /// (`OnlyRemoveOwnedStatusEffects`) only an effect that `holder` applied comes off. A whole
    /// removal ends the effect ([`Self::end`]). Nothing for an effect it does not hold.
    pub(super) fn take_off(
        &mut self,
        rules: &StatusEffectRules,
        crc: u32,
        holder: u64,
        (one_stack, owned_only): (bool, bool),
        now_ms: u64,
    ) {
        let Some(index) = self.index(crc) else {
            return;
        };
        let held = &mut self.held[index];
        if owned_only && held.source != holder {
            return;
        }
        if one_stack && held.stacks > 1 {
            held.stacks -= 1;
            self.changed = true;
            return;
        }
        self.end(rules, crc, holder, now_ms);
    }

    /// Takes `count` applications of held effect `crc` back: the effect stays while it has
    /// applications left, and ends (as [`Self::remove`]) when it has none. An effect area that a
    /// holder leaves takes back the applications it gave ([`super::effect_areas`]).
    ///
    /// **Observed** (`99a_msq_05_unblockfountain`, the own `ApplyCurseL1` of the Everfall curse
    /// patches, local map): the wire count rose 1, 2, 3, 4 (104.353 s to 106.236 s) and fell to 1
    /// at 108.389 s, and from 3 to 2 at 111.636 s, with the effect held all the time; the effect
    /// went at 161.374 s and its next application, 171.007 s, was 1 again.
    pub(super) fn withdraw(&mut self, crc: u32, count: u8) {
        let Some(index) = self.index(crc) else {
            return;
        };
        let held = &mut self.held[index];
        if held.applications > count {
            held.applications -= count;
            self.changed = true;
        } else {
            self.remove(crc);
        }
    }

    pub(super) fn remove(&mut self, crc: u32) {
        let before = self.held.len();
        self.held.retain(|held| held.crc != crc);
        self.changed |= self.held.len() != before;
    }

    /// Ends the held effects of any of `categories` (lowercase: a consumable's
    /// `RemoveStatusEffectCategories`).
    pub(super) fn remove_categories(&mut self, rules: &StatusEffectRules, categories: &[String]) {
        if categories.is_empty() {
            return;
        }
        self.remove_where(rules, |rule| {
            rule.categories
                .iter()
                .any(|category| categories.contains(category))
        });
    }

    /// Ends the held effects whose rule `ends` picks.
    fn remove_where(
        &mut self,
        rules: &StatusEffectRules,
        ends: impl Fn(&StatusEffectRule) -> bool,
    ) {
        let before = self.held.len();
        self.held
            .retain(|held| !rules.get(held.crc).is_some_and(&ends));
        self.changed |= self.held.len() != before;
    }

    /// The holder took a hit: the effects that end after a number of hits taken count it
    /// (`StopOnHitCount` with `OnHitTaken`; retail ended `Status_OutOfCombat_PassiveRegen` at the
    /// first hit).
    pub(super) fn hit_taken(&mut self, rules: &StatusEffectRules) {
        let before = self.held.len();
        self.held.retain_mut(|held| {
            let Some(stop) = rules.get(held.crc).and_then(|rule| rule.stop_on_hits_taken) else {
                return true;
            };
            held.hits_taken += 1;
            held.hits_taken < stop
        });
        self.changed |= self.held.len() != before;
    }

    /// The holder is `dead` now, at server time `now_ms`: a death ends the effects with
    /// `RemoveOnDeath` and adds the `OnDeathStatusEffect`s of the held ones, a new life ends
    /// those with `RemoveOnRespawn`.
    pub(super) fn set_dead(&mut self, rules: &StatusEffectRules, dead: bool, now_ms: u64) {
        if dead == self.dead {
            return;
        }
        if dead {
            // The effects a death adds (`OnDeathStatusEffect`) come from the effects held at it,
            // and go on while the holder still counts as alive.
            let added: Vec<(u32, u64)> = self
                .held
                .iter()
                .filter_map(|held| Some((rules.get(held.crc)?, held.source)))
                .flat_map(|(rule, source)| rule.on_death.iter().map(move |crc| (*crc, source)))
                .collect();
            self.remove_where(rules, |rule| rule.remove_on_death);
            for (crc, source) in added {
                self.add(rules, crc, Application::plain(source), now_ms);
            }
        } else {
            self.remove_where(rules, |rule| rule.remove_on_respawn);
        }
        self.dead = dead;
    }

    /// The vitals changes due at server time `now_ms` for a holder of `max_health`, the effects
    /// that ended gone; the effects their changes and ends add (`OnTickStatusEffect`,
    /// `OnEndStatusEffect`) are added. A consumable's effects change no vitals here.
    pub(super) fn tick(
        &mut self,
        rules: &StatusEffectRules,
        now_ms: u64,
        max_health: f64,
    ) -> Vec<VitalsTick> {
        let mut changes = Vec::new();
        let mut follow_ups: Vec<(u32, u64)> = Vec::new();
        // A heal is scaled by the held `HealMod`s, the out-of-combat regen also by the
        // `HealthRate`s (and stops under `NoHealthRegen`).
        let heal_scale = self.heal_scale(rules, false);
        let regen_scale = heal_scale * self.health_regen_scale(rules);
        for index in 0..self.held.len() {
            let held = &self.held[index];
            let Some(rule) = rules.get(held.crc) else {
                continue;
            };
            let (Some(every_ms), Some(mut next_ms)) = (rule.tick_ms, held.next_tick_ms) else {
                continue;
            };
            let potency = self.potency(rules, held, rule);
            let ends_ms = held.ends_ms;
            let (source, origin, hit_amount) = (held.source, held.origin, held.hit_amount);
            while next_ms <= now_ms && ends_ms.is_none_or(|ends| next_ms <= ends) {
                if origin == Origin::World && rule.changes_vitals() {
                    let health = (rule.health
                        + rule.health_share * max_health
                        + rule.hit_share * hit_amount)
                        * potency;
                    let scale = match (health > 0.0, rule.id == OUT_OF_COMBAT_REGEN) {
                        (false, _) => PLAIN_POTENCY,
                        (true, false) => heal_scale,
                        (true, true) => regen_scale,
                    };
                    changes.push(VitalsTick {
                        source,
                        health: health * scale,
                        stamina: rule.stamina * potency,
                        damage_type: rule.damage_type,
                    });
                }
                follow_ups.extend(rule.on_tick.iter().map(|crc| (*crc, source)));
                next_ms = next_ms.saturating_add(every_ms);
            }
            self.held[index].next_tick_ms = Some(next_ms);
        }
        let mut ended = Vec::new();
        self.held.retain(|held| {
            let over = held.ends_ms.is_some_and(|ends| ends <= now_ms);
            if over {
                ended.push((held.crc, held.source));
            }
            !over
        });
        if !ended.is_empty() {
            self.changed = true;
        }
        for (crc, source) in ended {
            if let Some(rule) = rules.get(crc) {
                follow_ups.extend(rule.on_end.iter().map(|follow| (*follow, source)));
            }
        }
        for (crc, source) in follow_ups {
            self.add(rules, crc, Application::plain(source), now_ms);
        }
        changes
    }

    /// The share of a hit of damage type `tag` the held effects let through: one less their
    /// absorption (`Abs*`) plus their weakness (`WKN*`), at least 0 (Inferred: the two add, as
    /// the stance pair `Greatsword_Stance_Offense` 0.15 and `_Defense` -0.15 of one type does).
    pub(super) fn taken_share(&self, rules: &StatusEffectRules, tag: u8) -> f64 {
        let absorbed = self.sum_by_type(rules, tag, |rule| &rule.absorption);
        let weakness = self.sum_by_type(rules, tag, |rule| &rule.weakness);
        (PLAIN_POTENCY - absorbed + weakness).max(0.0)
    }

    /// One plus the sum of `value` over the held effects, at least 0: the multiple of a rate the
    /// effects raise or lower.
    fn scale_of(&self, rules: &StatusEffectRules, value: impl Fn(&StatusEffectRule) -> f64) -> f64 {
        (PLAIN_POTENCY + self.sum_of(rules, value)).max(0.0)
    }

    /// The multiple of the holder's stamina regen (`StaminaRate`: the exhaust effects).
    pub(super) fn stamina_regen_scale(&self, rules: &StatusEffectRules) -> f64 {
        self.scale_of(rules, |rule| rule.stamina_rate)
    }

    /// The multiple of the stamina the holder's hits take from a blocker
    /// (`StaminaDamageModifier`: the mob empower buffs).
    pub(super) fn block_stamina_scale(&self, rules: &StatusEffectRules) -> f64 {
        self.scale_of(rules, |rule| rule.block_stamina_mod)
    }

    /// The points the held effects add to attribute `index` (`MOD*`, in
    /// `ATTRIBUTE_NAMES` order: food), at least 0 in sum.
    pub(super) fn attribute_bonus(&self, rules: &StatusEffectRules, index: usize) -> u32 {
        let points = self.sum_of(rules, |rule| {
            // Attribute points: a few dozen.
            rule.attribute_mods.get(index).copied().unwrap_or(0) as f64
        });
        // A few dozen points.
        points.max(0.0).round() as u32
    }

    /// The chance and the damage share the held effects add to the holder's crits
    /// (`CritChanceModifier`, `CritDamageModifier`).
    pub(super) fn crit_mods(&self, rules: &StatusEffectRules) -> (f64, f64) {
        (
            self.sum_of(rules, |rule| rule.crit_chance),
            self.sum_of(rules, |rule| rule.crit_damage),
        )
    }

    /// The multiple of a heal the holder gets (`HealMod`; a consumable's heal also
    /// `ConsumableHealMod`, any other heal `NonConsumableHealMod`: retail `general-other-01`
    /// healed 356.69 a second in its own Sacred Ground while it held `Upgrade2`'s 0.5 and the
    /// staff passive's 0.1, see [`nw_content::attribute_damage::AttributeDamage::heal_scaling`]).
    pub(super) fn heal_scale(&self, rules: &StatusEffectRules, consumable: bool) -> f64 {
        self.scale_of(rules, |rule| {
            rule.heal_mod
                + if consumable {
                    rule.consumable_heal_mod
                } else {
                    rule.non_consumable_heal_mod
                }
        })
    }

    /// The multiple of the heals the holder gives whose effect scales with the healer
    /// (`HealScalingValueMultiplier`, each times its potency: 3 stacks of
    /// `ATB_Foc_Bonus_250_1_Effect` 0.03, `Status_StatSwap_OutgoingHealing` of a gear score 625
    /// weapon 0.012). Inferred: it multiplies the whole heal (the fit of
    /// [`nw_content::attribute_damage::AttributeDamage::heal_scaling`]).
    pub(super) fn outgoing_heal_scale(&self, rules: &StatusEffectRules) -> f64 {
        self.scale_of(rules, |rule| rule.outgoing_heal_mod)
    }

    /// The multiple of the holder's armor against a hit of physical (`true`) or elemental damage
    /// (`PhysicalArmor`, `ElementalArmor`: the rend effects).
    pub(super) fn armor_scale(&self, rules: &StatusEffectRules, physical: bool) -> f64 {
        self.scale_of(rules, |rule| {
            if physical {
                rule.physical_armor
            } else {
                rule.elemental_armor
            }
        })
    }

    /// The multiple of the holder's health regen (`HealthRate`; 0 under `NoHealthRegen`).
    pub(super) fn health_regen_scale(&self, rules: &StatusEffectRules) -> f64 {
        if self.control(rules).no_health_regen {
            return 0.0;
        }
        self.scale_of(rules, |rule| rule.health_rate)
    }

    /// The held effects as a mob's tree and body read them: their ids, their categories, what
    /// they keep it from doing and the sum of their `StaminaRate` (its guard's regen).
    pub(super) fn held_view(&self, rules: &StatusEffectRules) -> HeldEffects {
        // A rate of a few units.
        #[allow(clippy::cast_possible_truncation, reason = "a rate of a few units")]
        let stamina_rate = self.sum_of(rules, |rule| rule.stamina_rate) as f32;
        // A share of 1 or less.
        #[allow(clippy::cast_possible_truncation, reason = "a share of 1 or less")]
        let stagger_reduction = self.sum_of(rules, |rule| rule.stagger_reduction) as f32;
        let mut held = HeldEffects {
            control: self.control(rules),
            stamina_rate,
            stagger_reduction,
            ..HeldEffects::default()
        };
        for rule in self.rules(rules) {
            held.effects.push(rule.id.clone());
            held.categories.extend(rule.categories.iter().cloned());
        }
        held
    }

    /// What the held effects keep the holder from doing.
    pub(super) fn control(&self, rules: &StatusEffectRules) -> Control {
        self.control_where(rules, |_| true)
    }

    /// What the held effects that `counted` keeps keep the holder from doing.
    pub(super) fn control_where(
        &self,
        rules: &StatusEffectRules,
        counted: impl Fn(&StatusEffectRule) -> bool,
    ) -> Control {
        self.rules(rules)
            .filter(|rule| counted(rule))
            .fold(Control::default(), |control, rule| {
                control.with(rule.control)
            })
    }

    /// The jump modifier of the held jump pad effect (`JumpModType`, `JumpModScalar`), if any.
    /// The client takes one at a time ("The player should only gain a single jump type of status
    /// effects at a time", `FUN_1448a71c0`); the first held one stands for it.
    pub(super) fn jump_modifier(&self, rules: &StatusEffectRules) -> Option<JumpModifier> {
        self.rules(rules).find_map(|rule| rule.jump)
    }

    /// The holder went to death's door: the effects with `RemoveOnDeathsDoor` end.
    pub(super) fn deaths_door(&mut self, rules: &StatusEffectRules) {
        self.remove_where(rules, |rule| rule.remove_on_deaths_door);
    }

    /// The multiple the held effects give the holder's hits of damage type `tag` (`Dmg*`).
    pub(super) fn damage_scale(&self, rules: &StatusEffectRules, tag: u8) -> f64 {
        (1.0 + self.sum_by_type(rules, tag, |rule| &rule.damage_mods)).max(0.0)
    }

    /// The gathering efficiency the held effects add to gathers of tradeskill `tradeskill`
    /// (`EFF_*`: food and the music buffs, `MusicBuff_GatheringSpeed_*` 0.75).
    pub(super) fn gather_efficiency(&self, rules: &StatusEffectRules, tradeskill: &str) -> f64 {
        self.sum_of(rules, |rule| {
            rule.gather_efficiency
                .iter()
                .filter(|(skill, _)| skill.eq_ignore_ascii_case(tradeskill))
                .map(|(_, value)| *value)
                .sum()
        })
    }

    /// The bag weight shares of the held effects (`ItemClassWeightMods`: lowercase item class,
    /// share times the effect's potency; the bag perks' `Status_Perk_Bags_*Weight` -0.05).
    pub(super) fn item_weight_mods(&self, rules: &StatusEffectRules) -> Vec<(String, f64)> {
        self.held
            .iter()
            .filter_map(|held| Some((held, rules.get(held.crc)?)))
            .flat_map(|(held, rule)| {
                let potency = self.potency(rules, held, rule);
                rule.item_weight_mods
                    .iter()
                    .map(move |(class, share)| (class.clone(), share * potency))
            })
            .collect()
    }

    /// What the held effects add to the holder's encumbrance limit (`Encumbrance`: the
    /// encumbrance potions, `MajorPotionEncumbrance` 500), each times its potency.
    pub(super) fn encumbrance(&self, rules: &StatusEffectRules) -> f64 {
        self.sum_of(rules, |rule| rule.encumbrance)
    }

    /// The chance the held effects give a gather of gathering tradeskill `tradeskill` to be
    /// done in a single swing (`INS*`, [`nw_content::status_effects::RewardMods::instant_gather`]).
    pub(super) fn instant_gather_chance(&self, rules: &StatusEffectRules, tradeskill: &str) -> f64 {
        self.sum_of(rules, |rule| rule.rewards.instant_gather_chance(tradeskill))
    }

    /// The gear score the held effects add to the least and the most gear score of crafts of
    /// tradeskill `tradeskill` (`MGS_*`, `MaxGS_*`: the `FoodArmorer*` meals 5 to 15).
    pub(super) fn craft_gear_score(
        &self,
        rules: &StatusEffectRules,
        tradeskill: &str,
    ) -> (f64, f64) {
        let column = |most: bool| {
            self.sum_of(rules, |rule| {
                rule.craft_gear_score
                    .iter()
                    .filter(|(skill, _, _)| skill.eq_ignore_ascii_case(tradeskill))
                    // Gear scores of a few tens.
                    .map(|(_, least, top)| (if most { *top } else { *least }) as f64)
                    .sum()
            })
        };
        (column(false), column(true))
    }

    /// The multiple the held effects give a gain of `kind` of categorical progression `id`: one
    /// plus their shares for it (`EXP_*`, `EXPCategoricalProgression`) and for its kind
    /// (`TerritoryStandingMod`, `FactionReputationMod`, `FactionTokensMod`, `AzothMod`); see
    /// [`nw_content::status_effects::RewardMods`] for the retail numbers.
    pub(super) fn gain_scale(&self, rules: &StatusEffectRules, id: &str, kind: GainKind) -> f64 {
        self.scale_of(rules, |rule| {
            let rewards = &rule.rewards;
            let of_kind = match kind {
                GainKind::Progression => 0.0,
                GainKind::Standing => rewards.territory_standing,
                GainKind::FactionReputation => rewards.faction_reputation,
                GainKind::FactionTokens => rewards.faction_tokens,
                GainKind::Azoth => rewards.azoth,
            };
            rewards.progression_share(id) + of_kind
        })
    }

    /// The multiple the held effects give the yield of gathers of tradeskill `tradeskill`
    /// (`MULT_*`: `Token_Proficiency_1` 0.1, the tool and armor yield perks).
    pub(super) fn yield_scale(&self, rules: &StatusEffectRules, tradeskill: &str) -> f64 {
        self.scale_of(rules, |rule| rule.rewards.yield_share(tradeskill))
    }

    /// The luck the held effects give the loot rolls of tradeskill `tradeskill` (`ROL_*`:
    /// `PvP_Flag_Bonus` 3000 for each gathering tradeskill), or, for `None`, the other rolls
    /// (`GlobalRollMod`: `PvP_Flag_Bonus` 1000), on the tables' `MaxRoll` scale; at least 0.
    pub(super) fn luck(&self, rules: &StatusEffectRules, tradeskill: Option<&str>) -> u32 {
        let luck = self.sum_of(rules, |rule| match tradeskill {
            Some(tradeskill) => rule.rewards.luck_of(tradeskill),
            None => rule.rewards.global_luck,
        });
        // A luck of a few thousand on a 100,000 roll.
        luck.max(0.0).round() as u32
    }

    /// The loot tags the held effects give the holder's loot rolls (`LootTags`).
    pub(super) fn loot_tags(&self, rules: &StatusEffectRules) -> Vec<String> {
        self.rules(rules)
            .flat_map(|rule| rule.rewards.loot_tags.iter().cloned())
            .collect()
    }

    /// The sum over the held effects of `value`, each times its potency.
    fn sum_of(&self, rules: &StatusEffectRules, value: impl Fn(&StatusEffectRule) -> f64) -> f64 {
        self.held
            .iter()
            .filter_map(|held| Some((held, rules.get(held.crc)?)))
            .map(|(held, rule)| value(rule) * self.potency(rules, held, rule))
            .sum()
    }

    /// The sum over the held effects of their `values` for damage type `tag`, each times its
    /// potency.
    fn sum_by_type(
        &self,
        rules: &StatusEffectRules,
        tag: u8,
        values: impl Fn(&StatusEffectRule) -> &Vec<(u8, f64)>,
    ) -> f64 {
        self.held
            .iter()
            .filter_map(|held| Some((held, rules.get(held.crc)?)))
            .map(|(held, rule)| {
                let potency = self.potency(rules, held, rule);
                values(rule)
                    .iter()
                    .filter(|(own, _)| *own == tag)
                    .map(|(_, value)| value * potency)
                    .sum::<f64>()
            })
            .sum()
    }

    /// Keeps the held equip-load effects those of `load` (`EQUIP_LOAD_EFFECTS` with the load's
    /// suffix; an overburdened load has none), at server time `now_ms`; `holder` adds them.
    pub(super) fn set_equip_load(
        &mut self,
        rules: &StatusEffectRules,
        load: EquipLoad,
        holder: u64,
        now_ms: u64,
    ) {
        if self.equip_load == Some(load) {
            return;
        }
        if let Some(old) = self.equip_load {
            for crc in equip_load_effects(rules, old) {
                self.remove(crc);
            }
        }
        self.equip_load = Some(load);
        for crc in equip_load_effects(rules, load) {
            self.add(rules, crc, Application::plain(holder), now_ms);
        }
    }

    /// The running lifestyle buffs of the territory the holder is in are `buffs` (`None`
    /// outside every territory); the next state carries them when they changed.
    pub(super) fn set_territory_effects(&mut self, buffs: Option<Vec<(u32, u64)>>) {
        if self.territory_effects != buffs {
            self.territory_effects = buffs;
            self.changed = true;
        }
    }

    /// Keeps the held perk effects those of `wanted` (effect, potency, by effect), added by
    /// `holder` at server time `now_ms`: an effect whose potency changed goes and comes back,
    /// and one that something else ended (a death) comes back.
    pub(super) fn set_perk_effects(
        &mut self,
        rules: &StatusEffectRules,
        wanted: Vec<(u32, f64)>,
        holder: u64,
        now_ms: u64,
    ) {
        let old = std::mem::take(&mut self.perk_effects);
        self.perk_effects = self.keep_standing(rules, old, wanted, holder, now_ms);
    }

    /// Keeps the held trophy effects those of `wanted` (effect, potency, by effect), added by
    /// `holder` at server time `now_ms`, as [`Self::set_perk_effects`] does for the perks.
    pub(super) fn set_trophy_effects(
        &mut self,
        rules: &StatusEffectRules,
        wanted: Vec<(u32, f64)>,
        holder: u64,
        now_ms: u64,
    ) {
        let old = std::mem::take(&mut self.trophy_effects);
        self.trophy_effects = self.keep_standing(rules, old, wanted, holder, now_ms);
    }

    /// Changes the held effects of a standing source from `old` to `wanted` (effect, potency, by
    /// effect), added by `holder` at server time `now_ms`, and returns the source's new list.
    fn keep_standing(
        &mut self,
        rules: &StatusEffectRules,
        old: Vec<(u32, f64)>,
        wanted: Vec<(u32, f64)>,
        holder: u64,
        now_ms: u64,
    ) -> Vec<(u32, f64)> {
        if old == wanted && wanted.iter().all(|(crc, _)| self.holds(*crc)) {
            return old;
        }
        for held in old.iter().filter(|held| !wanted.contains(held)) {
            self.remove(held.0);
        }
        let missing: Vec<(u32, f64)> = wanted
            .iter()
            .filter(|effect| !old.contains(effect) || !self.holds(effect.0))
            .copied()
            .collect();
        for (crc, potency) in missing {
            let application = Application {
                potency,
                ..Application::plain(holder)
            };
            self.add(rules, crc, application, now_ms);
        }
        wanted
    }

    /// The owner's state of the held effects at own clock `clock`, with `version`: the local and the lightweight maps by key, a map that is empty only when it
    /// was not before (to clear it), the local map at least when both are empty (retail never
    /// sends the one-byte empty state).
    fn owner_state(
        &mut self,
        rules: &StatusEffectRules,
        version: u64,
        clock: EffectClock,
    ) -> StatusEffectsState {
        let mut local = Vec::new();
        let mut lightweight = Vec::new();
        for held in &self.held {
            let Some(rule) = rules.get(held.crc) else {
                continue;
            };
            if rule.lightweight {
                let value = match (rule.client_predicted, held.ends_ms) {
                    (true, Some(ends)) => clock.tick(ends),
                    (true, None) => {
                        (clock.tick(held.added_ms) + TICK_WRAP - NO_END_LEAD_TICKS) % TICK_WRAP
                    }
                    (false, Some(ends)) => unix_ns(ends),
                    (false, None) => 0,
                };
                lightweight.push((held.key, value));
            } else {
                // A potency of a few dozen at most.
                let potency = self.potency(rules, held, rule) as f32;
                local.push((
                    held.key,
                    LocalEffect {
                        end_unix_ns: held.ends_ms.map_or(0, unix_ns),
                        potency,
                        stacks: held.stacks,
                        applications: held.applications,
                    },
                ));
            }
        }
        local.sort_by_key(|(key, _)| *key);
        lightweight.sort_by_key(|(key, _)| *key);
        let send_lightweight = !lightweight.is_empty() || self.lightweight_shown;
        let send_local = !local.is_empty() || self.local_shown || !send_lightweight;
        self.local_shown = !local.is_empty();
        self.lightweight_shown = !lightweight.is_empty();
        StatusEffectsState {
            local: send_local.then(|| EffectMap::full(version, local)),
            lightweight: send_lightweight.then(|| EffectMap::full(version, lightweight)),
            territory: self
                .territory_effects
                .clone()
                .map(|buffs| KeyedList::full(version, buffs)),
            remote: None,
        }
    }

    /// The effects others see (`m_remoteEffectsMap`, by key): every held effect that is not
    /// lightweight, with its stacks and whether its potency is above 0 (Observed: retail sent a
    /// mob's `Status_Flail_HexDoT` with stacks 1 to 3, `AI_FireResist_Buff`, `ResetAI`).
    pub(super) fn remote_entries(&self, rules: &StatusEffectRules) -> Vec<(u16, RemoteEffect)> {
        let mut entries: Vec<(u16, RemoteEffect)> = self
            .held
            .iter()
            .filter_map(|held| {
                let rule = rules.get(held.crc).filter(|rule| !rule.lightweight)?;
                // A potency of a few dozen at most.
                let potency = self.potency(rules, held, rule) as f32;
                Some((held.key, RemoteEffect::of(held.stacks, potency)))
            })
            .collect();
        entries.sort_by_key(|(key, _)| *key);
        entries
    }

    /// Makes the owner's state anew when its effects changed, with the next version of
    /// `version`, at own clock `clock`.
    pub(super) fn refresh_state(
        &mut self,
        rules: &StatusEffectRules,
        version: &mut u64,
        clock: EffectClock,
    ) {
        if !std::mem::take(&mut self.changed) && self.state.is_some() {
            return;
        }
        *version += 1;
        let state = self.owner_state(rules, *version, clock);
        self.state = Some(state);
        self.state_due = true;
    }

    /// The member of the owner's state for its next bundle: the newest state after a change,
    /// and with the first card (a first state of [`FIRST_VERSION`] when no state was made yet).
    pub(super) fn take_member(&mut self, first: bool) -> Option<BundleMember> {
        let due = std::mem::take(&mut self.state_due);
        if !due && !first {
            return None;
        }
        let state = self.state.clone().unwrap_or_else(|| StatusEffectsState {
            local: Some(EffectMap::full(FIRST_VERSION, Vec::new())),
            ..StatusEffectsState::default()
        });
        Some(BundleMember {
            component: STATUS_EFFECTS_COMPONENT,
            state: MemberState::StatusEffects(state),
        })
    }
}

/// The equip-load effects of `load` that `rules` has.
fn equip_load_effects(rules: &StatusEffectRules, load: EquipLoad) -> Vec<u32> {
    let suffix = match load {
        EquipLoad::Fast => LIGHT_LOAD,
        EquipLoad::Normal => MEDIUM_LOAD,
        EquipLoad::Slow => HEAVY_LOAD,
        EquipLoad::Overburdened => return Vec::new(),
    };
    EQUIP_LOAD_EFFECTS
        .iter()
        .filter_map(|prefix| rules.by_id(&format!("{prefix}{suffix}")))
        .map(|rule| rule.crc)
        .collect()
}

/// The potency `consumable` gives effect `rule` on a user of zero-based level `level`: its
/// `StatusEffectMod`, plus `level` times the effect's `PotencyPerLevel`
/// ([`StatusEffectRule::potency_per_level`]; an effect without one keeps the plain potency).
fn consumable_potency(consumable: &Consumable, rule: Option<&StatusEffectRule>, level: u32) -> f64 {
    rule.and_then(|rule| rule.potency_per_level)
        .map_or(consumable.potency, |per_level| {
            consumable.potency + f64::from(level) * per_level
        })
}

impl SimWorld {
    /// Player `entity` used `consumable` at `now_ms` (sim ms): the held effects of the
    /// consumable's remove categories end, and it holds the effects the consumable adds, of its
    /// potency at the player's level ([`consumable_potency`]) and duration override, from the
    /// server time now. Each
    /// added effect with a game event fires it: its grant (a mount food's riding experience) and
    /// the quest steps that count it (`9401_TutorialFood`).
    pub(super) fn add_consumable_effects(
        &mut self,
        entity: Entity,
        consumable: &Consumable,
        now_ms: u64,
    ) {
        let server_ms = self.server_ms;
        let content = Arc::clone(&self.content);
        let rules = &content.status_effects;
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let mut fired = Vec::new();
        let level = content.progression.level_of(player.experience);
        let application = Application {
            source: player.number,
            origin: Origin::Consumable,
            potency: consumable.potency,
            duration_ms: consumable.duration_override_ms,
            hit_amount: 0.0,
        };
        let number = player.number;
        player
            .status_effects
            .remove_categories(rules, &consumable.remove_categories);
        for crc in &consumable.status_effects {
            let application = Application {
                potency: consumable_potency(consumable, rules.get(*crc), level),
                ..application
            };
            let added = player
                .status_effects
                .add(rules, *crc, application, server_ms);
            if let Some(rule) = rules.get(*crc).filter(|_| added) {
                player.status_effects.keep(rule, &consumable.id);
                fired.extend(rule.game_event.as_deref());
            }
            let ends_ms = player.status_effects.ends_ms(*crc);
            tracing::debug!(
                player = number,
                consumable = %consumable.id,
                effect = rules.get(*crc).map_or("", |rule| rule.id.as_str()),
                added,
                server_ms,
                ?ends_ms,
                "consumable effect"
            );
        }
        for event in fired {
            self.grant_event(number, event, ONE_FIRING, now_ms);
            self.quest_event(number, Event::GameEvent(event), now_ms);
        }
    }

    /// Player `number` fired game event `event`: its held effects of the event's
    /// `RemoveStatusEffectCategories` end and it holds the event's `StatusEffectId` from the
    /// server time now ([`nw_content::rewards::EventGrant::status_effect`]; Observed, retail
    /// `20261010-113829-464`: a song's reward buff 1 h, its grade's celebration 3 s). A save and
    /// a handoff keep the effect as the event's (the `MusicBuff_*` rows have
    /// `ReapplyAfterPersistenceReload`). The categories end first, so the new effect of such a
    /// category stays (Observed: the second song's buff held, the first one's ended 52 ms
    /// later).
    pub(super) fn add_event_effect(&mut self, number: u64, event: &str) {
        let content = Arc::clone(&self.content);
        let Some(grant) = content.event_grants.get(event) else {
            return;
        };
        let server_ms = self.server_ms;
        let Some(mut player) = self
            .player_by_number(number)
            .and_then(|entity| self.world.get_mut::<Player>(entity))
        else {
            return;
        };
        let rules = &content.status_effects;
        player
            .status_effects
            .remove_categories(rules, &grant.removes_categories);
        if let Some(effect) = &grant.status_effect {
            let added = player
                .status_effects
                .add_kept(rules, event, effect, number, server_ms);
            tracing::debug!(player = number, event, effect, added, "game event effect");
        }
    }

    /// Player `entity` holds again the used consumables', the spent tokens' and the game events'
    /// effects `kept` that it had (at a login, from the save; at a handoff, from the sim before),
    /// with the repeats of the consumables' vitals changes, from the server time now; a
    /// consumable's effect of its potency at the player's level now ([`consumable_potency`]). An
    /// effect whose consumable the data does not have, or that its consumable, token or game event
    /// does not add, is dropped.
    pub(super) fn restore_consumable_effects(
        &mut self,
        entity: Entity,
        kept: &[PlayerStatusEffect],
    ) {
        let now_ms = self.server_ms;
        let rules = &self.content.status_effects;
        let items = &self.content.item_rules;
        let tokens = &self.content.effect_tokens;
        let events = &self.content.event_grants;
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let player = &mut *player;
        let level = self.content.progression.level_of(player.experience);
        for effect in kept {
            let crc = lowercase_crc32(&effect.status_id);
            let Some(consumable) = items.consumable(&effect.consumable_id) else {
                let started = tokens
                    .effect_of(&effect.consumable_id)
                    .or_else(|| {
                        events
                            .get(&effect.consumable_id)
                            .and_then(|grant| grant.status_effect.as_deref())
                    })
                    .is_some_and(|id| id.eq_ignore_ascii_case(&effect.status_id));
                if !started
                    || !player.status_effects.restore(
                        rules,
                        effect,
                        PLAIN_POTENCY,
                        player.number,
                        now_ms,
                    )
                {
                    tracing::debug!(player = player.number, consumable = %effect.consumable_id, "kept effect of an unknown consumable, token or game event");
                }
                continue;
            };
            if !consumable.status_effects.contains(&crc)
                || !player.status_effects.restore(
                    rules,
                    effect,
                    consumable_potency(consumable, rules.get(crc), level),
                    player.number,
                    now_ms,
                )
            {
                continue;
            }
            let repeats = effect.repeat.zip(
                consumable
                    .effects
                    .iter()
                    .find(|vitals| vitals.status_id.eq_ignore_ascii_case(&effect.status_id)),
            );
            if let Some((repeat, vitals)) = repeats {
                let ends_ms = server_ms_of(repeat.ends_ns);
                if ends_ms > now_ms {
                    let next_ms = server_ms_of(repeat.next_ns).max(now_ms);
                    player.item_effects.resume(vitals, next_ms, ends_ms);
                }
            }
        }
    }

    /// `attacker` (a mob or a PvP foe) hit player `entity` for `amount` with the attack row
    /// `row`: the player holds the effects and the affliction the row puts on its target.
    pub(super) fn player_hit_effects_taken(
        &mut self,
        entity: Entity,
        attacker: u64,
        row: Option<RowKey>,
        amount: u32,
    ) {
        let now_ms = self.server_ms;
        let rules = &self.content.status_effects;
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let application = Application {
            hit_amount: f64::from(amount),
            ..Application::plain(attacker)
        };
        for crc in row.map_or(&[][..], |row| rules.on_hit(row)) {
            player.status_effects.add(rules, *crc, application, now_ms);
        }
        self.affliction_hit_by(entity, row);
    }

    /// Player `entity` took a hit: its effects that end at a hit count it, and its erosion
    /// effects' hit abilities fire ([`super::afflictions`]).
    pub(super) fn player_hit_taken(&mut self, entity: Entity) {
        let rules = &self.content.status_effects;
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.status_effects.hit_taken(rules);
        }
        self.erosion_hit_taken(entity);
    }

    /// Player `attacker` hit mob `mob` for `amount` with the attack row `row`: the mob took a
    /// hit, and holds the effects the row puts on its target.
    pub(super) fn player_hit_effects(&mut self, mob: u64, attacker: u64, row: RowKey, amount: u32) {
        let now_ms = self.server_ms;
        let rules = &self.content.status_effects;
        let effects = self.mob_effects.entry(mob).or_default();
        effects.hit_taken(rules);
        let application = Application {
            hit_amount: f64::from(amount),
            ..Application::plain(attacker)
        };
        for crc in rules.on_hit(row) {
            effects.add(rules, *crc, application, now_ms);
        }
    }

    /// The `amount` of a hit of damage type `tag` on player `entity` that its effects let
    /// through.
    pub(super) fn player_absorbs(&self, entity: Entity, tag: u8, amount: u32) -> u32 {
        let rules = &self.content.status_effects;
        self.world.get::<Player>(entity).map_or(amount, |player| {
            let through = player.status_effects.taken_share(rules, tag);
            // A hit of a few thousand points.
            (f64::from(amount) * through).round() as u32
        })
    }

    /// The multiple the effects of player `entity` give its hits of damage type `tag`, times the
    /// share mob `mob`'s effects let through.
    pub(super) fn player_hit_scale(&self, entity: Entity, mob: u64, tag: u8) -> f64 {
        let rules = &self.content.status_effects;
        let own = self
            .world
            .get::<Player>(entity)
            .map_or(PLAIN_POTENCY, |player| {
                player.status_effects.damage_scale(rules, tag)
            });
        let through = self
            .mob_effects
            .get(&mob)
            .map_or(PLAIN_POTENCY, |effects| effects.taken_share(rules, tag));
        own * through
    }

    /// The multiple the effects of mob `mob` give its hits of damage type `tag`.
    pub(super) fn mob_hit_scale(&self, mob: u64, tag: u8) -> f64 {
        let rules = &self.content.status_effects;
        self.mob_effects
            .get(&mob)
            .map_or(PLAIN_POTENCY, |effects| effects.damage_scale(rules, tag))
    }

    /// Gives each mob the status effects this sim holds on it, for its tick: its tree reads
    /// them (`SE_` keys, `StatusEffectDecorator` conditions) and its control holds it
    /// ([`crate::mob_ai::TreeMind::step`]).
    pub(super) fn share_mob_effects(&mut self) {
        let rules = &self.content.status_effects;
        let held = self
            .mob_effects
            .iter()
            .map(|(mob, effects)| (*mob, effects.held_view(rules)))
            .collect();
        self.mobs.set_held_effects(held);
    }

    /// Puts the status effects the mobs' trees and engine actions put on them (fire resist,
    /// empower, the stagger's tracker) with the effects this sim holds on them, each its own
    /// mob's (so that they change its damage and show to the clients), and ends those they took
    /// off; an effect that ends so adds its `OnEndStatusEffect` (Inferred from the stagger's
    /// `AI_Staggered_Tracker`, which `Reaction_Staggered` removes on exit and whose follow-up
    /// `AI_Staggered_StaggerDamageResist` notes "for a period after being staggered").
    pub(super) fn add_tree_statuses(&mut self) {
        let changes = self.mobs.take_status_changes();
        if changes.is_empty() {
            return;
        }
        let now_ms = self.server_ms;
        let content = std::sync::Arc::clone(&self.content);
        let rules = &content.status_effects;
        for (mob, effect, on) in changes {
            let Some(rule) = rules.by_id(&effect) else {
                tracing::debug!(mob, effect, "tree status effect without a row");
                continue;
            };
            if on {
                self.mob_effects.entry(mob).or_default().add(
                    rules,
                    rule.crc,
                    Application::plain(mob),
                    now_ms,
                );
            } else if let Some(held) = self.mob_effects.get_mut(&mob) {
                held.end(rules, rule.crc, mob, now_ms);
            }
        }
    }

    /// Puts the effects the instance's mutation queued ([`SimWorld::take_mutation_effects`]) on
    /// their holders, players and mobs; the mutation applies them, so each is its own source.
    fn add_mutation_effects(&mut self) {
        let queued = self.take_mutation_effects();
        if queued.is_empty() {
            return;
        }
        let now_ms = self.server_ms;
        let content = std::sync::Arc::clone(&self.content);
        let rules = &content.status_effects;
        for (number, effect) in queued {
            let added = match self.player_by_number(number) {
                Some(entity) => self
                    .world
                    .get_mut::<Player>(entity)
                    .is_some_and(|mut player| {
                        player.status_effects.add_by_id(
                            rules,
                            &effect.status_id,
                            effect.potency,
                            number,
                            now_ms,
                        )
                    }),
                None => self.mob_effects.entry(number).or_default().add_by_id(
                    rules,
                    &effect.status_id,
                    effect.potency,
                    number,
                    now_ms,
                ),
            };
            if !added {
                tracing::warn!(
                    number,
                    effect = %effect.status_id,
                    "mutation effect not added"
                );
            }
        }
    }

    /// The status effects of every player and mob at `now_ms`: deaths and new lives, the
    /// equip-load effects, the changes over time and the ends, then the owners' states.
    pub(super) fn tick_status_effects(&mut self, now_ms: u64) {
        self.add_mutation_effects();
        let server_ms = self.server_ms;
        let content = std::sync::Arc::clone(&self.content);
        let rules = &content.status_effects;
        let mut due: Vec<(Entity, u64, Vec<VitalsTick>)> = Vec::new();
        let projects = self.territories.dominion().projects();
        let mut query = self.world.query::<(Entity, &mut Player, &Vitals)>();
        for (entity, mut player, vitals) in query.iter_mut(&mut self.world) {
            let player = &mut *player;
            let dead = vitals.health.is_dead();
            player.status_effects.set_dead(rules, dead, server_ms);
            let load = player
                .gear
                .as_ref()
                .and_then(|gear| content.equip_load(gear.worn_in(&EQUIP_LOAD_SLOTS)));
            if let Some(load) = load {
                let number = player.number;
                player
                    .status_effects
                    .set_equip_load(rules, load, number, server_ms);
            }
            let perks = player.gear.as_ref().map_or_else(Vec::new, |gear| {
                perk_effects(&content.perk_effects, rules, &gear.worn_perks())
            });
            let number = player.number;
            player
                .status_effects
                .set_perk_effects(rules, perks, number, server_ms);
            let buffs = claim_of(&player.territories, &content.charting)
                .map(|territory| projects.running_buffs(territory, unix_ns(server_ms)));
            player.status_effects.set_territory_effects(buffs);
            let max_health = f64::from(vitals.health.max());
            let ticks = player.status_effects.tick(rules, server_ms, max_health);
            if !ticks.is_empty() {
                due.push((entity, player.number, ticks));
            }
            let clock = EffectClock {
                spawned_ms: player.own_spawned_ms,
            };
            player
                .status_effects
                .refresh_state(rules, &mut player.list_version, clock);
        }
        for (entity, number, ticks) in due {
            for tick in ticks {
                self.player_vitals_tick(entity, number, tick, now_ms);
            }
        }
        self.run_applied_passives(now_ms);
        self.tick_mob_effects(now_ms);
        self.refresh_carry_bonuses();
    }

    /// Applies the change `tick` of an effect of player `number` (`entity`) at `now_ms`: a heal
    /// and a stamina gain at once, without a heal number (retail sends its 4298 to a healer of
    /// another player only: none of 8,991 retail 4298 in 14 ledgers names the player it goes to,
    /// and `newchar-retail-2026-09-18` got none for the out-of-combat heal at 807.435 s or the
    /// food heal at 1015.028 s); damage as an over-time 3601 (retail flags `08 00`), or as a hit
    /// when it kills, which runs the death.
    fn player_vitals_tick(&mut self, entity: Entity, number: u64, tick: VitalsTick, now_ms: u64) {
        // The number shows at its source: a mob, or the player whose effect it is.
        let source_at = self
            .mobs
            .get(tick.source)
            .map(|mob| mob.position)
            .or_else(|| self.target_at(tick.source))
            .map_or([0.0; 3], |at| [at.x, at.y, at.z]);
        let Some(connection) = self.world.get_mut::<Player>(entity).map(|mut player| {
            // Stamina values of a few dozen.
            player.stamina.gain(tick.stamina as f32);
            player.connection.clone()
        }) else {
            return;
        };
        // Health values of a few thousand.
        let amount = tick.health.abs().round() as u32;
        let god = self.is_god(entity);
        // The max health after a damage that does not kill; `None` for a kill.
        let survived = {
            let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
                return;
            };
            if vitals.health.is_dead() || amount == 0 {
                return;
            }
            if tick.health > 0.0 {
                let before = vitals.health.current();
                let healed = vitals.health.heal(amount).saturating_sub(before);
                self.outpost_rush_healed(tick.source, number, healed);
                self.healed_passives((tick.source, number), healed, now_ms);
                return;
            }
            // A player in god mode takes no damage over time.
            if god {
                return;
            }
            (amount < vitals.health.current()).then(|| {
                vitals.health.take(amount);
                vitals.health.max()
            })
        };
        let Some(max_health) = survived else {
            self.apply_hit(number, tick.source, amount, 0, now_ms);
            return;
        };
        // Health of a few thousand: f32 holds it.
        let max_health = max_health as f32;
        let item = DamageItem {
            tag: tick.damage_type.unwrap_or(HIT_TAG),
            amount: amount as f32,
            scale: NEUTRAL_SCALE,
        };
        let message = OnDamageMsg::over_time(number, tick.source, source_at, item, max_health);
        send_now(
            &mut self.combat_messages,
            &connection,
            &[ServerMessage::OnDamage(message)],
        );
    }

    /// The effects of the mobs at `now_ms`: dead and gone mobs lose theirs; damage over time
    /// lands as hits of the player that applied it, who gets a 2071 with the status-effect flag;
    /// a heal heals the mob.
    fn tick_mob_effects(&mut self, now_ms: u64) {
        let server_ms = self.server_ms;
        let content = std::sync::Arc::clone(&self.content);
        let rules = &content.status_effects;
        let mobs = &self.mobs;
        self.mob_effects.retain(|mob, effects| {
            let alive = mobs.get(*mob).is_some_and(|mob| !mob.health.is_dead());
            alive && !effects.held.is_empty()
        });
        let holders = &self.mob_effects;
        self.mob_passives.retain(|mob, _| holders.contains_key(mob));
        let mut due: Vec<(u64, VitalsTick)> = Vec::new();
        for (mob, effects) in &mut self.mob_effects {
            // Mobs run no passives of the player tables (the AI tables are not built).
            effects.take_applied();
            let max_health = self
                .mobs
                .get(*mob)
                .map_or(0.0, |mob| f64::from(mob.health.max()));
            for tick in effects.tick(rules, server_ms, max_health) {
                due.push((*mob, tick));
            }
        }
        for (mob, tick) in due {
            // Health values of a few thousand.
            let amount = tick.health.abs().round() as u32;
            if amount == 0 {
                continue;
            }
            if tick.health > 0.0 {
                if let Some(mob) = self.mobs.get_mut(mob) {
                    mob.health.heal(amount);
                }
                continue;
            }
            let outcome = self.apply_hit(mob, tick.source, amount, 0, now_ms);
            let killed = matches!(outcome, Some(AttackOutcome::Killed { .. }));
            let Some(attacker) = self.player_by_number(tick.source) else {
                continue;
            };
            let Some(connection) = self
                .world
                .get::<Player>(attacker)
                .map(|player| player.connection.clone())
            else {
                continue;
            };
            let item = DamageItem {
                tag: tick.damage_type.unwrap_or(HIT_TAG),
                // A hit of a few thousand points.
                amount: amount as f32,
                scale: NEUTRAL_SCALE,
            };
            send_now(
                &mut self.combat_messages,
                &connection,
                &[ServerMessage::DamageDealt(DamageDealtMsg::over_time(
                    tick.source,
                    mob,
                    item,
                    killed,
                ))],
            );
        }
    }
}

/// The effects of the worn `perks` (perk id, its item's gear score) under `perk_effects`, by
/// effect: one entry per effect, its potency the sum over the perks that hold it (Inferred: two
/// worn items with one perk hold it once, twice as strong).
fn perk_effects(
    perk_effects: &PerkEffects,
    rules: &StatusEffectRules,
    perks: &[(&str, u32)],
) -> Vec<(u32, f64)> {
    let mut held: Vec<(u32, f64)> = Vec::new();
    for (perk, gear_score) in perks {
        let Some(effect) = perk_effects.of(perk) else {
            continue;
        };
        let Some(rule) = rules.by_id(&effect.status_effect) else {
            continue;
        };
        let potency = effect.potency(*gear_score);
        match held.iter_mut().find(|(crc, _)| *crc == rule.crc) {
            Some((_, sum)) => *sum += potency,
            None => held.push((rule.crc, potency)),
        }
    }
    held.sort_by_key(|(crc, _)| *crc);
    held
}

#[cfg(test)]
mod tests {
    use nw_content::status_effects::{EffectSourceRow, StatusEffectSource};

    use super::*;

    const BLEED: &str = "AI_Bleed_9";
    const REGEN: &str = OUT_OF_COMBAT_REGEN;
    const FOOD: &str = "FoodRecoveryT5";
    const STUN: &str = "AI_Stun_2sec";
    const IMMUNE: &str = "Status_Immune_Stun";
    const BUFF: &str = "Status_Passive_Lifestaff_Healing_HealingBuffonBasic";
    const SPRINT: &str = "Sprint_Delay_Timer";
    const LOAD: &str = "EquipLoad_CCDurReduction_Heavy";
    const MOB: u64 = (1 << 34) + 7;
    const PLAYER: u64 = 3;
    const START_MS: u64 = 1_000_000;
    const MAX_HEALTH: f64 = 2_000.0;
    const HIT: f64 = 300.0;

    fn row(id: &str) -> EffectSourceRow {
        EffectSourceRow {
            status_id: id.to_owned(),
            ..EffectSourceRow::default()
        }
    }

    /// Rows of the retail tables (build 25810808), trimmed to the columns the rules read.
    fn rules() -> StatusEffectRules {
        StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                EffectSourceRow {
                    base_duration_s: Some(10.0),
                    tick_s: Some(2.0),
                    stack_max: Some(1),
                    categories: Some("Debuff+Bleed+Dot".to_owned()),
                    health_share: Some(-0.015),
                    hit_share: Some(-0.05),
                    damage_type: Some("Standard".to_owned()),
                    remove_on_death: true,
                    ..row(BLEED)
                },
                EffectSourceRow {
                    base_duration_s: Some(180.0),
                    delay_s: Some(1.0),
                    tick_s: Some(1.0),
                    health: Some(40.0),
                    potency_mods: Some("PassiveFoodRegen=2".to_owned()),
                    stop_on_hit_count: Some(1),
                    hit_condition: Some("OnHitTaken".to_owned()),
                    remove_on_death: true,
                    remove_on_respawn: true,
                    ..row(REGEN)
                },
                EffectSourceRow {
                    base_duration_s: Some(1200.0),
                    tick_s: Some(2.0),
                    categories: Some("Recovery+PassiveFoodRegen+FoodUtility+Food".to_owned()),
                    health_share: Some(0.01),
                    ..row(FOOD)
                },
                EffectSourceRow {
                    base_duration_s: Some(2.0),
                    categories: Some("Debuff+Stun+CC".to_owned()),
                    antirequisite_categories: Some("StunImmunity".to_owned()),
                    remove_on_death: true,
                    ..row(STUN)
                },
                EffectSourceRow {
                    base_duration_s: Some(5.0),
                    categories: Some("StunImmunity".to_owned()),
                    remove_categories: Some("Stun".to_owned()),
                    ..row(IMMUNE)
                },
                EffectSourceRow {
                    base_duration_s: Some(10.0),
                    duration_max_s: Some(15.0),
                    stack_max: Some(3),
                    potency_max: Some(3.0),
                    refresh_duration: Some(true),
                    ..row(BUFF)
                },
                EffectSourceRow {
                    base_duration_s: Some(0.85),
                    lightweight: true,
                    client_predicted: true,
                    ..row(SPRINT)
                },
                EffectSourceRow {
                    base_duration_s: Some(-1.0),
                    duration_mods: Some("Stun=-0.2".to_owned()),
                    lightweight: true,
                    client_predicted: true,
                    ..row(LOAD)
                },
            ],
            damage_types: vec![("Standard".to_owned(), 1)],
            hit_effects: Vec::new(),
        })
    }

    fn crc(rules: &StatusEffectRules, id: &str) -> u32 {
        rules.by_id(id).expect("rule").crc
    }

    fn hit_by(source: u64) -> Application {
        Application {
            hit_amount: HIT,
            ..Application::plain(source)
        }
    }

    /// `Sprint_Delay_Timer` (build 25810808, `BaseDuration` 0.85), which the sprint lists test
    /// (`playeractions_sprint.actionlist`), holds for its time and stops at its end.
    #[test]
    fn a_player_in_god_mode_takes_no_damage_over_time() {
        use crate::world::admin::GodMode;
        use crate::world::tests::{NOW, join, world_with_spawns};
        const PLAYER: u64 = 41;
        const SOURCE: u64 = 7;
        const BURN: f64 = -50.0;
        let mut world = world_with_spawns(Vec::new());
        join(&mut world, PLAYER, 0.0);
        let entity = world.player_by_number(PLAYER).expect("player");
        let health = |world: &SimWorld| {
            world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .health
                .current()
        };
        let burn = VitalsTick {
            source: SOURCE,
            health: BURN,
            stamina: 0.0,
            damage_type: None,
        };
        let full = health(&world);
        world.world.entity_mut(entity).insert(GodMode);
        world.player_vitals_tick(entity, PLAYER, burn, NOW);
        assert_eq!(health(&world), full, "god mode takes no damage over time");
        world.world.entity_mut(entity).remove::<GodMode>();
        world.player_vitals_tick(entity, PLAYER, burn, NOW);
        assert!(health(&world) < full, "without it the effect hurts");
    }

    /// Retail `20261010-113829-464`: a song's reward event put its 1 h buff on the performer
    /// (134.328 s); the next song's reward event put another `MusicBuff` on and ended the first
    /// (223.289 s and 223.341 s). The `MusicBuff_*` rows have `ReapplyAfterPersistenceReload`:
    /// a handoff keeps the buff as the event's and the next sim holds it again.
    #[test]
    fn a_game_event_puts_its_effect_on_the_player_and_ends_its_categories() {
        use nw_content::rewards::{EventGrant, EventGrants};

        use crate::player_content::PlayerContent;
        use crate::world::tests::{NOW, join, world_with_spawns};
        const YIELD_EVENT: &str = "MusicReward_Amazing_Buff_05";
        const SPEED_EVENT: &str = "MusicReward_Amazing_Buff_07";
        const YIELD: &str = "MusicBuff_GatheringYield_T4_Amazing";
        const SPEED: &str = "MusicBuff_GatheringSpeed_T4_Amazing";
        const CATEGORY: &str = "MusicBuff";
        const YIELD_S: f64 = 3_600.0;
        const SPEED_S: f64 = 5_400.0;
        let buff = |id: &str, duration_s: f64| EffectSourceRow {
            base_duration_s: Some(duration_s),
            categories: Some(CATEGORY.to_owned()),
            ..row(id)
        };
        let reward = |effect: &str| EventGrant {
            status_effect: Some(effect.to_owned()),
            removes_categories: vec![CATEGORY.to_lowercase()],
            ..EventGrant::default()
        };
        let mut world = world_with_spawns(Vec::new());
        world.content = Arc::new(PlayerContent {
            status_effects: StatusEffectRules::build(StatusEffectSource {
                effects: vec![buff(YIELD, YIELD_S), buff(SPEED, SPEED_S)],
                ..StatusEffectSource::default()
            }),
            event_grants: EventGrants::build([
                (YIELD_EVENT.to_owned(), reward(YIELD)),
                (SPEED_EVENT.to_owned(), reward(SPEED)),
            ]),
            ..(*world.content).clone()
        });
        join(&mut world, PLAYER, 0.0);
        let entity = world.player_by_number(PLAYER).expect("player");
        let holds = |world: &SimWorld, entity: Entity, id: &str| {
            let player = world.world.get::<Player>(entity).expect("player");
            player.status_effects.holds(lowercase_crc32(id))
        };
        world.fire_game_event(PLAYER, YIELD_EVENT, NOW);
        assert!(holds(&world, entity, YIELD));
        world.fire_game_event(PLAYER, SPEED_EVENT, NOW);
        assert!(holds(&world, entity, SPEED), "the new buff stays");
        assert!(!holds(&world, entity, YIELD), "the buff before ends");
        let kept = world
            .world
            .get::<Player>(entity)
            .expect("player")
            .status_effects
            .kept(|_| None);
        assert_eq!(kept.len(), 1);
        assert_eq!(
            (kept[0].consumable_id.as_str(), kept[0].status_id.as_str()),
            (SPEED_EVENT, SPEED)
        );
        let mut next = world_with_spawns(Vec::new());
        next.content = Arc::clone(&world.content);
        join(&mut next, PLAYER, 0.0);
        let arrived = next.player_by_number(PLAYER).expect("player");
        next.restore_consumable_effects(arrived, &kept);
        assert!(holds(&next, arrived, SPEED), "the next sim holds it again");
    }

    /// The number of a damage tick shows at its source; a player's effect on another player
    /// names the place of that player, not 0, 0, 0.
    #[test]
    fn a_players_damage_tick_names_the_place_of_its_source_player() {
        use crate::world::tests::{NOW, join, messages_to, world_with_spawns};
        const TARGET: u64 = 41;
        const SOURCE: u64 = 42;
        const SOURCE_X: f32 = 5.0;
        const BURN: f64 = -50.0;
        let mut world = world_with_spawns(Vec::new());
        join(&mut world, TARGET, 0.0);
        join(&mut world, SOURCE, SOURCE_X);
        let entity = world.player_by_number(TARGET).expect("player");
        let source_at = world.target_at(SOURCE).expect("source place");
        world.take_messages();
        let burn = VitalsTick {
            source: SOURCE,
            health: BURN,
            stamina: 0.0,
            damage_type: None,
        };
        world.player_vitals_tick(entity, TARGET, burn, NOW);
        let sent = messages_to(&world.take_messages(), TARGET);
        let Some(ServerMessage::OnDamage(message)) = sent.first() else {
            panic!("a damage number: {sent:?}");
        };
        assert_eq!(
            message.triple,
            [source_at.x, source_at.y, source_at.z].map(f32::to_bits)
        );
    }

    #[test]
    fn the_sprint_delay_holds_for_its_time() {
        const DELAY_MS: u64 = 850;
        let rules = rules();
        let sprint = crc(&rules, SPRINT);
        let mut held = StatusEffects::default();
        assert!(!held.holds(sprint));
        assert!(held.add_by_id(&rules, SPRINT, 1.0, PLAYER, START_MS));
        assert!(held.holds(sprint));
        held.tick(&rules, START_MS + DELAY_MS, MAX_HEALTH);
        assert!(!held.holds(sprint), "gone at its end");
    }

    /// `Status_Ability_Lifestaff_LightsEmbrace` (build 25810808): `BaseDuration` 1,
    /// `TickRate` 2, `HealthModifierDamageBased` 0.8. It heals once, when it comes, by its share
    /// of the spell's hit.
    #[test]
    fn a_spell_effect_heals_by_its_share_of_the_spells_hit() {
        const EMBRACE: &str = "Status_Ability_Lifestaff_LightsEmbrace";
        const SHARE: f64 = 0.8;
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![EffectSourceRow {
                base_duration_s: Some(1.0),
                tick_s: Some(2.0),
                hit_share: Some(SHARE),
                ..row(EMBRACE)
            }],
            ..StatusEffectSource::default()
        });
        let mut held = StatusEffects::default();
        assert!(held.add_spell_effect(&rules, EMBRACE, PLAYER, HIT, START_MS));
        let ticks = held.tick(&rules, START_MS, MAX_HEALTH);
        assert_eq!(ticks.len(), 1);
        assert!((ticks[0].health - SHARE * HIT).abs() < f64::EPSILON);
        assert_eq!(ticks[0].source, PLAYER);
        assert!(!held.add_spell_effect(&rules, "Status_Unknown", PLAYER, HIT, START_MS));
    }

    /// `Status_Ability_Lifestaff_SacredGround_Upgrade2` (`NonConsumableHealMod` 0.5): the
    /// holder's heals of effects grow by half (retail `general-other-01` from 727.537 s, see
    /// [`nw_content::attribute_damage::AttributeDamage::heal_scaling`]); a consumable's heal
    /// does not, and the heals the holder gives grow by its `HealScalingValueMultiplier` alone.
    #[test]
    fn a_non_consumable_heal_mod_leaves_a_consumable_heal_as_it_was() {
        const UPGRADE_2: &str = "Status_Ability_Lifestaff_SacredGround_Upgrade2";
        const HEAL_MOD: f64 = 0.5;
        const OWN_POTENCY: f64 = 1.0;
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![EffectSourceRow {
                non_consumable_heal_mod: Some(HEAL_MOD),
                ..row(UPGRADE_2)
            }],
            ..StatusEffectSource::default()
        });
        let mut held = StatusEffects::default();
        assert!(held.add_by_id(&rules, UPGRADE_2, OWN_POTENCY, PLAYER, START_MS));
        let scale = |consumable| held.heal_scale(&rules, consumable);
        assert!((scale(false) - (OWN_POTENCY + HEAL_MOD)).abs() < f64::EPSILON);
        assert!((scale(true) - OWN_POTENCY).abs() < f64::EPSILON);
        assert!((held.outgoing_heal_scale(&rules) - OWN_POTENCY).abs() < f64::EPSILON);
    }

    /// A mob's held effects heal it scaled by its `HealMod`s (the ticks [`SimWorld`] heals mobs
    /// with), and its tree reads their ids, categories and control.
    #[test]
    fn a_mob_heal_takes_its_heal_mods_and_the_tree_reads_the_held_effects() {
        const DISEASE: &str = "AI_PlagueRat_Disease";
        const HEAL_MOD: f64 = -0.5;
        const TICK_MS: u64 = 2_000;
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                EffectSourceRow {
                    base_duration_s: Some(1200.0),
                    tick_s: Some(2.0),
                    health_share: Some(0.01),
                    ..row(FOOD)
                },
                EffectSourceRow {
                    base_duration_s: Some(30.0),
                    heal_mod: Some(HEAL_MOD),
                    categories: Some("Debuff+Disease".to_owned()),
                    ..row(DISEASE)
                },
            ],
            ..StatusEffectSource::default()
        });
        let mut mob = StatusEffects::default();
        mob.add(&rules, crc(&rules, FOOD), Application::plain(MOB), START_MS);
        mob.add(
            &rules,
            crc(&rules, DISEASE),
            Application::plain(PLAYER),
            START_MS,
        );
        let ticks = mob.tick(&rules, START_MS + TICK_MS, MAX_HEALTH);
        assert!(!ticks.is_empty());
        for tick in ticks {
            assert!(
                (tick.health - 0.01 * MAX_HEALTH * (1.0 + HEAL_MOD)).abs() < 1e-6,
                "{}",
                tick.health
            );
        }
        let held = mob.held_view(&rules);
        assert!(held.effects.iter().any(|id| id == DISEASE));
        assert!(held.categories.iter().any(|category| category == "disease"));
        assert!(!held.control.any());
    }

    /// A mob's stagger: its tracker holds the regen (`StaminaRate` -100); taken off by the
    /// stagger's end, it ends into the stagger resist, whose equip ability's
    /// `StaggerDamageReduction` (0.5) and `StaminaRate` (5) the tree reads. An effect it does
    /// not hold ends into nothing.
    #[test]
    fn a_staggered_mobs_tracker_ends_into_the_stagger_resist() {
        const TRACKER: &str = "AI_Staggered_Tracker";
        const RESIST: &str = "AI_Staggered_StaggerDamageResist";
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                EffectSourceRow {
                    stamina_rate: Some(-100.0),
                    on_end: Some(RESIST.to_owned()),
                    ..row(TRACKER)
                },
                EffectSourceRow {
                    base_duration_s: Some(10.0),
                    stamina_rate: Some(5.0),
                    stagger_reduction: Some(0.5),
                    ..row(RESIST)
                },
            ],
            ..StatusEffectSource::default()
        });
        let mut mob = StatusEffects::default();
        mob.end(&rules, crc(&rules, TRACKER), MOB, START_MS);
        assert!(
            mob.held_view(&rules).effects.is_empty(),
            "nothing held, nothing follows"
        );
        mob.add(
            &rules,
            crc(&rules, TRACKER),
            Application::plain(MOB),
            START_MS,
        );
        let staggered = mob.held_view(&rules);
        assert!((staggered.stamina_rate + 100.0).abs() < f32::EPSILON);
        assert!(staggered.stagger_reduction.abs() < f32::EPSILON);
        mob.end(&rules, crc(&rules, TRACKER), MOB, START_MS);
        let after = mob.held_view(&rules);
        assert_eq!(after.effects, [RESIST]);
        assert!((after.stamina_rate - 5.0).abs() < f32::EPSILON);
        assert!((after.stagger_reduction - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn held_effects_change_damage_taken_stamina_attributes_heals_armor_and_control() {
        // Values of the retail rows of the same names (build 25810808).
        const STANDARD: u8 = 1;
        let typed = |value: f64| vec![("Standard".to_owned(), value)];
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                EffectSourceRow {
                    weakness: typed(0.15),
                    ..row("Greatsword_Stance_Offense")
                },
                EffectSourceRow {
                    absorption: typed(0.25),
                    ..row("Absorb_Standard")
                },
                EffectSourceRow {
                    stamina_rate: Some(-0.15),
                    ..row("Status_Dagger_Exhaust")
                },
                EffectSourceRow {
                    block_stamina_mod: Some(0.15),
                    ..row("AI_AnubianGuardian_Goliath_Empower")
                },
                EffectSourceRow {
                    attribute_mods: [Some(20), None, None, None, None],
                    ..row("FoodCONT3")
                },
                EffectSourceRow {
                    heal_mod: Some(-0.04),
                    ..row("AI_PlagueRat_Disease")
                },
                EffectSourceRow {
                    consumable_heal_mod: Some(0.03),
                    ..row("Status_Perk_Armor_ConsumableHealing")
                },
                EffectSourceRow {
                    physical_armor: Some(-0.1),
                    ..row("WarHammer_WeakenVictim")
                },
                EffectSourceRow {
                    health_rate: Some(-0.5),
                    ..row("Erosion_lv1")
                },
                EffectSourceRow {
                    control: Control {
                        stunned: true,
                        ..Control::default()
                    },
                    remove_on_deaths_door: true,
                    ..row("AI_Stun_2sec")
                },
                EffectSourceRow {
                    control: Control {
                        no_health_regen: true,
                        ..Control::default()
                    },
                    ..row("IceMagic_Entombed")
                },
                EffectSourceRow {
                    on_death: Some("Status_SeasonalServer_DeathCount".to_owned()),
                    remove_on_death: true,
                    ..row("Status_SeasonalServer_DeathTracker")
                },
                row("Status_SeasonalServer_DeathCount"),
                EffectSourceRow {
                    stack_max: Some(10),
                    initial_stacks: Some(5),
                    ..row("AI_Dahut_DoD_Count")
                },
            ],
            damage_types: vec![("Standard".to_owned(), STANDARD)],
            hit_effects: Vec::new(),
        });
        let mut effects = StatusEffects::default();
        let add = |effects: &mut StatusEffects, id: &str| {
            assert!(effects.add(
                &rules,
                crc(&rules, id),
                Application::plain(PLAYER),
                START_MS
            ));
        };
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(effects.taken_share(&rules, STANDARD), 1.0));
        assert_eq!(effects.control(&rules), Control::default());
        for id in [
            "Greatsword_Stance_Offense",
            "Absorb_Standard",
            "Status_Dagger_Exhaust",
            "AI_AnubianGuardian_Goliath_Empower",
            "FoodCONT3",
            "AI_PlagueRat_Disease",
            "Status_Perk_Armor_ConsumableHealing",
            "WarHammer_WeakenVictim",
            "Erosion_lv1",
            "AI_Stun_2sec",
        ] {
            add(&mut effects, id);
        }
        assert!(
            close(effects.taken_share(&rules, STANDARD), 0.9),
            "1 - 0.25 + 0.15"
        );
        assert!(close(effects.stamina_regen_scale(&rules), 0.85));
        assert!(
            (effects.held_view(&rules).stamina_rate + 0.15).abs() < 1e-6,
            "a mob's guard regen reads the same sum"
        );
        assert!(close(effects.block_stamina_scale(&rules), 1.15));
        assert_eq!(effects.attribute_bonus(&rules, 0), 20, "Constitution");
        assert_eq!(effects.attribute_bonus(&rules, 1), 0, "Focus");
        assert!(close(effects.heal_scale(&rules, false), 0.96));
        assert!(close(effects.heal_scale(&rules, true), 0.99));
        assert!(close(effects.armor_scale(&rules, true), 0.9));
        assert!(close(effects.armor_scale(&rules, false), 1.0));
        assert!(close(effects.health_regen_scale(&rules), 0.5));
        let control = effects.control(&rules);
        assert!(!control.may_dodge() && !control.may_cast() && !control.may_fight());
        effects.deaths_door(&rules);
        assert!(
            !effects.holds(crc(&rules, "AI_Stun_2sec")),
            "RemoveOnDeathsDoor"
        );
        assert!(effects.control(&rules).may_fight());
        add(&mut effects, "IceMagic_Entombed");
        assert!(
            close(effects.health_regen_scale(&rules), 0.0),
            "NoHealthRegen"
        );
        add(&mut effects, "Status_SeasonalServer_DeathTracker");
        effects.set_dead(&rules, true, START_MS);
        assert!(!effects.holds(crc(&rules, "Status_SeasonalServer_DeathTracker")));
        assert!(
            effects.holds(crc(&rules, "Status_SeasonalServer_DeathCount")),
            "OnDeathStatusEffect"
        );
        let mut counts = StatusEffects::default();
        add(&mut counts, "AI_Dahut_DoD_Count");
        let held = counts.held.first().expect("held");
        assert_eq!(held.stacks, 5, "InitialStackSize");
    }

    #[test]
    fn held_effects_lighten_bag_classes_raise_encumbrance_and_give_single_swings() {
        // Retail rows `Status_Perk_Bags_MiningOre` (`Ore=-0.05+Ingot=-0.05+PickAxe=-0.05`),
        // `MajorPotionEncumbrance` (`Encumbrance` 500) and `ATB_Str_Bonus_300_2_Effect`
        // (`INSMining` 0.25).
        const BAG: &str = "Status_Perk_Bags_MiningOre";
        const POTION: &str = "MajorPotionEncumbrance";
        const SWING: &str = "ATB_Str_Bonus_300_2_Effect";
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                EffectSourceRow {
                    item_weight_mods: Some("Ore=-0.05+Ingot=-0.05+PickAxe=-0.05".to_owned()),
                    ..row(BAG)
                },
                EffectSourceRow {
                    base_duration_s: Some(1800.0),
                    encumbrance: Some(500),
                    ..row(POTION)
                },
                EffectSourceRow {
                    rewards: nw_content::status_effects::RewardMods {
                        instant_gather: vec![("mining".to_owned(), 0.25)],
                        ..nw_content::status_effects::RewardMods::default()
                    },
                    ..row(SWING)
                },
            ],
            ..StatusEffectSource::default()
        });
        let mut effects = StatusEffects::default();
        assert!(effects.item_weight_mods(&rules).is_empty());
        assert_eq!(effects.encumbrance(&rules), 0.0);
        assert_eq!(effects.instant_gather_chance(&rules, "Mining"), 0.0);
        for effect in [BAG, POTION, SWING] {
            effects.add(
                &rules,
                crc(&rules, effect),
                Application::plain(PLAYER),
                START_MS,
            );
        }
        let mods = effects.item_weight_mods(&rules);
        assert_eq!(mods.len(), 3);
        assert!(
            mods.iter()
                .any(|(class, share)| class == "ore" && (share + 0.05).abs() < 1e-9)
        );
        assert!((effects.encumbrance(&rules) - 500.0).abs() < 1e-9);
        assert!((effects.instant_gather_chance(&rules, "mining") - 0.25).abs() < 1e-9);
        assert_eq!(effects.instant_gather_chance(&rules, "Logging"), 0.0);
    }

    #[test]
    fn held_tradeskill_effects_add_gather_speed_and_craft_gear_score() {
        // Retail rows `MusicBuff_GatheringSpeed_T4_Amazing` (`EFF_Mining` 0.75, also Logging,
        // Harvesting, Skinning) and `FoodArmorerT5` (`MGS_Armoring` and `MaxGS_Armoring` 15).
        const SPEED: &str = "MusicBuff_GatheringSpeed_T4_Amazing";
        const MEAL: &str = "FoodArmorerT5";
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                EffectSourceRow {
                    base_duration_s: Some(5400.0),
                    gather_efficiency: vec![("Mining".to_owned(), 0.75)],
                    ..row(SPEED)
                },
                EffectSourceRow {
                    base_duration_s: Some(2400.0),
                    craft_gear_score: vec![("Armoring".to_owned(), 15, 15)],
                    ..row(MEAL)
                },
            ],
            ..StatusEffectSource::default()
        });
        let mut effects = StatusEffects::default();
        assert_eq!(effects.gather_efficiency(&rules, "Mining"), 0.0);
        effects.add(
            &rules,
            crc(&rules, SPEED),
            Application::plain(PLAYER),
            START_MS,
        );
        effects.add(
            &rules,
            crc(&rules, MEAL),
            Application::plain(PLAYER),
            START_MS,
        );
        assert!((effects.gather_efficiency(&rules, "mining") - 0.75).abs() < f64::EPSILON);
        assert_eq!(effects.gather_efficiency(&rules, "Logging"), 0.0);
        assert_eq!(effects.craft_gear_score(&rules, "Armoring"), (15.0, 15.0));
        assert_eq!(effects.craft_gear_score(&rules, "Arcana"), (0.0, 0.0));
    }

    #[test]
    fn held_bonus_effects_scale_gains_yield_and_luck_and_a_token_stacks_its_time() {
        use nw_content::status_effects::RewardMods;
        // Build 25810808 rows: `Token_Weapon_1` (cut to one mastery), `Token_Gather_1` (cut to
        // Skinning), `Token_Proficiency_1` (5,400 s, `StackDuration` 1), `PvP_Flag_Bonus`,
        // `Status_Perk_Bags_FactionGain`.
        const WEAPON: &str = "Token_Weapon_1";
        const GATHER: &str = "Token_Gather_1";
        const PROFICIENCY: &str = "Token_Proficiency_1";
        const PVP: &str = "PvP_Flag_Bonus";
        const FACTION: &str = "Status_Perk_Bags_FactionGain";
        const TOKEN_S: f64 = 7_200.0;
        const PROFICIENCY_S: f64 = 5_400.0;
        const PROFICIENCY_MS: u64 = 5_400_000;
        const ENTITLEMENT: &str = "Ent_StatusEffect_Token_Proficiency_1";
        let token = |id: &str, seconds: f64, rewards: RewardMods| EffectSourceRow {
            base_duration_s: Some(seconds),
            lightweight: true,
            stack_duration: true,
            rewards,
            ..row(id)
        };
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                token(
                    WEAPON,
                    TOKEN_S,
                    RewardMods {
                        progression: vec![("swordabilitytable".to_owned(), 1.0)],
                        ..RewardMods::default()
                    },
                ),
                token(
                    GATHER,
                    TOKEN_S,
                    RewardMods {
                        progression: vec![("skinning".to_owned(), 1.0)],
                        ..RewardMods::default()
                    },
                ),
                token(
                    PROFICIENCY,
                    PROFICIENCY_S,
                    RewardMods {
                        gather_yield: vec![("mining".to_owned(), 0.1)],
                        ..RewardMods::default()
                    },
                ),
                EffectSourceRow {
                    lightweight: true,
                    rewards: RewardMods {
                        tradeskill_luck: vec![("mining".to_owned(), 3_000.0)],
                        global_luck: 1_000.0,
                        ..RewardMods::default()
                    },
                    ..row(PVP)
                },
                EffectSourceRow {
                    rewards: RewardMods {
                        faction_reputation: 0.03,
                        faction_tokens: 0.03,
                        loot_tags: vec!["EtherealMining".to_owned()],
                        ..RewardMods::default()
                    },
                    ..row(FACTION)
                },
            ],
            ..StatusEffectSource::default()
        });
        let mut effects = StatusEffects::default();
        let scale = |effects: &StatusEffects, id: &str, kind: GainKind| {
            effects.gain_scale(&rules, id, kind)
        };
        assert_eq!(
            scale(&effects, "SwordAbilityTable", GainKind::Progression),
            1.0
        );
        assert!(effects.add_by_id(&rules, WEAPON, PLAIN_POTENCY, PLAYER, START_MS));
        assert!(effects.add_by_id(&rules, GATHER, PLAIN_POTENCY, PLAYER, START_MS));
        assert!(effects.add_by_id(&rules, FACTION, PLAIN_POTENCY, PLAYER, START_MS));
        // Retail `Playthrough_Part_02`: the held sword 16 x 2 x 2 = 64, Skinning 70 x 2 x 2 = 280.
        assert_eq!(
            scale(&effects, "SwordAbilityTable", GainKind::Progression),
            2.0
        );
        assert_eq!(scale(&effects, "Skinning", GainKind::Progression), 2.0);
        assert_eq!(scale(&effects, "Mining", GainKind::Progression), 1.0);
        assert!((scale(&effects, "Covenant", GainKind::FactionReputation) - 1.03).abs() < 1e-12);
        assert_eq!(scale(&effects, "6", GainKind::Standing), 1.0);
        assert_eq!(effects.loot_tags(&rules), ["EtherealMining"]);
        // The PvP flag bonus: held while the flag is on.
        assert_eq!(effects.luck(&rules, Some("Mining")), 0);
        effects.hold_while(&rules, PVP, true, PLAYER, START_MS);
        assert_eq!(effects.luck(&rules, Some("Mining")), 3_000);
        assert_eq!(effects.luck(&rules, Some("Logging")), 0);
        assert_eq!(effects.luck(&rules, None), 1_000);
        effects.hold_while(&rules, PVP, false, PLAYER, START_MS);
        assert_eq!(effects.luck(&rules, None), 0);
        // A token use adds its time to what is left (retail: 3,469 s left + 5,400 s).
        const LEFT_MS: u64 = 3_469_000;
        assert!(effects.add_kept(&rules, ENTITLEMENT, PROFICIENCY, PLAYER, START_MS));
        assert!((effects.yield_scale(&rules, "Mining") - 1.1).abs() < 1e-12);
        let first_end = START_MS + PROFICIENCY_MS;
        assert_eq!(effects.ends_ms(crc(&rules, PROFICIENCY)), Some(first_end));
        let later = first_end - LEFT_MS;
        assert!(effects.add_kept(&rules, ENTITLEMENT, PROFICIENCY, PLAYER, later));
        assert_eq!(
            effects.ends_ms(crc(&rules, PROFICIENCY)),
            Some(later + LEFT_MS + PROFICIENCY_MS)
        );
        let kept = effects.kept(|_| None);
        assert_eq!(kept.len(), 1, "a save keeps the token's effect");
        assert_eq!(kept[0].consumable_id, ENTITLEMENT);
        let mut restored = StatusEffects::default();
        assert!(restored.restore(&rules, &kept[0], PLAIN_POTENCY, PLAYER, later));
        assert_eq!(
            restored.ends_ms(crc(&rules, PROFICIENCY)),
            effects.ends_ms(crc(&rules, PROFICIENCY))
        );
    }

    #[test]
    fn trophies_hold_their_effects_and_go_with_their_house() {
        // Build 25810808 `HousingRollBonusMiningT3` (`ROL_Mining` 1500, three stacks at most).
        const TROPHY: &str = "HousingRollBonusMiningT3";
        const TWO_HOUSES: f64 = 2.0;
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![EffectSourceRow {
                stack_max: Some(3),
                rewards: nw_content::status_effects::RewardMods {
                    tradeskill_luck: vec![("mining".to_owned(), 1_500.0)],
                    ..nw_content::status_effects::RewardMods::default()
                },
                ..row(TROPHY)
            }],
            ..StatusEffectSource::default()
        });
        let trophy = crc(&rules, TROPHY);
        let mut effects = StatusEffects::default();
        effects.set_trophy_effects(&rules, vec![(trophy, TWO_HOUSES)], PLAYER, START_MS);
        assert_eq!(effects.luck(&rules, Some("Mining")), 3_000);
        effects.set_trophy_effects(&rules, Vec::new(), PLAYER, START_MS);
        assert!(!effects.holds(trophy));
    }

    #[test]
    fn worn_perks_hold_their_effects_scaled_by_gear_score_and_keep_them_over_a_death() {
        use nw_content::perk_effects::{PerkEffect, PerkEffects};
        // Build 25810808: `PerkID_Tools_Efficiency_Mining` holds
        // `Status_Perk_Tools_Efficiency_Mining` (an `EFF_Mining`), scale 7.27E-3 per gear score.
        const PERK: &str = "PerkID_Tools_Efficiency_Mining";
        const EFFECT: &str = "Status_Perk_Tools_Efficiency_Mining";
        const EFFICIENCY: f64 = 0.1;
        const SCALE: &str = "7.2727272727272727E-3";
        const GEAR_SCORE: u32 = 210;
        let rules = StatusEffectRules::build(StatusEffectSource {
            effects: vec![EffectSourceRow {
                gather_efficiency: vec![("Mining".to_owned(), EFFICIENCY)],
                remove_on_death: true,
                ..row(EFFECT)
            }],
            ..StatusEffectSource::default()
        });
        let perks = PerkEffects::build([(PERK.to_owned(), PerkEffect::new(EFFECT, Some(SCALE)))]);
        let scale: f64 = SCALE.parse().expect("scale");
        let potency = 1.0 + scale * f64::from(GEAR_SCORE - 100);
        let wanted = perk_effects(&perks, &rules, &[(PERK, GEAR_SCORE), ("PerkID_Other", 600)]);
        assert_eq!(wanted.len(), 1, "a perk without an effect holds none");
        assert!((wanted[0].1 - potency).abs() < 1e-9);
        let mut effects = StatusEffects::default();
        effects.set_perk_effects(&rules, wanted.clone(), PLAYER, START_MS);
        let gathers = |effects: &StatusEffects| effects.gather_efficiency(&rules, "Mining");
        assert!((gathers(&effects) - EFFICIENCY * potency).abs() < 1e-9);
        effects.set_dead(&rules, true, START_MS);
        effects.set_dead(&rules, false, START_MS);
        effects.set_perk_effects(&rules, wanted, PLAYER, START_MS);
        assert!(
            (gathers(&effects) - EFFICIENCY * potency).abs() < 1e-9,
            "back after the death"
        );
        effects.set_perk_effects(&rules, Vec::new(), PLAYER, START_MS);
        assert_eq!(gathers(&effects), 0.0, "the tool came off");
    }

    #[test]
    fn a_bleed_ticks_its_share_of_the_max_health_and_the_hit_until_it_ends() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        assert!(effects.add(&rules, crc(&rules, BLEED), hit_by(MOB), START_MS));
        let first = effects.tick(&rules, START_MS, MAX_HEALTH);
        let expected = -0.015 * MAX_HEALTH - 0.05 * HIT;
        assert_eq!(
            first,
            vec![VitalsTick {
                source: MOB,
                health: expected,
                stamina: 0.0,
                damage_type: Some(1),
            }],
            "no DelayInitialTick: the first change at the application"
        );
        let all = effects.tick(&rules, START_MS + 10_000, MAX_HEALTH);
        assert_eq!(all.len(), 5, "every 2 s up to its end at 10 s");
        assert!(!effects.holds(crc(&rules, BLEED)), "it ended");
    }

    #[test]
    fn an_immunity_blocks_and_removes_the_stun() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        let stun = crc(&rules, STUN);
        assert!(effects.add(&rules, stun, hit_by(MOB), START_MS));
        assert!(effects.add(
            &rules,
            crc(&rules, IMMUNE),
            Application::plain(PLAYER),
            START_MS
        ));
        assert!(!effects.holds(stun), "RemoveStatusEffectCategories Stun");
        assert!(
            !effects.add(&rules, stun, hit_by(MOB), START_MS),
            "AntirequisiteEffectCategories"
        );
    }

    #[test]
    fn a_consumable_s_remove_categories_end_the_held_effects_of_them() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        let (food, stun) = (crc(&rules, FOOD), crc(&rules, STUN));
        assert!(effects.add(&rules, food, Application::plain(PLAYER), START_MS));
        assert!(effects.add(&rules, stun, hit_by(MOB), START_MS));
        effects.remove_categories(&rules, &[]);
        assert!(
            effects.holds(food) && effects.holds(stun),
            "no category ends nothing"
        );
        effects.remove_categories(&rules, &["foodutility".to_owned()]);
        assert!(!effects.holds(food), "the food is of FoodUtility");
        assert!(effects.holds(stun), "the stun is not");
    }

    #[test]
    fn stacks_rise_to_the_max_and_applications_go_on() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        let buff = crc(&rules, BUFF);
        for _ in 0..6 {
            effects.add(&rules, buff, Application::plain(PLAYER), START_MS);
        }
        let held = &effects.held[0];
        assert_eq!((held.stacks, held.applications), (3, 6));
        let rule = rules.get(buff).expect("rule");
        assert_eq!(effects.potency(&rules, held, rule), 3.0);
    }

    #[test]
    fn a_withdrawal_lowers_the_applications_and_ends_the_effect_at_none() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        let buff = crc(&rules, BUFF);
        for _ in 0..4 {
            effects.add(&rules, buff, Application::plain(PLAYER), START_MS);
        }
        effects.withdraw(buff, 3);
        assert_eq!(
            effects.applications(buff),
            Some(1),
            "three areas left, one holds it"
        );
        effects.withdraw(buff, 1);
        assert!(!effects.holds(buff), "the last area left");
        effects.add(&rules, buff, Application::plain(PLAYER), START_MS);
        assert_eq!(
            effects.applications(buff),
            Some(1),
            "a new entry counts from 1"
        );
        effects.withdraw(crc(&rules, FOOD), 1);
    }

    #[test]
    fn an_action_takes_one_stack_or_only_its_own_effect_off() {
        const OTHER: u64 = PLAYER + 1;
        let rules = rules();
        let mut effects = StatusEffects::default();
        let buff = crc(&rules, BUFF);
        for _ in 0..2 {
            effects.add(&rules, buff, Application::plain(PLAYER), START_MS);
        }
        effects.take_off(&rules, buff, PLAYER, (true, false), START_MS);
        assert_eq!(effects.held[0].stacks, 1, "one stack off, the effect stays");
        effects.take_off(&rules, buff, OTHER, (false, true), START_MS);
        assert!(effects.holds(buff), "another holder's action leaves it");
        effects.take_off(&rules, buff, PLAYER, (true, true), START_MS);
        assert!(!effects.holds(buff), "the last stack off ends it");
        effects.take_off(&rules, buff, PLAYER, (false, false), START_MS);
    }

    #[test]
    fn the_out_of_combat_effect_triples_the_food_and_ends_at_a_hit() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        let food = crc(&rules, FOOD);
        effects.add(&rules, food, Application::plain(PLAYER), START_MS);
        let alone = effects.potency(&rules, &effects.held[0], rules.get(food).expect("food"));
        effects.add(
            &rules,
            crc(&rules, REGEN),
            Application::plain(PLAYER),
            START_MS,
        );
        let with_regen = effects.potency(&rules, &effects.held[0], rules.get(food).expect("food"));
        assert_eq!((alone, with_regen), (1.0, 3.0), "PassiveFoodRegen=2");
        effects.hit_taken(&rules);
        assert!(!effects.holds(crc(&rules, REGEN)));
        assert!(effects.holds(food));
    }

    #[test]
    fn a_consumable_effect_changes_no_vitals_here() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        let application = Application {
            origin: Origin::Consumable,
            ..Application::plain(PLAYER)
        };
        effects.add(&rules, crc(&rules, FOOD), application, START_MS);
        assert!(
            effects
                .tick(&rules, START_MS + 10_000, MAX_HEALTH)
                .is_empty()
        );
    }

    #[test]
    fn a_death_ends_the_effects_that_end_at_death_and_a_new_life_those_of_respawn() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        effects.add(&rules, crc(&rules, BLEED), hit_by(MOB), START_MS);
        effects.add(
            &rules,
            crc(&rules, FOOD),
            Application::plain(PLAYER),
            START_MS,
        );
        effects.set_dead(&rules, true, START_MS);
        assert!(!effects.holds(crc(&rules, BLEED)));
        assert!(effects.holds(crc(&rules, FOOD)), "no RemoveOnDeath");
        assert!(
            !effects.add(&rules, crc(&rules, BLEED), hit_by(MOB), START_MS),
            "dead"
        );
    }

    #[test]
    fn the_equip_load_shortens_a_stun_by_its_duration_mod() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        effects.add(
            &rules,
            crc(&rules, LOAD),
            Application::plain(PLAYER),
            START_MS,
        );
        effects.add(&rules, crc(&rules, STUN), hit_by(MOB), START_MS);
        let stun = &effects.held[effects.index(crc(&rules, STUN)).expect("stun")];
        assert_eq!(stun.ends_ms, Some(START_MS + 1_600), "2 s x (1 - 0.2)");
    }

    /// Retail own bodies (component 44 of open world ledgers): every own state carries the
    /// territory's running lifestyle buffs in full, empty where none runs, with the state's
    /// version; outside every territory the group is not sent.
    #[test]
    fn the_owner_state_carries_the_territory_s_lifestyle_buffs() {
        const CHEFS_PASSION: u32 = 0xc36a_43b4;
        const ENDS_NS: u64 = 0x18d4_731c_5867_a230;
        let rules = rules();
        let mut effects = StatusEffects::default();
        let clock = EffectClock {
            spawned_ms: Some(START_MS),
        };
        let mut version = 0;
        let territory_of = |effects: &mut StatusEffects, version: &mut u64| {
            effects.refresh_state(&rules, version, clock);
            let member = effects.take_member(false)?;
            let MemberState::StatusEffects(state) = member.state else {
                panic!("status effects member");
            };
            Some(state.territory)
        };
        assert_eq!(
            territory_of(&mut effects, &mut version),
            Some(None),
            "no territory"
        );
        effects.set_territory_effects(Some(vec![(CHEFS_PASSION, ENDS_NS)]));
        assert_eq!(
            territory_of(&mut effects, &mut version),
            Some(Some(KeyedList::full(2, vec![(CHEFS_PASSION, ENDS_NS)])))
        );
        effects.set_territory_effects(Some(vec![(CHEFS_PASSION, ENDS_NS)]));
        assert_eq!(territory_of(&mut effects, &mut version), None, "no change");
        effects.set_territory_effects(Some(Vec::new()));
        assert_eq!(
            territory_of(&mut effects, &mut version),
            Some(Some(KeyedList::full(3, Vec::new()))),
            "the buff ended: an empty map"
        );
    }

    #[test]
    fn the_owner_state_puts_predicted_timers_in_ticks_and_others_in_unix_ns() {
        let rules = rules();
        let mut effects = StatusEffects::default();
        let clock = EffectClock {
            spawned_ms: Some(START_MS),
        };
        effects.add(
            &rules,
            crc(&rules, LOAD),
            Application::plain(PLAYER),
            START_MS,
        );
        let mut version = 0;
        effects.refresh_state(&rules, &mut version, clock);
        let member = effects.take_member(false).expect("due");
        let MemberState::StatusEffects(state) = member.state else {
            panic!("status effects member");
        };
        assert_eq!(
            state.local, None,
            "only the lightweight map, as retail at the spawn"
        );
        assert_eq!(
            state.lightweight,
            Some(EffectMap::full(
                1,
                vec![(rules.by_id(LOAD).expect("load").key, 65_507)]
            )),
            "retail: tick 1 less 30"
        );
        effects.add(
            &rules,
            crc(&rules, SPRINT),
            Application::plain(PLAYER),
            START_MS + 1_000,
        );
        effects.add(&rules, crc(&rules, BLEED), hit_by(MOB), START_MS + 1_000);
        effects.refresh_state(&rules, &mut version, clock);
        let MemberState::StatusEffects(state) = effects.take_member(false).expect("due").state
        else {
            panic!("status effects member");
        };
        let Some(EffectMap::Full(lightweight)) = state.lightweight else {
            panic!("lightweight map");
        };
        let sprint_key = rules.by_id(SPRINT).expect("sprint").key;
        assert!(
            lightweight.elements.contains(&(
                sprint_key,
                SPAWN_TICK + 1_850 * TICKS_PER_SECOND / MS_PER_SECOND
            )),
            "the end tick"
        );
        let Some(EffectMap::Full(local)) = state.local else {
            panic!("local map");
        };
        assert_eq!(local.elements.len(), 1);
        assert_eq!(local.elements[0].1.end_unix_ns, unix_ns(START_MS + 11_000));
        assert!(effects.take_member(false).is_none(), "sent once");
        assert!(
            effects.take_member(true).is_some(),
            "again with the first card"
        );
    }

    #[test]
    fn an_effect_by_its_id_is_held_and_an_unknown_id_is_not() {
        const MUTATION_POTENCY: f64 = 2.0;
        const SOURCE: u64 = 7;
        let rules = rules();
        let mut effects = StatusEffects::default();
        assert!(effects.add_by_id(&rules, BLEED, MUTATION_POTENCY, SOURCE, 0));
        assert!(effects.holds(crc(&rules, BLEED)));
        assert!(!effects.add_by_id(&rules, "NotAnEffect", MUTATION_POTENCY, SOURCE, 0));
    }

    /// Retail `newchar-retail-2026-09-18`: `Status_OutOfCombat_PassiveRegen` came at 806.419 s,
    /// healed 40 at 807.435 s and filled the health at 808.436 s, and was gone at 808.469 s; no
    /// 4298 came for its heals. The effect is the global list's `OutOfCombat_PassiveRegen`
    /// action's (`playeractions_global`, build 25810808): the script runner applies it at the
    /// hurt player's record and takes it off at the first record with the health full.
    #[test]
    fn the_out_of_combat_regen_ends_at_the_max_health_and_sends_no_heal_number() {
        use std::sync::Arc;

        use nw_messages::LookDir;

        use crate::world::tests::{
            NOW, camera_record, connection, join, messages_to, runner_world, standing,
        };

        /// Its heal (`Health` 40).
        const REGEN_HEAL: u32 = 40;
        /// Less than two of its heals.
        const HURT: u32 = 50;
        /// The tick after the heal that fills the health.
        const NEXT_TICK_MS: u64 = 33;
        /// The counter of the record before the first one.
        const RECORDS_FROM: u16 = 40;
        let mut world = runner_world();
        Arc::make_mut(&mut world.content).status_effects = rules();
        join(&mut world, PLAYER, 0.0);
        let entity = world.player_by_number(PLAYER).expect("player");
        let client = connection(PLAYER);
        let body = world
            .world
            .get::<crate::world::Body>(entity)
            .expect("body")
            .motion
            .position();
        let view = LookDir {
            yaw: 0.0,
            pitch: 0.0,
        };
        let regen = crc(&world.content.status_effects, REGEN);
        let max = {
            let mut vitals = world.world.get_mut::<Vitals>(entity).expect("vitals");
            vitals.health.take(HURT);
            vitals.health.max()
        };
        let mut counter = RECORDS_FROM;
        let mut state = |world: &mut SimWorld, at_ms: u64| {
            counter += 1;
            world.server_ms = at_ms;
            let record = camera_record(counter, body, view, [0.0; 2], &standing(), &standing());
            let _ = world.move_from_input(&client, &[record], NOW);
            world.tick_status_effects(NOW);
            let health = world.world.get::<Vitals>(entity).expect("vitals").health;
            let holds = world
                .world
                .get::<Player>(entity)
                .expect("player")
                .status_effects
                .holds(regen);
            (health.current(), holds)
        };
        let _ = world.take_messages();
        assert_eq!(state(&mut world, START_MS), (max - HURT, true), "hurt");
        assert_eq!(
            state(&mut world, START_MS + MS_PER_SECOND),
            (max - HURT + REGEN_HEAL, true),
            "its first heal a second later"
        );
        assert_eq!(
            state(&mut world, START_MS + 2 * MS_PER_SECOND),
            (max, true),
            "the heal that fills the health"
        );
        assert_eq!(
            state(&mut world, START_MS + 2 * MS_PER_SECOND + NEXT_TICK_MS),
            (max, false),
            "gone at the next record"
        );
        assert!(
            !messages_to(&world.take_messages(), PLAYER)
                .iter()
                .any(|message| matches!(message, ServerMessage::OnHealed(_))),
            "no heal number"
        );
    }
}

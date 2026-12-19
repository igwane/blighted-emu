// SPDX-License-Identifier: AGPL-3.0-or-later
//! The player script runner in the sim ([`nw_sim_core::cage_runner`]): each input record of a
//! player goes through the game's own action lists, with the server's state of the player for the
//! tests the lists do not hold (its gear, cooldowns, mana, heart rune charge, status effects, body
//! speed, mount, swim, settings), and the layers the runner plays become the player's slayer state
//! ([`super::slayer::SlayerTrack::cage_step`]). What its running actions ask of the player's
//! abilities (cooldowns, mana, heart rune charge, casts, strikes, shots) goes to its ability
//! ledger ([`AbilityRun::apply`]), the move markers of its fragments to the body
//! ([`MoveMarkers`]), and the main hand its actions draw, swap or sheathe to the player's gear
//! ([`Gear::take_hands`]).

use nw_content::combat::CombatData;
use nw_formats::mannequin::{
    CageWorld, CooldownTest, EmoteRequest, EngineTest, ManaCompare, StatusTest, ValueCompare,
};
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::client_input::{GAMEPAD_FLAG_BIT, PLAY_INTERACTION_ANIMATION_KIND};
use nw_messages::paperdoll::slot;
use nw_messages::{InputRecord, MAX_MAPPED_SLOTS};
use nw_sim_core::cage_body::{
    Belonging, BodyFacts, ControllerFits, FishingFacts, GritLevel, MountFacts, SpellSpawnState,
};
use nw_sim_core::cage_runner::{CageFrame, CageRunner, EffectChange, LayerPlay, frame_us};
use nw_sim_core::cage_sources::{Interacting, source_tags, weapon_tags};
use nw_sim_core::movement::Ground;
use nw_sim_core::traversal::TraversalFacts;

use super::Player;
use super::abilities::{
    AbilityRecord, AbilityRun, CLIENT_SETTINGS_ON, HolderWorld, MoveMarkers, OWN_EFFECT_POTENCY,
    PlayerHolder,
};
use super::fishing::FISHING_SLOT;
use super::gathering::{CageGather, GATHER_IMPACT_MARKER};
use super::gear::{Gear, HandMove, unix_ns};
use super::hit_reaction::GRIT_MAX;
use crate::player_content::PlayerContent;
use crate::tail_trace::{InputPart, PartClock};

/// Hundredths of a metre in one metre (`MoveSpeed` compares hundredths of a metre a second).
const CENTI_PER_UNIT: f32 = 100.0;
/// The client setting that lets a weapon shoot with no ammo ([`CLIENT_SETTINGS_ON`]).
const AMMOLESS_SETTING: &str = "javelin.enable-ammoless-weapons";
/// The sprint delay that a reload, a shot, an attack or a landing puts on (`NoSprint`, 0.85 s).
/// The sprint lists test it by name (`Sprint_Start`, `Sprint`: `Not StatusEffect`), so it keeps
/// a new sprint from starting; the engine test `IfCanSprint` does not read it (its rule:
/// `nw_sim_core::cage_runner`). Observed (retail client traces 2026-12-16 a, b and d and
/// 2026-12-17 a): after a dodge the musket reload started again and `Sprint_Start` waited the
/// delay's 0.85 s (2 of 2), yet 2 of 2 `Nav_Stop` starts at 4.5 m/s or more with the delay on
/// picked the `Sprint` row (2026-12-16 d record 6784, `Nav_Stop_2H_Ranged_Stand_Sprint`); ours
/// read `IfCanSprint` false and played the `Run` row. Whether the other `NoSprint` effects stop
/// `IfCanSprint`: Unknown.
const SPRINT_DELAY_EFFECT: &str = "Sprint_Delay_Timer";
/// The facts of a player for its runner's tests that the world holds (its vitals, its mount,
/// what it belongs to, its place), read before the player itself ([`step`]).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct CageHealth<'a> {
    /// The health as a share of its max (0 to 1).
    pub(super) share: f64,
    /// Dead.
    pub(super) dead: bool,
    /// On death's door.
    pub(super) deaths_door: bool,
    /// Whole consecutive hit reactions since the last dodge (`IfCanBreakReaction`).
    pub(super) reaction_count: u8,
    /// The grit value ([`super::hit_reaction::Grit`], `IfGritValue`).
    pub(super) grit: f32,
    /// Its mount ([`super::mount::PlayerMount::cage_facts`]).
    pub(super) mount: MountFacts,
    /// Its group, war, arena and game mode.
    pub(super) belong: Belonging,
    /// It trades with another player.
    pub(super) trading: bool,
    /// The road share at its place (`IfOnRoad`).
    pub(super) road_share: f64,
    /// Its open gather ([`super::gathering::cage_gather`]).
    pub(super) gather: Option<CageGather<'a>>,
    /// The weight of its bag as a share of its encumbrance limit
    /// ([`super::SimWorld::encumbrance_share`], `IfEncumbered`).
    pub(super) encumbrance: f64,
}

/// The server's answers to the tests the player's action lists do not hold for themselves: the
/// player's own facts ([`HolderWorld`]), its ability ledger (cooldowns, mana, heart rune
/// charge) and its body ([`BodyFacts`]).
pub(super) struct CageEngine<'a> {
    world: HolderWorld<'a>,
    run: &'a AbilityRun,
    runner: &'a CageRunner,
    body: BodyFacts,
    now_ms: u64,
    /// What the gatherable and the crafting station the player uses give
    /// ([`nw_content::player_cage::GATHERABLE_SOURCE`],
    /// [`nw_content::player_cage::STATION_SOURCE`]).
    interacting: Interacting<'a>,
    /// The emote the input record asks for ([`emote_request`]).
    emote: Option<EmoteRequest>,
}

impl CageWorld for CageEngine<'_> {
    fn tag(&self, _tag: &str) -> bool {
        false
    }

    fn marker(&self, _marker: &str) -> bool {
        false
    }

    fn input(&self, _input: &str) -> bool {
        false
    }

    fn cooldown(&self, test: &CooldownTest) -> bool {
        self.run.cooldown_test(test, self.now_ms)
    }

    fn move_speed(&self, centi_mps: i32, compare: ValueCompare, _output: bool) -> bool {
        self.body.moves(centi_mps, compare)
    }

    /// The mana of the cost row (`ManaCosts_Player`) compares with the player's mana; a cost
    /// row no list names holds for none.
    fn mana_cost(&self, cost: &str, compare: ManaCompare) -> bool {
        self.runner
            .mana_cost(cost)
            .is_some_and(|cost| self.run.mana_holds(cost, compare))
    }

    fn charge_amount(&self, compare: ManaCompare, value: u32) -> bool {
        self.run.charge_holds(compare, value)
    }

    fn status_effect(&self, test: &StatusTest) -> bool {
        self.world.status_effect(test)
    }

    fn ability_active(&self, ability: &str) -> bool {
        self.world.ability_active(ability)
    }

    fn slot_holds_item(&self, slot: &str) -> bool {
        self.world.slot_holds_item(slot)
    }

    fn tag_in_slot(&self, tag: &str, slot: &str) -> bool {
        self.world.tag_in_slot(tag, slot)
    }

    fn config_var(&self, variable: &str) -> bool {
        self.world.config_var(variable)
    }

    fn required_equipment(&self, classes: &[String]) -> bool {
        self.world.required_equipment(classes)
    }

    fn source_tags(&self, source: &str, slot: &str) -> Vec<String> {
        source_tags(
            (source, slot),
            |slot| self.world.holder().tags_in_slot(slot),
            &self.interacting,
        )
    }

    fn source_fragment(&self, source: &str) -> Option<String> {
        self.interacting.fragment_of(source).map(str::to_owned)
    }

    fn emote(&self) -> Option<EmoteRequest> {
        self.emote.clone()
    }

    fn other(&self, test: &EngineTest) -> bool {
        self.body.answer(test).unwrap_or_default()
    }
}

/// The start fragment of the object whose interaction animation `record` asks for (a request of
/// kind [`PLAY_INTERACTION_ANIMATION_KIND`]): the `Interaction` source of the player's
/// `InteractionAnimation` ([`nw_content::player_cage::INTERACTION_SOURCE`]). The client asks in
/// each record while the player holds the key (Observed: retail `09a_m5_defendsettlement`,
/// 631.096 s to 632.033 s, one request in each record). `None` for another record or an object
/// with no animation.
fn animation_fragment<'c>(content: &'c PlayerContent, record: &InputRecord) -> Option<&'c str> {
    let request = record.bit_8.as_ref()?.interaction()?;
    (request.kind == PLAY_INTERACTION_ANIMATION_KIND)
        .then(|| {
            content
                .interaction_animations
                .fragment_of(request.target_entity)
        })
        .flatten()
}

/// The emote `record` asks for ([`InputRecord::emote_id`]), with its fragment when the emote is
/// enabled and is free or the account of `player` holds an entitlement for it
/// ([`nw_content::emotes::EmoteTable`]); `None` for a record that asks for none.
fn emote_request(
    content: &PlayerContent,
    player: &Player,
    record: &InputRecord,
) -> Option<EmoteRequest> {
    let id = record.emote_id()?;
    let fragment = content
        .emotes
        .fragment_for(id, |needed| {
            player
                .entitlements
                .iter()
                .any(|held| held.eq_ignore_ascii_case(needed))
        })
        .map(str::to_owned);
    Some(EmoteRequest { id, fragment })
}

/// How far the feet of `player` are over the floor of `ground` under them while it is off the
/// floor and does not swim, metres; 0 on the floor. Over a place with no floor data it is as high
/// as can be: every `HeightToGround` holds, as for a body off the floor before the tests read
/// the height.
fn height_to_ground(player: &Player, ground: &dyn Ground) -> f32 {
    if player.tracked.is_grounded() || player.tracked.is_swimming() {
        return 0.0;
    }
    let feet = player.tracked.position();
    ground
        .floor_at(feet.x, feet.y, feet.z)
        .map_or(f32::INFINITY, |floor| (feet.z - floor).max(0.0))
}

/// The stance tags of the tool the gather hand holds ([`Gear::hold_tool`]: the hands show
/// [`slot::GATHERABLE_HAND`] drawn), the worn item of `tool_slot`; `None` while the hand holds
/// no tool. Inferred: the client's paper doll gives the tag state the tags of the item in the
/// gather hand as it gives those of a drawn weapon (retail's mining sequence `2161` is the
/// `Gather` entry `2H_Melee,Pick,Mining`; `Pick` is no tag of the gathering action).
fn gather_hand_tags(
    data: &CombatData,
    gear: Option<&Gear>,
    tool_slot: Option<u32>,
) -> Option<Vec<String>> {
    let gear = gear.filter(|gear| gear.hands().drawn == Some(slot::GATHERABLE_HAND))?;
    weapon_tags(data, gear.worn_item(tool_slot?)?)
}

/// The item classes of the weapon in the hand of `gear` (`item`) and of its off-hand item: the
/// lists that name one of them are on ([`CageRunner::lists_on`]).
fn weapon_classes(data: &CombatData, gear: Option<&Gear>, item: Option<&str>) -> Vec<String> {
    item.into_iter()
        .chain(gear.and_then(Gear::off_hand_weapon))
        .flat_map(|item| data.weapon_item_classes(item))
        .cloned()
        .collect()
}

/// The yaw (the camera yaw convention) that the script runner of `player` reads as its body's
/// facing in `record`: its character-relative stick and key tests and its velocity direction
/// tests read it. A game pad's record reads the server body's own yaw
/// ([`nw_sim_core::TrackedBody::body_yaw`]), which the facing entries turn at their rates.
/// Observed (sweep, `FUN_142bf50e0`, the `IfAnalogInput` test): with
/// `UseCharacterRelativeAngle` (field `+0x3d`) the client turns the stick by the record's view
/// rotation (state `+0xd0`) and measures it against the entity's own rotation (slot `0x50`, then
/// slot `0x28`). The facing other players see ([`super::facing::Facing`]) takes a pad stick's
/// way at once: read by the runner, every stick lay ahead of the body. Observed (VM 2026-12-14,
/// build e6d07e79, a pad player's records 18718 and 18719): the runner's body turn went from 173
/// to 12 degrees in one record while the server body still ran the other way, and
/// `Sprint_180_Turn` ran in none of 2,415 pad records with a tilted stick. A keyboard's record
/// keeps the facing other players see (findings `2026-12-10-client-movement-combat-sweep.md`,
/// pass 15: not changed for the keys).
pub(super) fn runner_facing_yaw(player: &Player, record: &InputRecord) -> Option<f32> {
    let pad = record.bit_0.unwrap_or_default() >> GAMEPAD_FLAG_BIT & 1 == 1;
    if pad {
        player.tracked.body_yaw().or(player.facing.yaw)
    } else {
        player.facing.yaw
    }
}

/// Notes the capsule sizes `fits` that fit where a player's body stands in `noted`: whether they
/// changed. The inventory and storage (`Inventory_UI`, `ResizeType` `Default`) and a gather
/// (`Gather`, `Crouch`) start only where their capsule fits; where it does not, the client takes
/// the server's state and closes the screen (live 2026-12-12). A Discord report (16 Dec): on one
/// self-hosted server the inventory and storage closed at once and no gather started, on flat
/// ground too; the change shows where the server found no room.
pub(super) fn note_capsule_fits(noted: &mut ControllerFits, fits: ControllerFits) -> bool {
    let changed = *noted != fits;
    *noted = fits;
    changed
}

/// Reads input `record` (frame time `frame_s`, counter `counter`) of `player` into its script
/// runner `runner` at `now_ms` (`server_ms` on the server clock, which the status effect store
/// keeps), with the body turned `body_turn_deg` clockwise of the camera, the weapon in the hand
/// out (`drawn`) as the server has it in this record, its `health`, and the level `ground` its
/// body stands on (with the solids shown to it: the capsule sizes that fit there). The runner's
/// ability effects go to the player's ability ledger and its move markers to the ledger's
/// [`MoveMarkers`]; the status effects its actions apply or take off change the player's. The
/// main hand its actions leave goes to the player's gear ([`Gear::take_hands`]): the layers it
/// plays and what that did to the gear.
pub(super) fn step(
    runner: &CageRunner,
    (data, content): (&CombatData, &PlayerContent),
    player: &mut Player,
    (record, counter, frame_s): (&InputRecord, u16, f32),
    (body_turn_deg, drawn, health): (f32, bool, CageHealth<'_>),
    ground: &dyn Ground,
    (now_ms, server_ms): (u64, u64),
) -> (Vec<LayerPlay>, HandMove) {
    let mut parts = PartClock::new();
    let item = player
        .gear
        .as_ref()
        .and_then(Gear::main_weapon)
        .map(|(item, _)| item.to_owned());
    let holder = PlayerHolder::of(
        (data, content),
        (
            &player.masteries,
            player.gear.as_ref(),
            &player.attributes,
            &player.status_effects,
            player.number,
        ),
        item.as_deref().unwrap_or_default(),
    );
    let [right, forward] = player.tracked.velocity();
    let equip_load = player.tracked.equip_load();
    let mana = f64::from(player.abilities.mana.current);
    let mana_max = f64::from(player.abilities.mana.max);
    let mana_share = if mana_max > 0.0 {
        (mana / mana_max).clamp(0.0, 1.0)
    } else {
        0.0
    };
    parts.input(InputPart::ActionFacts);
    let height_to_ground_m = height_to_ground(player, ground);
    let controller_fits = ControllerFits::at(ground, player.tracked.position());
    if note_capsule_fits(&mut player.capsule_fits, controller_fits) {
        tracing::debug!(
            player = player.number,
            at = ?player.tracked.position(),
            standing = controller_fits.default,
            crouched = controller_fits.crouch,
            "capsule fit changed"
        );
    }
    let traversal = TraversalFacts::ahead(
        ground,
        player.tracked.position(),
        player.tracked.traversal_way(),
    );
    parts.input(InputPart::ActionGround);
    let body = BodyFacts {
        // A speed of a few metres a second.
        centi_mps: (right.hypot(forward) * CENTI_PER_UNIT).round() as i32,
        control: player
            .status_effects
            .control_where(&content.status_effects, |rule| {
                rule.id != SPRINT_DELAY_EFFECT
            }),
        mounted: player.tracked.is_mounted(),
        encumbrance: health.encumbrance,
        height_to_ground_m,
        swimming: player.tracked.is_swimming(),
        health_share: health.share,
        dead: health.dead,
        deaths_door: health.deaths_door,
        stamina: f64::from(player.stamina.current()),
        stamina_share: player.stamina.share(),
        in_combat: player.combat.in_combat(),
        ammoless: CLIENT_SETTINGS_ON.contains(&AMMOLESS_SETTING),
        equip_load,
        body_turn_deg,
        reaction_count: health.reaction_count,
        ammo_loaded: player
            .gear
            .as_ref()
            .and_then(Gear::held_loaded)
            .map(i32::from),
        mana,
        mana_share,
        road_share: health.road_share,
        loadout_open: player.looking_through_loadout,
        grit: GritLevel {
            active: player
                .attack_playing
                .as_ref()
                .is_some_and(|playing| playing.grit_on(now_ms)),
            value: f64::from(health.grit),
            max: f64::from(GRIT_MAX),
        },
        velocity: [f64::from(right), f64::from(forward), 0.0],
        // Before its first input it faces yaw 0, as its body turn reads it.
        facing_yaw: runner_facing_yaw(player, record).unwrap_or_default(),
        mount: health.mount,
        belong: health.belong,
        trading: health.trading,
        in_house: player.travel.inside().is_some(),
        fast_travel: player.travel.fast_travel_channels(),
        unstuck: player.travel.unstuck_due(),
        auto_traverse: player.slayer.auto_traverse(),
        spell_spawn: if player.abilities.spell_placed() {
            SpellSpawnState::Passed
        } else {
            SpellSpawnState::None
        },
        controller_fits,
        traversal,
        interaction_request: player.interaction,
        fishing: FishingFacts {
            state: player.fishing.state(),
            pole: player
                .gear
                .as_ref()
                .is_some_and(|gear| gear.worn_item(FISHING_SLOT).is_some()),
        },
    };
    let gather = health.gather.unwrap_or_default();
    let tags: Vec<String> = gather_hand_tags(data, player.gear.as_ref(), gather.tool_slot)
        .unwrap_or_else(|| holder.hand_tags(drawn));
    let interacting = Interacting::of(
        runner.cage(),
        (gather.action, gather.fragment),
        player.station.as_deref(),
        animation_fragment(content, record),
    );
    let active_slot = player.gear.as_ref().map_or(0, |gear| {
        let slot_id = gear.drawn().unwrap_or_else(|| gear.active());
        slot_id.saturating_sub(slot::MAIN_HAND_OPTION_1).min(2) as u8
    });
    let stats = holder.stats();
    let (plays, markers, body_motion) = {
        let engine = CageEngine {
            world: HolderWorld::of(&holder),
            run: &player.abilities,
            runner,
            body,
            now_ms,
            interacting,
            emote: emote_request(content, player, record),
        };
        let frame = CageFrame {
            frame_us: frame_us(frame_s),
            inputs: data.ability_inputs_on(|number| record.input_on(number)),
            weapon_classes: weapon_classes(data, player.gear.as_ref(), item.as_deref()),
            tags,
            drawn,
            active_slot,
            stick: record.left_stick(),
            body_turn_deg,
            settings: player.slayer.settings(),
            record_flags: record.bit_0.unwrap_or_default(),
            key_abilities: (0..MAX_MAPPED_SLOTS)
                .map(|key| player.masteries.mapped_to(key).collect())
                .collect(),
            engine: &engine,
        };
        parts.input(InputPart::ActionFacts);
        let plays =
            player
                .slayer
                .cage_step(runner, &frame, record.slayer_input(), (counter, frame_s));
        parts.input(InputPart::ActionRunner);
        let markers =
            MoveMarkers::read(|marker| runner.marker(player.slayer.cage_state(), &frame, marker));
        player.gather_impacts.note(
            runner.marker(player.slayer.cage_state(), &frame, GATHER_IMPACT_MARKER),
            now_ms,
        );
        // The body turns by the running actions' facing entries and rolls by their clip motion.
        let body_motion = runner.body_motion(player.slayer.cage_state(), &frame);
        parts.input(InputPart::ActionMarkers);
        (plays, markers, body_motion)
    };
    player.tracked.set_action_motion(body_motion);
    let hand_move = player
        .slayer
        .take_cage_hand_change()
        .zip(player.gear.as_mut())
        .map_or(HandMove::Kept, |(hand, gear)| {
            gear.take_hands(
                (u32::from(hand.active_slot), hand.drawn),
                now_ms,
                unix_ns(server_ms),
            )
        });
    for load in player.slayer.take_cage_ammo_loads() {
        if let Some(gear) = player.gear.as_mut() {
            gear.load_held(load, now_ms);
        }
    }
    let effects = player.slayer.take_cage_ability_effects();
    let ability_record = AbilityRecord {
        player: player.number,
        stats,
        key: player.slayer.cage_state().ability_key().unwrap_or_default(),
        counter,
        now_ms,
        server_ms,
    };
    player.abilities.apply(effects, runner, &ability_record);
    player.abilities.set_markers(markers);
    let number = player.number;
    let rules = &content.status_effects;
    for change in player.slayer.take_cage_effects() {
        match change {
            EffectChange::Apply(effect) => {
                player.status_effects.add_by_id(
                    rules,
                    &effect,
                    OWN_EFFECT_POTENCY,
                    number,
                    server_ms,
                );
            }
            EffectChange::Remove {
                effect,
                one_stack,
                owned_only,
            } => player.status_effects.take_off(
                rules,
                lowercase_crc32(&effect),
                number,
                (one_stack, owned_only),
                server_ms,
            ),
        }
    }
    parts.input(InputPart::ActionEffects);
    (plays, hand_move)
}

#[cfg(test)]
mod tests {
    use nw_messages::alc::LookDir;
    use nw_messages::client_keys::{ClientControls, ClientKey, InputDevice};

    use super::super::attack::INPUT_RECORD_MS;
    use super::super::members::own_state_counter;
    use super::super::tests::{
        NOW, TEST_OWN_STATE_LEAD, camera_record, connection, join, runner_world, tick,
    };
    use super::super::{Body, gear};
    use super::*;

    /// A fit is noted once per change: the first step and each change of a size.
    #[test]
    fn a_capsule_fit_is_noted_when_it_changes() {
        let open = ControllerFits {
            default: true,
            crouch: true,
            prone: true,
            mount: true,
        };
        let low_roof = ControllerFits {
            default: false,
            ..open
        };
        let mut noted = ControllerFits::default();
        assert!(note_capsule_fits(&mut noted, open), "the first step");
        assert!(!note_capsule_fits(&mut noted, open), "no change");
        assert!(
            note_capsule_fits(&mut noted, low_roof),
            "the standing capsule"
        );
        assert_eq!(noted, low_roof);
    }

    /// A record that asks for the interaction animation of an inn's mirrored bed (kind 64, the
    /// live target of 2026-12-09 17:11:14 UTC) gives the runner's `Interaction` source the bed's
    /// start fragment; the same record with another kind or an object with no animation gives
    /// none, so `InteractionAnimation` plays its own fragment there.
    #[test]
    fn a_kind_64_record_gives_the_start_fragment_of_its_object() {
        use nw_messages::client_input::{Bit8, InteractionRequest, LORE_KIND};
        use nw_world::WorldFile;
        use nw_world::interaction_animations::{ObjectAnimations, SliceAnimations, slice_key};
        use nw_world::slice_data::SpawnedSlice;
        use std::collections::{BTreeMap, HashMap};
        const BED: u64 = 0x4460_f10e_8d27_337f;
        const OTHER_OBJECT: u64 = 0x8c80_f10e_97a7_35c7;
        const BED_SLICE: &str = "slices/pois/interactfurniture/poi_interactfurniture_bed_mirrored";
        const BED_ANIMATION: &str = "HousingItemLieOnBedMirror";
        const BED_FRAGMENT: &str = "Interact_Bed_Mirror";
        const INTERACTION: u64 = 1;
        let world = WorldFile {
            spawned: vec![SpawnedSlice {
                id: BED,
                slice: BED_SLICE.to_owned(),
                ..SpawnedSlice::default()
            }],
            ..WorldFile::default()
        };
        let slices = SliceAnimations {
            by_slice: BTreeMap::from([(slice_key(BED_SLICE), BED_ANIMATION.to_owned())]),
        };
        let fragments = HashMap::from([(BED_ANIMATION.to_lowercase(), BED_FRAGMENT.to_owned())]);
        let content = PlayerContent {
            interaction_animations: ObjectAnimations::build(&world, &slices, &fragments),
            ..PlayerContent::default()
        };
        let record = |kind: u8, target_entity: u64| InputRecord {
            bit_8: Some(
                Bit8::of_interaction(
                    InteractionRequest {
                        target: [0; nw_messages::wire::RAW_ID_LEN],
                        target_entity,
                        interaction: INTERACTION,
                        kind,
                        gatherable: None,
                    },
                    &[],
                )
                .expect("body"),
            ),
            ..InputRecord::default()
        };
        assert_eq!(
            animation_fragment(&content, &record(PLAY_INTERACTION_ANIMATION_KIND, BED)),
            Some(BED_FRAGMENT)
        );
        assert_eq!(animation_fragment(&content, &record(LORE_KIND, BED)), None);
        assert_eq!(
            animation_fragment(
                &content,
                &record(PLAY_INTERACTION_ANIMATION_KIND, OTHER_OBJECT)
            ),
            None
        );
        assert_eq!(animation_fragment(&content, &InputRecord::default()), None);
    }

    /// The sheathe key at rest takes the sword's tags out of the tag state in its own record
    /// (`Sheathe_MainHand_1_UB` unsets the paper doll tags of `MAIN_HAND_OPTION_1` and sets
    /// `Unarmed` as it starts): the first slot plays the idle with the weapon away there, as the
    /// second slot starts the sheathe, long before the weapon leaves the hand at the
    /// `sheathe_weapon` marker. Retail, the two key presses at rest with the weapon drawn: the
    /// first slot went from `31/4042` to `31/1081` and the second slot started state 44 in the
    /// press record (2026-06-13 20:12:17.510 local [2026-06-14 00:12:17.510 UTC], record 2756),
    /// and from `26/2035` to `26/3050` with state 44 in the press record (2026-07-08
    /// 13:22:47.530 local [17:22:47.530 UTC], record 954); with the dodge held too, 87 of 89
    /// presses with the weapon drawn changed the first slot in the press record. The second slot
    /// rests in the record the sheathe's `IfFragmentDone` ends it, as retail's put-aways
    /// (`CageRunner::puts_a_main_hand_away`): live 2026-12-13, ours rested 6 records later and
    /// the client took over its sheathe in each of them.
    #[test]
    fn the_sheathe_key_plays_the_idle_with_the_weapon_away_in_its_own_record() {
        /// The wire state of `Sheathe_UpperBody` (fragment state 43).
        const SHEATHE_STATE: u64 = 44;
        /// The wire state of the upper rest (fragment state 44).
        const UPPER_REST_STATE: u64 = 45;
        /// The records of the sword's sheathe: its row of 600 ms, done 0.2 s before its end.
        const SHEATHE_RECORDS: u16 = 12;
        /// The retail sequence of `Idle` with the weapon away (record 2756 above).
        const AWAY_IDLE_SEQUENCE: u64 = 1081;
        /// The record of the key press.
        const PRESS: u16 = 2;
        /// Records past the sword's `sheathe_weapon` marker (400 ms).
        const RECORDS: u16 = 20;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.0,
        };
        let mut world = runner_world();
        join(&mut world, 1, 0.0);
        let entity = world.by_connection[&connection(1)];
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            player.gear = gear::tests::starter_gear();
            assert!(player.gear.as_mut().expect("gear").draw_to_attack(1));
        }
        tick(&mut world, NOW);
        let body = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let up = ClientControls::new(InputDevice::Keys);
        let mut before = up.clone();
        let mut first_slot = Vec::new();
        let mut second_slot = Vec::new();
        for counter in 1..=RECORDS {
            let controls = if counter == PRESS {
                up.clone().with_keys(&[ClientKey::Sheathe])
            } else {
                up.clone()
            };
            let record = camera_record(counter, body, VIEW, [0.0; 2], &controls, &before);
            before = controls;
            let at = NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
            let _ = world.move_from_input(&connection(1), &[record], at);
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let number = own_state_counter(TEST_OWN_STATE_LEAD, counter);
            player.slayer.advance(number, at);
            let due = player.slayer.take_due();
            if counter == PRESS {
                let second = due.slots.map(|slots| slots.second);
                assert_eq!(
                    second.map(|second| (second.state, second.started)),
                    Some((Some(SHEATHE_STATE), Some(number))),
                    "the sheathe starts in the press record"
                );
            }
            first_slot.push((counter, due.state.map(|state| state.sequence)));
            if let Some(slots) = due.slots {
                second_slot.push((slots.second.state, slots.second.started));
            }
        }
        let rest = second_slot
            .iter()
            .find(|(state, _)| *state == Some(UPPER_REST_STATE));
        assert_eq!(
            rest,
            Some(&(
                Some(UPPER_REST_STATE),
                Some(own_state_counter(
                    TEST_OWN_STATE_LEAD,
                    PRESS + SHEATHE_RECORDS
                ))
            )),
            "the second slot rests as the sheathe ends: {second_slot:?}"
        );
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!(
            player.gear.as_ref().and_then(Gear::drawn),
            None,
            "the weapon left the hand at its marker"
        );
        let changes: Vec<(u16, u64)> = first_slot
            .into_iter()
            .filter_map(|(counter, sequence)| sequence.map(|sequence| (counter, sequence)))
            .collect();
        assert!(
            changes
                .iter()
                .any(|&(counter, sequence)| counter < PRESS && sequence != AWAY_IDLE_SEQUENCE),
            "the drawn idle before the key: {changes:?}"
        );
        let from_press: Vec<&(u16, u64)> = changes
            .iter()
            .filter(|(counter, _)| *counter >= PRESS)
            .collect();
        assert_eq!(
            from_press.first(),
            Some(&&(PRESS, AWAY_IDLE_SEQUENCE)),
            "the idle with the weapon away in the press record: {changes:?}"
        );
        assert!(
            from_press
                .iter()
                .all(|(_, sequence)| *sequence == AWAY_IDLE_SEQUENCE),
            "no drawn idle again: {changes:?}"
        );
    }

    /// A player who comes into the world with the weapon away and presses the dodge with the
    /// back key held rolls back in strafe mode, as the client does: the hand's
    /// [`nw_sim_core::cage_runner::SHEATHED_HAND_TAG`] is a weapon class tag of `CombatNav`
    /// (live 2026-12-08, record 1555: the client's `Dodge_Roll_Fast_BackNav` with the gauntlet
    /// away; the live server rolled forward). A pad reads the strafe setting by its own name
    /// (`LockedStrafeMovement_Alternate`, off), so `CombatNav` is off and a stick pulled back
    /// rolls forward the way the stick points (`Dodge_Forward`: any input direction,
    /// `playeractions_dodge.actionlist`, build 25810808). The test gear is a medium load, so the
    /// roll is the medium one.
    #[test]
    fn a_player_with_the_weapon_away_rolls_back_on_the_back_key_and_toward_a_pulled_pad_stick() {
        /// The wire sequence of `Dodge_Roll_BackNav` (sequence 4876).
        const BACK_ROLL_SEQUENCE: u64 = 4877;
        /// The wire sequence of `Dodge_Roll` with no direction tag (sequence 4840).
        const FORWARD_ROLL_SEQUENCE: u64 = 4841;
        /// Off the test map's edge at x = 0: a pad body turned round may step a hair west.
        const JOIN_X: f32 = 5.0;
        /// The record of the dodge press.
        const PRESS: u16 = 3;
        const RECORDS: u16 = 6;
        /// The pad's left stick pulled back (right, forward).
        const STICK_BACK: [f32; 2] = [0.0, -1.0];
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.0,
        };
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let mut world = runner_world();
            join(&mut world, 1, JOIN_X);
            let entity = world.by_connection[&connection(1)];
            world.world.get_mut::<Player>(entity).expect("player").gear =
                gear::tests::starter_gear();
            tick(&mut world, NOW);
            let body = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let back = match device {
                InputDevice::Keys => ClientControls::new(device).with_keys(&[ClientKey::Back]),
                InputDevice::Pad => ClientControls::new(device).with_stick(STICK_BACK),
            };
            let roll = match device {
                InputDevice::Keys => BACK_ROLL_SEQUENCE,
                InputDevice::Pad => FORWARD_ROLL_SEQUENCE,
            };
            let mut before = ClientControls::new(device);
            let mut rolls = Vec::new();
            for counter in 1..=RECORDS {
                let controls = if counter == PRESS {
                    let mut keys = back.keys.clone();
                    keys.push(ClientKey::Dodge);
                    back.clone().with_keys(&keys)
                } else {
                    back.clone()
                };
                let record = camera_record(counter, body, VIEW, [0.0; 2], &controls, &before);
                before = controls;
                let at = NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
                let _ = world.move_from_input(&connection(1), &[record], at);
                let mut player = world.world.get_mut::<Player>(entity).expect("player");
                assert_eq!(
                    player.gear.as_ref().and_then(Gear::drawn),
                    None,
                    "{device:?}: the weapon stays away"
                );
                let number = own_state_counter(TEST_OWN_STATE_LEAD, counter);
                player.slayer.advance(number, at);
                let due = player.slayer.take_due();
                if counter >= PRESS
                    && let Some(sequence) = due.state.map(|state| state.sequence)
                {
                    rolls.push((counter, sequence));
                }
            }
            assert_eq!(
                rolls.first(),
                Some(&(PRESS, roll)),
                "{device:?}: the roll in the press record: {rolls:?}"
            );
            assert!(
                rolls.iter().all(|(_, sequence)| *sequence == roll),
                "{device:?}: the roll plays on: {rolls:?}"
            );
            let after = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            assert!(
                after.y < body.y,
                "{device:?}: the body goes back, away from the camera's forward: {body:?} to {after:?}"
            );
        }
    }

    /// A tester's report (live VM 2026-12-11, 15:11 UTC): with the fishing pole out, the attack
    /// key swung the flail in the hand at each cast and reel. The server's runner never started
    /// `Fishing_SubState`: it answered no to `HasTool` and read only `FishingUnequipped` from
    /// `IfFishingIsInState`, so the attack key started `Attack_Start_Charge` (its log shows the
    /// flail's `AttackAction` tags in the cast's records). With a pole worn the fishing key starts
    /// the fishing action, whose `FishingPole` tag keeps the attack lists off, and the attack key,
    /// held and let go, casts with no attack action.
    #[test]
    fn the_attack_key_with_the_pole_out_casts_and_starts_no_attack() {
        use nw_content::fishing::FishingRules;
        use nw_content::generated::{FishingPolesData, MasterItemDefinitions, Tables};
        use nw_content::table::Table;
        use nw_messages::fishing::FishingState;

        use super::super::fishing::FISHING_SLOT;
        use super::super::gear::ItemReason;
        const POLE: &str = "2hFishingPoleT1";
        const FISHING_ACTION: &str = "Fishing_SubState";
        const ATTACK_START_ACTION: &str = "Attack_Start_Charge";
        const FISHING_POLE_TAG: &str = "FishingPole";
        const JOIN_X: f32 = 5.0;
        /// The record of the fishing key; the pole is out 534 ms (16 records) later.
        const FISHING_PRESS: u16 = 2;
        /// The attack key is held from this record to the one before its release.
        const ATTACK_PRESS: u16 = 30;
        const ATTACK_RELEASE: u16 = 45;
        const RECORDS: u16 = 50;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.0,
        };
        fn table<T>(rows: Vec<T>) -> Table<T> {
            Table {
                source_path: String::new(),
                unique_id: String::new(),
                rows,
            }
        }
        let pole_row: FishingPolesData = serde_json::from_value(serde_json::json!({
            "id": POLE, "cast_distance_range": "5-20", "fish_rarity_roll_modifier": 1.0,
            "fish_size_roll_modifier": 0, "summer_fish_rarity_roll_modifier": 0.0,
            "fish_reel_time_seconds": 8, "line_tension_gain_per_second": 12.5,
            "line_tension_recover_per_second": 47.0,
        }))
        .expect("pole row");
        let pole_item: MasterItemDefinitions = serde_json::from_value(serde_json::json!({
            "item_id": POLE, "item_class": "EquippableTool+FishingPole", "item_stats_ref": POLE,
        }))
        .expect("item row");
        let mut world = runner_world();
        let mut content = (*world.content).clone();
        content.kits = gear::tests::kits_with(&[(POLE, "EquippableTool+FishingPole")]);
        content.fishing = FishingRules::from_tables(&Tables {
            fishing_poles_data: vec![table(vec![pole_row])],
            master_item_definitions: vec![table(vec![pole_item])],
            ..Tables::default()
        });
        world.content = std::sync::Arc::new(content);
        join(&mut world, 1, JOIN_X);
        let entity = world.by_connection[&connection(1)];
        let pole = world.content.kits.item(POLE).cloned().expect("pole");
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let mut worn = gear::tests::starter_gear();
            worn.as_mut()
                .expect("gear")
                .renew(&pole, (1, FISHING_SLOT), 0, ItemReason::GmGive);
            player.gear = worn;
        }
        tick(&mut world, NOW);
        let body = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let rest = ClientControls::new(InputDevice::Keys);
        let mut before = rest.clone();
        let mut states = Vec::new();
        for counter in 1..=RECORDS {
            let controls = match counter {
                FISHING_PRESS => rest.clone().with_keys(&[ClientKey::Fishing]),
                ATTACK_PRESS..ATTACK_RELEASE => rest.clone().with_keys(&[ClientKey::Attack]),
                _ => rest.clone(),
            };
            let record = camera_record(counter, body, VIEW, [0.0; 2], &controls, &before);
            before = controls;
            let at = NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
            let _ = world.move_from_input(&connection(1), std::slice::from_ref(&record), at);
            world.fishing_input(&connection(1), &[record], at);
            world.tick_fishing(at);
            let player = world.world.get::<Player>(entity).expect("player");
            let runner = player.slayer.cage_state();
            assert!(
                !world.cage_runner.runs(runner, ATTACK_START_ACTION),
                "record {counter}: no attack starts with the pole out"
            );
            if counter > FISHING_PRESS {
                assert!(
                    world.cage_runner.runs(runner, FISHING_ACTION),
                    "record {counter}: the fishing action runs"
                );
                assert!(
                    player
                        .slayer
                        .cage_tags()
                        .iter()
                        .any(|tag| tag == FISHING_POLE_TAG),
                    "record {counter}: its tag keeps the attack lists off"
                );
            }
            states.push(player.fishing.state());
        }
        assert!(
            states.contains(&FishingState::CastStart) && states.contains(&FishingState::CastEnd),
            "the held key charged the cast and its release cast: {states:?}"
        );
    }

    /// A player climbed the town wall of Monarch's Bluffs live (2026-12-08 18:32:05 UTC, record
    /// 2138): the client played `Mantle_High` (2264) from the ground. The top's standing space
    /// moves into the wall's face (Observed: `FUN_14415f540` gives `FUN_144168a60` the face's
    /// normal, negated); along the body's own way one side sample fell in a 3.5 cm crack of the
    /// top, ours found no mantle and jumped (1207), then climbed a record late from the jump.
    /// The top slopes up from the face: the mantle's top is the floor its cast down finds a
    /// metre ahead (Observed: `FUN_14415f540`), 125.8 m there.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_town_wall_a_player_climbed_live_holds_a_mantle() {
        use nw_sim_core::movement::Position;
        use nw_sim_core::traversal::TraversalFacts;
        const FEET: Position = Position {
            x: 7_294.401,
            y: 3_757.996_6,
            z: 123.311_07,
        };
        const YAW: f32 = 3.124;
        const WALL_TOP_M: f32 = 125.8;
        const TOP_TOLERANCE_M: f32 = 0.05;
        let (ground, _) = nw_sim_core::test_support::installed_player_ground(
            nw_world::dungeon_scripts::OPEN_WORLD_LEVEL,
        );
        let way = [-YAW.sin(), YAW.cos()];
        let mantle = TraversalFacts::ahead(&ground, FEET, way)
            .mantle
            .expect("the wall holds a mantle");
        assert!(
            (FEET.z + mantle.rise_m - WALL_TOP_M).abs() <= TOP_TOLERANCE_M,
            "the mantle's top is the wall's: {mantle:?}"
        );
    }

    /// Live 2026-12-11 (VM, a flail and shield player, client trace `ownaction-body-20261211a`
    /// from 18:26:13 UTC): the client drew and blocked with the shield rows
    /// (`Unsheathe_UpperBody` with `Shield_OH`), the server's own states without them
    /// (`Block_UpperBody_Raise` `1H_Melee`), and the client was taken over at each block. Every
    /// shield item of the game data gives the off hand the shield's tag.
    #[cfg(feature = "local-data")]
    #[test]
    fn every_shield_item_gives_the_off_hand_the_shield_tag() {
        use nw_content::combat::{CombatData, CombatRows};
        use nw_sim_core::cage_sources::off_hand_tags;
        /// The shield's stance tag (`MannequinTag`).
        const SHIELD_TAG: &str = "Shield_OH";
        /// The item ids of the shields: `1hShield...`.
        const SHIELD_ITEM_PREFIX: &str = "1hshield";
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let data = CombatData::from_tables(&bundle.tables, &CombatRows::default()).expect("rows");
        let shields: Vec<&str> = bundle
            .tables
            .master_item_definitions
            .iter()
            .flat_map(|table| &table.rows)
            .filter(|row| row.item_stats_ref.is_some())
            .map(|row| row.item_id.as_str())
            .filter(|item| item.to_lowercase().starts_with(SHIELD_ITEM_PREFIX))
            .collect();
        assert!(!shields.is_empty(), "the game data has shields");
        let untagged: Vec<&str> = shields
            .iter()
            .copied()
            .filter(|item| {
                !off_hand_tags(&data, item)
                    .iter()
                    .any(|tag| tag == SHIELD_TAG)
            })
            .collect();
        assert!(
            untagged.is_empty(),
            "{} of {} shields give no {SHIELD_TAG}: {:?}",
            untagged.len(),
            shields.len(),
            &untagged[..untagged.len().min(20)]
        );
    }

    /// Live 2026-12-09 (player record 5419 at 20:38:46 UTC, 7756 at 20:40:04 UTC): the server's
    /// body met a ledge first and slid along it, and its detection looked along the slide. The
    /// client mantled into the face along its keys; the server jumped and pulled it back down.
    /// Along the keys each ledge holds a mantle, along the slide the first holds none.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_ledges_a_player_mantled_live_while_the_server_slid_hold_a_mantle_along_the_keys() {
        use nw_sim_core::movement::Position;
        use nw_sim_core::traversal::TraversalFacts;
        /// Server feet, the record's view yaw, and the slide's way (none: the slide ran along
        /// the keys there).
        const LEDGES: [(Position, f32, Option<[f32; 2]>); 2] = [
            (
                Position {
                    x: 7_339.458_5,
                    y: 3_777.312_7,
                    z: 122.886_12,
                },
                3.099_564,
                Some([-1.0, 0.0]),
            ),
            (
                Position {
                    x: 7_295.922,
                    y: 3_746.883,
                    z: 126.524_96,
                },
                -1.567_585,
                None,
            ),
        ];
        let (ground, _) = nw_sim_core::test_support::installed_player_ground(
            nw_world::dungeon_scripts::OPEN_WORLD_LEVEL,
        );
        for (feet, yaw, slide) in LEDGES {
            let keys_way = [-yaw.sin(), yaw.cos()];
            assert!(
                TraversalFacts::ahead(&ground, feet, keys_way)
                    .mantle
                    .is_some(),
                "{feet:?} holds a mantle along the keys"
            );
            if let Some(slide) = slide {
                assert!(
                    TraversalFacts::ahead(&ground, feet, slide).mantle.is_none(),
                    "{feet:?} holds none along the slide"
                );
            }
        }
    }
}

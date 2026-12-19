// SPDX-License-Identifier: AGPL-3.0-or-later
//! The player script runner: the server runs the game's own action lists of the player grid
//! (`combat/player-cage.json`) for every animation layer of a player, as the client does, fed
//! only by the player's input records (design note `2026-12-01-server-led-movement-rules.md`,
//! sections 19, 35 and 37; engine facts: findings `2026-12-03-cage-engine.md`, sections 1 to 7,
//! both in the research repository).
//!
//! Each input record ([`CageRunner::step`]):
//! 1. The running actions go on. An action whose own grid cell is not `Never` and whose
//!    activation holds (or whose wish was kept) is installed again, as its own cell's scope
//!    behavior says (findings 6.4 and 6.5: the hook with the action as both sides): `Passive`
//!    leaves it; `Moderate` reinstalls it in place: its fragment plays on and its activities
//!    marked `ResetWhenReinstalled` start again (Inferred from the data: `Nav` reinstalls each
//!    record while a move key is held and its looping `Strafe` plays on; its speed tag picks
//!    `Walk`, `Run` or `Sprint` again only so); `Aggressive` stops it and asks for it again
//!    through the queue. A true deactivation condition finishes an action; a fragment
//!    that does not loop finishes at its length (Inferred); a transition clip in its window, with
//!    its input on and its condition true, switches the fragment (`NewFragment`) or asks for
//!    another action (`NewAction`) through the same queue (Inferred, findings 7).
//! 2. The queue: every action of the grid's lists that are on (no weapon requirement, or the held
//!    weapon's item class), in grid order then file order, that is not running (unless its own
//!    grid cell lets it start again), not started by the server only, whose input requirements
//!    held within their back ticks, whose grid cell lets it start from every running action
//!    (`Never` blocks, `Always` lets, a condition cell lets while its condition or its buffer
//!    condition holds; an action ignored by the grid skips the test both ways; an action on no
//!    scope is not installed in the controller and takes no part), and whose activation holds.
//! 3. The start: the queue by priority (highest first), then queue order; the first takes each
//!    scope; against a running action on a shared scope the cell's scope behavior decides:
//!    `Passive` waits; `Moderate` and `Aggressive` take the scopes, and the old action stops on
//!    all its scopes (`Aggressive` also stops the actions on no scope); a condition cell whose
//!    condition fails waits (its buffer condition keeps the wish to the next record). The
//!    entries that did not start try again in a new pass while a pass starts one (at most
//!    5 passes, Observed: the client's controller update).
//! 4. The activities of the running actions: a tag activity or a tag group clear is on while
//!    the conditions of the `IfThenElse` branches it is in hold, from the record they come to
//!    hold (at once for an action that starts) to the record they stop holding or its action
//!    ends; it makes its start change as it comes on (after its `DelayTimer`) and its end change
//!    as it goes off (Observed in the lists: `Nav_Stop`'s "Reset Nav Tags after settling" clears
//!    the `NavigationType` group once its `PreventNav` and `ResumeNav` markers are over; the
//!    end change with the start change not made yet is Inferred).
//! 5. The layers: each running action's fragment plays in its layer and state
//!    ([`FragmentStates`]); its sequence is the fragment's for the tag state
//!    ([`PlayerSlayer::sequence_for`]).
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use nw_content::fragment_states::FragmentStates;
use nw_content::player_abilities::{
    AbilityList, FragmentEnd, FragmentRow, FragmentTime, FragmentTransition, ListAction, SpellRow,
    TransitionTo,
};
use nw_content::player_attacks::{AttackHit, BasicAttack};
use nw_content::player_cage::PlayerCage;
use nw_content::player_slayer::PlayerSlayer;
use nw_formats::mannequin::{
    ActionPhase, AmmoLoad, AnalogTest, CageWorld, CastKind, Condition, CooldownActivity,
    CooldownLength, CooldownStart, CooldownTest, EngineTest, GridRule, InputTest, ManaCompare,
    MoveClear, ReactionRow, RuleTransition, ScopeBehavior, SlotTest, StateCase, StatusTest,
    TagCase, TagChange, TagGroup, TimeTest, ValueCompare,
};
use nw_formats::mannequin_motion::{AnalogStick, BodyMotion, KeyMotion};
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::client_input::GAMEPAD_FLAG_BIT;

use crate::cage_body::{CAN_SPRINT_TEST, Damage, SpellSpawnState};
use crate::cage_sources::{
    ACTIVE_MAIN_HAND, MAIN_HAND_OPTIONS, OFF_HAND, PAPERDOLL_SOURCE, slot_key,
};
use crate::character::{
    AbilityKeys, ActionMotion, BodyFacing, ClipTurn, DrivenStep, FacingAim, KeptVelocity,
    MountFacing,
};

/// The canonical paperdoll slot key for sheathe/active-weapon tracking: resolves
/// `ACTIVE_MAIN_HAND_WEAPON` through the active weapon option (`SetActiveWeapon`) or the player's
/// active main-hand slot (`MAIN_HAND_OPTION_1` to `3`), and collapses off-hand aliases to
/// [`OFF_HAND`] ([`slot_key`]).
fn resolve_slot<'a>(slot: &'a str, active_slot: u8, weapon_option: Option<&'a str>) -> &'a str {
    if slot.eq_ignore_ascii_case(ACTIVE_MAIN_HAND) {
        if let Some(option) = weapon_option {
            return normalize_option_slot(option);
        }
        return MAIN_HAND_SLOTS
            .get(usize::from(active_slot))
            .copied()
            .unwrap_or(MAIN_HAND_SLOTS[0]);
    }
    // The main hand options after and before the active one, around the three (Inferred from
    // their uses: `Weapon_Foley` and the `*_Sheathed` conditions of `playeractions_global` test
    // the active slot, `NEXT_MAIN_HAND_WEAPON` and `PREV_MAIN_HAND_WEAPON` together, so the two
    // name the other weapons).
    let count = MAIN_HAND_SLOTS.len();
    let active = usize::from(active_slot).min(count - 1);
    if slot.eq_ignore_ascii_case(NEXT_MAIN_HAND_SLOT) {
        return MAIN_HAND_SLOTS[(active + 1) % count];
    }
    if slot.eq_ignore_ascii_case(PREV_MAIN_HAND_SLOT) {
        return MAIN_HAND_SLOTS[(active + count - 1) % count];
    }
    normalize_option_slot(slot_key(slot))
}

/// The main-hand option in use, as the actions' slot aliases read it: the active slot
/// ([`RunnerState::active_slot`]) and the option an action put in use by name
/// ([`RunnerState::weapon_option`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveHand {
    slot: u8,
    option: Option<String>,
}

impl ActiveHand {
    /// The hand the runner's state holds.
    fn of(state: &RunnerState) -> Self {
        Self {
            slot: state.active_slot,
            option: state.weapon_option.clone(),
        }
    }

    /// The slot that alias `slot` names with this hand in use ([`resolve_slot`]).
    fn resolve<'a>(&'a self, slot: &'a str) -> &'a str {
        resolve_slot(slot, self.slot, self.option.as_deref())
    }

    /// The hand after the state case `case` comes on (`enter`) or goes off: a `SetActiveWeapon`
    /// of a main-hand option makes it the active slot, another option (`heart-gem-slot`) is held
    /// by name, and one with `UnsetOnExit` lets go of that name as it goes off. `None` for
    /// another case.
    fn after(&self, case: &StateCase, enter: bool) -> Option<Self> {
        let StateCase::ActiveWeapon {
            option,
            unset_on_exit,
        } = case
        else {
            return None;
        };
        if enter {
            Some(
                match MAIN_HAND_SLOTS
                    .iter()
                    .position(|slot| normalize_option_slot(option) == *slot)
                {
                    Some(index) => Self {
                        slot: u8::try_from(index).unwrap_or(self.slot),
                        option: None,
                    },
                    None => Self {
                        slot: self.slot,
                        option: Some(option.clone()),
                    },
                },
            )
        } else {
            Some(Self {
                slot: self.slot,
                option: self.option.clone().filter(|_| !*unset_on_exit),
            })
        }
    }
}

/// Maps `SetActiveWeapon` hyphenated option names (`main-hand-option-1`..`3`) to their paperdoll
/// slot aliases (`MAIN_HAND_OPTION_1`..`3`), leaving other slot names unchanged.
fn normalize_option_slot(slot: &str) -> &str {
    if slot.eq_ignore_ascii_case("main-hand-option-1")
        || slot.eq_ignore_ascii_case(MAIN_HAND_SLOTS[0])
    {
        MAIN_HAND_SLOTS[0]
    } else if slot.eq_ignore_ascii_case("main-hand-option-2")
        || slot.eq_ignore_ascii_case(MAIN_HAND_SLOTS[1])
    {
        MAIN_HAND_SLOTS[1]
    } else if slot.eq_ignore_ascii_case("main-hand-option-3")
        || slot.eq_ignore_ascii_case(MAIN_HAND_SLOTS[2])
    {
        MAIN_HAND_SLOTS[2]
    } else {
        slot
    }
}

/// The three main-hand weapon option slot aliases in paperdoll order (`0`, `1`, `2`), as
/// [`MAIN_HAND_OPTIONS`] names them.
const MAIN_HAND_SLOTS: [&str; 3] = [
    MAIN_HAND_OPTIONS[0].0,
    MAIN_HAND_OPTIONS[1].0,
    MAIN_HAND_OPTIONS[2].0,
];

/// The grid's alias that names every alias in a rule.
const ANY_ALIAS: &str = "*";
/// The upper-body layer and its state with no upper-body action (findings, section 3).
const UPPER_LAYER: u8 = 1;
/// The aim look-pose layer (`AimPose`): a 15-way pose blend that stays installed until its
/// deactivation condition holds, never auto-finishing at `row.length_ms`.
const AIM_LAYER: u8 = 2;
/// The upper-body layer's state with no action: it plays no sequence.
const UPPER_REST_STATE: u8 = 44;
/// The full-body layer.
const BODY_LAYER: u8 = 0;
/// The marker from which a hit reaction's fragment lets the next action start: the fragment
/// holds to it, not to its hit's stun ([`FragmentEnd::Stunned`]).
const CAN_TRANSITION_MARKER: &str = "CanTransition";
/// The full-body states of the jump (`JumpV2`, `Jump_Standing`, `Jump_Strafe`) and of the fall
/// (`Fall`), counted from 0 (`combat/fragment-states.json`; the client's script registers them
/// as 13 and 12: `FUN_141ddf9b0`, `FUN_141ddf890`).
const JUMP_STATE: u8 = 13;
const FALL_STATE: u8 = 12;
/// How long a fall right after a jump keeps showing the jump on the full-body layer, ms from
/// the jump's start ([`CageRunner::hold_jump_through_fall`]). Observed (retail own ledgers,
/// `seqmine-2026-11-17`): a jump went to `Fall` 1,516 to 1,551 ms after its start in 230 of 230
/// (median 1,533), and every landing from a jump came before that (`Land_SprintV2`,
/// `Land_Sprint_Diagonal`, `Land`, `Land_Roll`: 3,347 of 3,347 by 1,567 ms). The action lists
/// start `Fall_From_Jump` at 500 ms (the `Jump` rows' transition clip); live 2026-12-09
/// (records 1902 and 3446) the server sent the fall about 460 ms after the jump and the client,
/// still in its own `JumpV2`, was taken over to it. The client's fall state code tests whether
/// it came from the jump state (`FUN_1423eff80` compares the state before with the jump state's
/// member, script + 0xb90). Inferred: the script keeps the jump's sequence through that fall.
const JUMP_FALL_HOLD_MS: u64 = 1_533;
/// How many records after the first record of its instant clip a step with a buffered clip to a
/// new action ([`TransitionTo::Action`]) starts, when its input and condition hold in that
/// record: a held key, or a press kept from the buffer window. Inferred: the key fired the
/// buffered clip in its window, and the step starts at the buffered clip's exit, not in the
/// instant clip's update. Observed (C text, findings `2026-12-07-runner-live-test.md`): the
/// buffered clip's exit (`FUN_14257e550`) starts the transition when the clip ran to its end
/// (its end minus 1/30 s) and still owns the request.
///
/// A step with a buffered clip to a fragment of the running action ([`TransitionTo::Fragment`])
/// starts in the first record of its instant clip, as a step with no buffered clip: the exit
/// needs no new action. Observed (retail own rifle ledgers, findings 6.12 of
/// `2026-12-03-cage-engine.md`): the musket's `Firearm_ReadyWeapon_UpperBody` goes on to
/// `Firearm_Shoot_Primary_UpperBody` (buffered from 0, instant from 300 ms, a press needed:
/// `Aim_Shoot`) 8 records after the record that started it, 267 ms, where a step to an action
/// takes 2 records more. Inferred: the extra records of a step to an action are the new action's
/// way through the action queue and its install (findings 6.2 and 6.4 of the same note;
/// the runner test `a_marker_starts_its_action_one_record_after_a_transition_of_its_time`).
///
/// Observed (VM
/// 2026-12-10, client trace against the runner, a press kept from the window): the hatchet's
/// `Attack_Start_Charge_C2` came at client record 5951 and ours at 5948, C4 at 5975 and ours at
/// 5972, the flail's C2 at 3073 and ours at 3071, when a kept press took the step in the instant
/// clip's first record. Observed (retail own ledgers, `seqmine-2026-11-17/attackseq3`, the key held):
/// the great sword's step from
/// `Attack_Heavy_Charged` (700 ms) to `Attack_Start_Charge_C2` came 22 records after the heavy's
/// start in 2,031 of 2,120; from `Attack_Heavy_Charged_C2` (500 ms) to `Attack_Start_Charge_C3`
/// 16 in 1,323 of 1,443; from `Attack_Primary` (700 ms) to `Attack_Start_Charge_C2` 22 in 90 of
/// 151; the war hammer's heavy (1,000 ms) 31 in 90 of 112. A step with no buffered clip, the
/// great sword's `Attack_Start_Charge` to `Attack_Heavy_Charged` at 667 ms, came 19 records
/// after its start in 2,464 of 2,524, as the runner's instant step does.
///
/// A step from a fragment with no full-body scope ([`FULL_BODY_SCOPE`]) starts in the first
/// record of its instant clip. Observed (retail own ledgers, findings
/// `2026-12-01-staff-held-heavy.md`): the life staff's next cast came 26 records after a heavy
/// cast's start (`Magic_Staff_Cast_Primary_C2`, `UpperBody`, instant clip at 900 ms) and 28
/// after a light cast's (`C1`, 967 ms), the charge and the light in one input record; live
/// (client trace 2026-12-11, records 6129 to 6155) the client started the charge 26 records
/// after the heavy. Every step that waits ([`BUFFERED_EXIT_RECORDS`]) is from a full-body
/// fragment; the client code that tells the two apart is Unknown.
const BUFFERED_EXIT_RECORDS: u8 = 2;

/// Which running actions [`CageRunner::go_on`] moves on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoOn {
    /// Every running action, and the transition asks of the record before: the record's first
    /// pass.
    Every,
    /// The actions a transition clip of this record handed on to, installed by its walk: a key
    /// clip of theirs off the body layer that is on asks for its action in that record
    /// ([`TransitionAsk`]); nothing else of them moves on until the next record. Observed (retail own ledgers, findings
    /// `2026-12-01-staff-held-heavy.md`): a staff press with the key up at the link sent the
    /// charge and the light cast in the same input record (`18=934` then `18=140`); the charge's
    /// light step is at 33 ms. Live (client trace 2026-12-11, record 6155): the client started
    /// `Attack_Start_Charge_Upperbody` and `Magic_Staff_Cast_Primary_C1` in one record; ours
    /// started the light a record after the charge.
    InstalledNow,
}
/// The scope of a fragment that plays on the whole body.
const FULL_BODY_SCOPE: &str = "FullBody";
/// The full-body states in which the upper-body layer with no action plays no state at all,
/// not [`UPPER_REST_STATE`]: death (0), swim (5), mount up (19) and the station and other
/// interactions (23). Observed (retail census of the own states, 725 ledgers of
/// `seqmine-2026-11-17/attackseq3`): the second slot was cleared in 757 of 757 own states in
/// state 0, 519 of 519 in 5, 1,256 of 1,264 in 19 and 2,651 of 2,676 in 23, and in at most 1.3 %
/// in every other state but 3 and 7. Observed (patched client trace, live play 2026-12-08): the
/// client's own upper layer was cleared in 169 of 169 own records in state 23, and the server's
/// state 44 there made take-overs.
const UPPER_CLEARED_BODY_STATES: [u8; 4] = [0, 5, 19, 23];
/// The hit reaction fragment in which the upper-body layer with no action plays no state
/// (Observed, the same census: the stun loop sequences of state 3 had the second slot cleared in
/// 269 of 269 own states; the other reactions of state 3 in about 60 %, with no rule found).
const UPPER_CLEARED_BODY_FRAGMENT: &str = "r_Stun_Loop";
/// The posture tag of a standing character.
const STAND_TAG: &str = "Stand";
/// The weapon class tag the tag state holds while no weapon is out in the hand. Observed (live
/// 2026-12-08 01:10 UTC [2026-12-07 20:10 local], records 207 to 1985, the void gauntlet away from
/// login): the client played the plain `Idle`, `Strafe` and `Sprint` and the strafe roll
/// `Dodge_Roll_Fast_BackNav` (`4821`, records 1555 and 1587); none of those fragments has an
/// `Unarmed` row and no gauntlet row played, and the `BackNav` roll of `playeractions_dodge` needs
/// strafe mode, which needs a weapon class tag. The sheathe action sets this tag as it puts the
/// weapon away (`playeractions_sheathe.actionlist`). The live server, with no class tag, rolled
/// forward (`4844`) and started `Sprint` at 1071, and its own states took the client over three
/// records later (the client's `4844` from 1558 and its `Sprint` "started 1071" at 1075).
pub const SHEATHED_HAND_TAG: &str = "Unarmed";

/// `IfAliasStatus GridAlias Status ActiveTime ActiveTimeComparisonType`: an action of a grid
/// alias has a status, for a time.
const ALIAS_STATUS_TEST: &str = "IfAliasStatus";
/// The grid alias of the aim actions (the hatchet's `Hatchet_AimThrow_SubState` aim layer, state
/// 45).
const AIM_ALIAS: &str = "Aim";
/// The grid alias of the sprint actions (`Sprint_Start`, `Sprint`, the sprint 180s).
const SPRINT_ALIAS: &str = "Sprint";
/// The tag an aim substate holds while it aims down the sights.
const AIM_DOWN_SIGHTS_TAG: &str = "AimDownSights";
/// The aim tags under which the walk's stop ends in its install record
/// ([`CageRunner::aimed_stop_ends_at_install`]): the tags of `Nav_Stop`'s deactivation that the
/// bow's and the guns' aims set.
const AIMED_STOP_END_TAGS: [&str; 2] = ["Aim", AIM_DOWN_SIGHTS_TAG];
/// The upper-body state of an attack, a shot or a cast: no sprint while it plays, to one of
/// [`UPPER_ATTACK_FREE_MARKERS`] ([`CAN_SPRINT_TEST`]).
const UPPER_ATTACK_STATE: u8 = 32;
/// The markers from which an upper-body attack no longer holds the body in the strafe: the
/// sprint lists' `UpperBodyAttack` strafe case (`Not AllowCharacterRelativeNav`,
/// `CanTransition_UpperBody`, `CanCancel_UpperBody`; `playeractions_sprint.actionlist`).
const UPPER_ATTACK_FREE_MARKERS: [&str; 3] = [
    "AllowCharacterRelativeNav",
    "CanTransition_UpperBody",
    "CanCancel_UpperBody",
];
/// The grid alias of the upper-body attacks (the gauntlets' and staffs' light, charge and heavy,
/// the void gauntlet's abilities).
const UPPER_BODY_ATTACK_ALIAS: &str = "UpperBodyAttack";
/// The tag the attack actions set as they start and take off at their `CanTransition` marker
/// or as they stop.
const ATTACK_ACTION_TAG: &str = "AttackAction";
/// The own tag of the `Offhand` scope (`<ScopeDefs><Offhand layer="8" Tags="Offhand"/>`): the
/// scope adds it to its own entry lookup ([`CageRunner::sequence_tags`]).
const OFF_HAND_SCOPE_TAG: &str = "Offhand";
/// The off-hand tags for which `Player_Offhand.adb` holds `Offhand` entries: the stance tags
/// (tag group `WeaponStance_OH`; none for `Unarmed_OH`), and the tags of the off hand a sheathe
/// puts away, which the sheathe sets as the stance becomes `Unarmed_OH` (Observed, build
/// 25810808: the slayer table's `Sheathe_UpperBody_Offhand_..._From_Shield_OH`,
/// `_From_Melee_OH` and `_From_Ranged_OH` rows, none for `From_Torch_OH`; live 2026-12-12
/// 02:49:07.618 UTC, patched client trace: the sheathe of a sword with a shield played
/// `3298` `Sheathe_UpperBody_Offhand_From_1H_Melee_Sword_From_Shield_OH`, ours the plain
/// `2191`, which took the client's over and showed no sheathe).
const OFF_HAND_ENTRY_TAGS: [&str; 7] = [
    "Shield_OH",
    "Torch_OH",
    "Melee_OH",
    "Ranged_OH",
    "From_Shield_OH",
    "From_Melee_OH",
    "From_Ranged_OH",
];
/// The fragments whose sequences the client plays for an action's fragment, by the action's
/// fragment. Observed: the jump actions (`playeractions_traversal.actionlist`) name `Jump` and
/// `Jump_Diagonal`, and no game data file names `JumpV2` in place of them; yet the retail census
/// (1.42 M starts) has 20,075 starts of `JumpV2` sequences and none of `Jump` or `Jump_Diagonal`
/// sequences, and the client traces of 2026-12-07 and 2026-12-08 show `JumpV2` for every moving
/// jump, forward, back and diagonal (75 starts, the own player's and the seen players'), and no
/// `Jump` or `Jump_Diagonal` sequence. Inferred: the
/// client's code plays `JumpV2` for both. Live 2026-12-08 11:41 UTC: the server played
/// `Jump_Diagonal`, which has no slayer state, sent no first layer, and the client was taken over
/// at every running jump.
///
/// The fast travel's channel (`FastTravel`, from a shrine, an inn or a house) plays the unstuck's
/// kneel (`Unstuck_Teleport`). Observed: retail sent the `FastTravel` sequence (wire `05`) in
/// the stand's state, but it did not play live on 2026-11-07, 2026-11-08 (three times) and
/// 2026-12-08 12:23 UTC (the client trace shows state 30, sequence 4 for 27 s; the user saw no kneel);
/// the unstuck's kneel plays live. The user's call (2026-11-08): the fast travel kneel is the
/// unstuck's, and the server sent it from then until the runner (commit `ee95a95a`).
const PLAYED_FRAGMENTS: [(&str, &str); 3] = [
    ("Jump", "JumpV2"),
    ("Jump_Diagonal", "JumpV2"),
    ("FastTravel", "Unstuck_Teleport"),
];

/// When the client's jump (`JumpV2`, [`PLAYED_FRAGMENTS`]) lets the body land, ms from the
/// jump's start: its `AllowLand` marker. Observed (game paks, `JumpV2` row of
/// `playeractions_traversal` and `playeractions_fall`, every weapon tag with `ForwardNav`): the
/// row has no transitions and the markers `AllowLand` at 500 ms and `AllowFall` at 833 ms; the
/// `Jump` row the server runs goes to `Fall_From_Jump` at 500 ms and to `Land_Sprint` from 400 ms.
const JUMP_V2_ALLOW_LAND_MS: u64 = 500;
/// When the client's jump lets the body fall: its `AllowFall` marker ([`JUMP_V2_ALLOW_LAND_MS`]).
const JUMP_V2_ALLOW_FALL_MS: u64 = 833;

/// The jump's transitions that start at the client's jump markers in place of their row's
/// start: the fall at `AllowFall`, the sprint landings at `AllowLand`. Live 2026-12-14 (PC,
/// keys and controller, build `7edc486a`): the `Jump` row's fall at 500 ms set `Hard` 300 ms
/// later (`Fall_From_Jump`), and each running jump on flat ground landed in `Land_Roll` 767 ms
/// in and was taken back; retail (1,183 own key ledgers) landed `JumpV2` with `Land_SprintV2`
/// in 3,903 starts, most 15 to 29 records in, and with `Land_Roll` in 136. Live 2026-12-14
/// (PC, keys and mouse, build `6a655ca0`, record 1596): a running jump with the forward and
/// left keys onto a rail top 1.2 m up landed in the client at 500 ms
/// (`Land_Sprint_Diagonal_ForwardNav`), where the `Jump` row's `Land_Sprint_Diagonal` starts at
/// 933 ms; the server held the jump to 800 ms (`Land_Normal`), its body stood still on the rail
/// and the client was taken back into the jump 5 times. Retail (the same ledgers) landed the
/// diagonal and the straight sprint landing alike: 116 and 1,410 `JumpV2` starts, both most
/// often 30 records in.
const JUMP_V2_GATES: [(&str, u64); 3] = [
    ("Fall_From_Jump", JUMP_V2_ALLOW_FALL_MS),
    ("Land_Sprint", JUMP_V2_ALLOW_LAND_MS),
    ("Land_Sprint_Diagonal", JUMP_V2_ALLOW_LAND_MS),
];

/// Whether transition `transition` of fragment `fragment` is on `elapsed` ms into it: from the
/// client's jump marker for it when the client plays its jump ([`JUMP_V2_GATES`]), else from
/// its own start ([`FragmentTransition::on_at`]).
fn transition_on(fragment: &str, transition: &FragmentTransition, elapsed: u64) -> bool {
    let TransitionTo::Action(action) = &transition.to else {
        return transition.on_at(elapsed);
    };
    JUMP_V2_GATES
        .iter()
        .filter(|_| played_fragment(fragment) == JUMP_V2_FRAGMENT)
        .find(|(gated, _)| gated.eq_ignore_ascii_case(action))
        .map_or_else(
            || transition.on_at(elapsed),
            |(_, from_ms)| transition.on_from(*from_ms, elapsed),
        )
}

/// The jump's sprint landings, and the landing the runner plays in place of the straight one
/// ([`JUMP_LANDED_FRAGMENTS`]): an entry of theirs whose clip's root does not move leaves the body
/// to the keys, where any other root-only entry with such a clip stands it
/// ([`CageRunner::body_motion`]). Observed (build 25810808): the clips of `Land_SprintV2`
/// (`v2_*_jump_walk_f_to_land_walk_*`) and the one-handed `Land_Sprint` and
/// `Land_Sprint_Diagonal` entries have no root that moves. Retail ran on through them (1,183 own
/// key ledgers, starts from the jump at 4.5 to 7 m/s): 679 `Land_SprintV2` starts went 5.25 m/s
/// the first 4 records, 4.26 at the slowest and 5.35 from the tenth; 48
/// `Land_Sprint_Diagonal_ForwardNav` starts went 5.32, then 3.80 at the slowest and 5.36 from
/// the fifth. Live 2026-12-14 (PC, keys and mouse, build `6a655ca0`, records 1593 to 1609): the
/// body stood on a rail top it had landed on, and the client was taken back. The strafe jump's
/// landing `Land_Strafe` ([`STRAFE_JUMP_LANDED_FRAGMENTS`]) has no root that moves either.
/// Observed (patched client trace, retail run 2026-12-17, `Local2Retail-movement-01`): the body
/// ran on at 2.8 to 6.6 m/s through each of its 16 records (8 aimed landings, bow and musket).
const SPRINT_LANDING_FRAGMENTS: [&str; 4] = [
    "Land_Sprint",
    "Land_Sprint_Diagonal",
    "Land_SprintV2",
    "Land_Strafe",
];

/// The roll actions of `playeractions_dodge.actionlist` (build 25810808), whose own
/// `IfFragmentDone` reads done from their start while no move key or stick is held
/// ([`holds_a_move`]): such a roll ends at its `CanTransition` mark (`IfFragmentDone` and
/// `CanTransition`). With a move held, the grid's `Dodge` rule hands the roll to `Nav` or
/// `Sprint` at the same mark. Observed (retail client trace 2026-12-16 a, record 12193): a fast
/// roll with the forward key held went straight to `Sprint`; a roll that ended by itself there
/// went to `Sprint_Start` (the guard's stretch at 11852 got 14 records worse).
///
/// Observed (1,252 retail ledgers, own layer 0 from the roll state 7 to the next state): 16,655
/// of 21,552 rolls ended at 15 records, the 500 ms mark of the standing `Dodge_Roll`,
/// `Dodge_Roll_Fast` and `Dodge_Roll_Slow` rows (967 to 1,467 ms long); the standing
/// `Dodge_Stunlock` rows (mark at 667 ms) ended at 20 records; 7 rolls ran 43 records, the length
/// of a `Dodge_Roll`. With no move key held at the end, 606 of 1,107 ended at 15 records and the
/// most went on to `Idle` (519). Observed (patched client trace, live 2026-12-18 02:35:48 UTC,
/// records 12964 to 12999): the client ended a heavy back roll with no key at 500 ms; ours played
/// the clip on until a key press and the client was taken over. Why the client reads the roll's
/// fragment as done is **Unknown** (its `IfFragmentDone` test `FUN_142a63d40` ran 3 times in a
/// whole traced session).
const ROLL_ACTIONS: [&str; 2] = ["Dodge", "Dodge_Stunlock"];

/// The fragment whose sequences and slayer state the client plays for fragment `fragment`
/// ([`PLAYED_FRAGMENTS`]): `fragment` itself for every other.
fn played_fragment(fragment: &str) -> &str {
    PLAYED_FRAGMENTS
        .iter()
        .find(|(own, _)| own.eq_ignore_ascii_case(fragment))
        .map_or(fragment, |(_, played)| played)
}

/// The fragments whose sequences the client plays for a landing action's fragment when the
/// landing starts from the jump ([`JumpHold::Jump`]). Observed (retail own key ledgers,
/// 2026-12-14, 1,183 ledgers): after `JumpV2` (state 13) the sprint landing played
/// `Land_SprintV2` in 3,903 starts and `Land_Sprint` in none; after `Fall` (state 12) it
/// played `Land_Sprint` in 957 starts and `Land_SprintV2` in none. The fall actions
/// (`playeractions_fall.actionlist`) name only `Land_Sprint`. Inferred: the client's code plays
/// `Land_SprintV2` sequences for it after the jump, as it plays `JumpV2` for `Jump`
/// ([`PLAYED_FRAGMENTS`]). Live 2026-12-14 (PC, keys and mouse, build `9e5a3234`): each running
/// jump on flat ground was taken back at its landing, where the server sent `Land_Sprint`.
///
/// The landing plays on the landed fragment's row (length, markers, transitions, motion) when
/// its list has one ([`CageRunner::start_fragment`]; the content tool's `in_place_fragments`
/// mines it). Observed (the same ledgers): retail held `Land_SprintV2` 4 records in 3,737 of
/// 4,064 landings. Live 2026-12-14 (PC, build `3d4c06f5`): on the `Land_Sprint` row
/// (`CanTransition` at 100 ms) the server held it 3 records and each running jump was still
/// taken back at its landing; the `Land_SprintV2` row has `CanTransition` at 133 ms.
pub const JUMP_LANDED_FRAGMENTS: [(&str, &str); 1] = [("Land_Sprint", "Land_SprintV2")];

/// The fragments whose sequences the client plays for a landing action's fragment when the
/// landing starts from a strafe jump ([`JumpHold::Jump`] of a jump with
/// [`Running::strafe_jump`]); they come before [`JUMP_LANDED_FRAGMENTS`]. Observed (retail own
/// states, 990 ledgers of `capture-index.tsv` from 2 to 120 MB, 36 with a strafe jump): after
/// `Jump_Strafe` (state 13) the landing played `Land_Strafe` in 73 starts and `Land_SprintV2`
/// in none; the rest were `Land_Sprint_Diagonal` (3, its own action) and the plain landing
/// after 25 to 27 records in the air (3, a fall). `Land_Strafe` held 3 or 4 records. Observed
/// (own captures `Local2Retail-movement-01`, 2026-12-17, the same moves on both servers): the
/// retail server sent `Land_Strafe` after 13 of 13 aimed jumps (bow 7, musket 6); ours sent
/// `Land_SprintV2` after 7 of 8, and the patched client was taken over at each of them.
pub const STRAFE_JUMP_LANDED_FRAGMENTS: [(&str, &str); 1] = [("Land_Sprint", "Land_Strafe")];

/// The landing tables of an action that started from the jump `from`: the strafe jump's
/// ([`STRAFE_JUMP_LANDED_FRAGMENTS`]) before the jump's ([`JUMP_LANDED_FRAGMENTS`]).
fn jump_landings(from: FromJump) -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    STRAFE_JUMP_LANDED_FRAGMENTS
        .iter()
        .filter(move |_| from == FromJump::StrafeJump)
        .chain(
            JUMP_LANDED_FRAGMENTS
                .iter()
                .filter(move |_| from != FromJump::None),
        )
}

/// The fragment whose sequences the client plays for fragment `fragment` of an action that
/// started from the jump `from` ([`jump_landings`]), else its [`played_fragment`].
fn landed_fragment(fragment: &str, from: FromJump) -> &str {
    jump_landings(from)
        .find(|(own, _)| own.eq_ignore_ascii_case(fragment))
        .map_or_else(|| played_fragment(fragment), |(_, landed)| landed)
}

/// The fragment the client plays for the jump ([`PLAYED_FRAGMENTS`]).
const JUMP_V2_FRAGMENT: &str = "JumpV2";
/// The fragment whose sequences the client plays for a jump that starts while an aim action
/// runs. Observed (the patched client traces, the client's own jump starts): with the upper layer in an aim (state 35) in the record before, the client played
/// `Jump_Strafe` (`Jump_Strafe_2H_Ranged_ForwardNav` 2026, `Jump_Strafe_Bow_ForwardNav` 754) in
/// 10 of 10, and with no upper action `JumpV2` in 87 of 87; live 2026-12-17 records 2587 and
/// 3630: ours sent `JumpV2` and the client was taken over at each aimed jump.
/// A reload after an aimed shot keeps `AimDownSights` with no aim action running: observed
/// (retail own states, 990 ledgers of `capture-index.tsv` and own capture
/// `Local2Retail-movement-01`): a bow or musket jump with the upper layer in the reload (state
/// 38) played `Jump_Strafe` in 6 of 6, one with the hip aim (`HipAim`, no `AimDownSights`)
/// `JumpV2` in 2 of 2; ours sent `JumpV2` at 2 reload jumps (records 2017 and 2074 of the
/// capture) and the client, which had started its strafe jump, was taken over. Both use the same
/// clips (`v2_*_jump_walk_f`), so the jump's markers stay `JumpV2`'s ([`JUMP_V2_GATES`]).
const STRAFE_JUMP_FRAGMENT: &str = "Jump_Strafe";

/// The fragment whose sequences the client plays for `fragment` (already the played one): the
/// strafe jump for an aimed jump ([`STRAFE_JUMP_FRAGMENT`]), else `fragment`.
fn jumped_fragment(fragment: &str, strafe_jump: bool) -> &str {
    if strafe_jump && fragment.eq_ignore_ascii_case(JUMP_V2_FRAGMENT) {
        STRAFE_JUMP_FRAGMENT
    } else {
        fragment
    }
}

const GRID_ALIAS_ATTRIBUTE: &str = "GridAlias";
const STATUS_ATTRIBUTE: &str = "Status";
const ACTIVE_TIME_ATTRIBUTE: &str = "ActiveTime";
const ACTIVE_TIME_COMPARISON_ATTRIBUTE: &str = "ActiveTimeComparisonType";
/// The settings mask of a client whose player changed no option (Observed: the most common mask of
/// message 2515 in 440 retail captures, 35 of 55 players; findings `2026-12-03-player-settings.md`
/// of the research repository).
pub const UNCHANGED_CLIENT_SETTINGS: u32 = 0x97c9;
/// `IfPlayerSetting PlayerSettingName PlayerSettingNameForGamepad`: the bit of the setting; the
/// game pad name's while the record's game pad flag is on.
const PLAYER_SETTING_TEST: &str = "IfPlayerSetting";
const SETTING_NAME_ATTRIBUTE: &str = "PlayerSettingName";
const GAMEPAD_SETTING_ATTRIBUTE: &str = "PlayerSettingNameForGamepad";
/// The game pad's strafe camera setting (`g_PlayerSetting_StrafeCamera_Alternate`, bit 17 of
/// message 2515, off in an unchanged client; findings `2026-12-03-player-settings.md`).
pub const GAMEPAD_STRAFE_SETTING: &str = "LockedStrafeMovement_Alternate";
/// The engine tests of a record flag, and the flag's bit (Observed: the test functions
/// `FUN_142c304c0`, `FUN_142c46f00`, `FUN_142c30790`, `FUN_142bf58d0`, `FUN_142bf58a0`,
/// `FUN_142bfc500`, `FUN_142c24850`, `FUN_142c247d0`, `FUN_142c686a0` and `FUN_142c18030` read
/// bit N of the record's flags word; findings `2026-12-03-player-settings.md`).
const RECORD_FLAG_TESTS: [(&str, u32); 10] = [
    ("IfIsGathering", 1),
    ("IfShouldCraft", 2),
    ("IfIsRequestingLoreItem", 3),
    ("IfCameraLockActive", CAMERA_LOCK_FLAG_BIT),
    ("IfCameraFreeLookActive", 9),
    ("IfCameraStickyLockActive", 10),
    ("IfInCutscene", 13),
    ("IfHomingOverrideTargetSet", 19),
    ("IsSummoningMount", 21),
    ("IfGamepad", GAMEPAD_FLAG_BIT),
];
/// The record flag of a camera lock (`IfCameraLockActive`, `FUN_142bf58d0`).
const CAMERA_LOCK_FLAG_BIT: u32 = 8;
/// The record flags of the compiled target lock test ([`Condition::TargetLock`], Observed: the
/// character method `FUN_1448969f0`): a camera lock with this flag on ...
const LOCK_TARGET_FLAG_BIT: u32 = 35;
/// ... and this one off.
const LOCK_COMPONENT_FLAG_BIT: u32 = 34;
/// The record flags the compiled target lock needs on: the camera lock and the lock target flag
/// (Observed: `FUN_1448969f0` tests `(flags & 0x800000100) == 0x800000100`).
pub const TARGET_LOCK_FLAGS: u64 = (1 << CAMERA_LOCK_FLAG_BIT) | (1 << LOCK_TARGET_FLAG_BIT);
/// The record flag the compiled target lock needs off (Observed: `FUN_1448969f0` gives false
/// while `flags & 0x400000000` is set).
pub const LOCK_COMPONENT_FLAG: u64 = 1 << LOCK_COMPONENT_FLAG_BIT;

/// The input record flags `record_flags` hold the compiled target lock
/// ([`Condition::TargetLock`], the character method `FUN_1448969f0`). The runner's tests read it
/// ([`CageWorld::target_lock`]), and the server's spread shot answer picks its target-lock spread
/// by it: one rule for both.
#[must_use]
pub const fn record_target_lock(record_flags: u64) -> bool {
    (record_flags & TARGET_LOCK_FLAGS) == TARGET_LOCK_FLAGS
        && (record_flags & LOCK_COMPONENT_FLAG) == 0
}

/// `CanInteract` (`FUN_142bdeb00`, Observed): the can-interact flag at `+0xb0` of the
/// character's interactor component (`InteractorComponent`: its constructor `FUN_14490ceb0` sets
/// it, its method 0x108 `FUN_144917c90` writes it). Only the `DisableInteractor` and
/// `DisableInteractions` activities call that method ([`StateCase::Interactor`]); the flag is set
/// until an activity's `Disable`.
const CAN_INTERACT_TEST: &str = "CanInteract";
/// `IsEmoteEnabled` (`FUN_142c5c4e0`, Observed): false with no input record; else true when the
/// character's emote controller answers the record's emote id (`+0x474`) and its block flag
/// (`+0xde`, set by `BlockEmotes`) is off. The runner answers it from the record's request
/// ([`CageWorld::emote`]: an emote the player may play), with no `BlockEmotes` on and not for a
/// request whose emote already ended. Inferred: the client's controller drops its emote as the
/// emote ends (exit `FUN_142b491c0` calls `FUN_143042040`, which sets the current emote at
/// `+0xd8` to 0) and the record builder reads the id from it, so the client's next record names
/// no emote; the client's records reach the server later, so without that guard the runner would
/// start the ended emote again from the records still in flight. Observed (retail capture
/// `Emotes`): the first record after a one-shot's end carried no emote id (`Emote_Wings` from
/// record 42125; the own layer went to `Idle` 16 ms before record 42267, which had none).
const EMOTE_ENABLED_TEST: &str = "IsEmoteEnabled";
/// The item tests of a slot, and the attribute that names the slot: `IfHasWeaponPrerequisites
/// WeaponSlot` (`FUN_142c1e080`: a byte of the item in the slot) and `IfItemInSlotEquippable
/// SlotToCheckAlias` (`FUN_142c35dd0`: the item in the slot and `FUN_145c68500`); both false
/// with no item. Inferred: the server equips only an item that the player meets the
/// prerequisites of and may equip, so an item in the slot passes both. The engine says whether
/// the slot holds an item ([`CageWorld::slot_holds_item`]). VM bot run 2026-12-08 (`moves-6`):
/// the bot's engine answered no, and its runner started no melee attack.
const SLOT_ITEM_TESTS: [(&str, &str); 2] = [
    ("IfHasWeaponPrerequisites", "WeaponSlot"),
    ("IfItemInSlotEquippable", "SlotToCheckAlias"),
];
/// `IfItemSheathed SlotToCheckAlias`: the item in the slot is sheathed.
const SHEATHED_TEST: &str = "IfItemSheathed";
const SLOT_ALIAS_ATTRIBUTE: &str = "SlotToCheckAlias";
/// The main hand options after and before the active one ([`resolve_slot`]).
const NEXT_MAIN_HAND_SLOT: &str = "NEXT_MAIN_HAND_WEAPON";
const PREV_MAIN_HAND_SLOT: &str = "PREV_MAIN_HAND_WEAPON";
/// The input records of input history kept for the input requirements' back ticks.
const INPUT_HISTORY_RECORDS: usize = 64;
/// The attack key's virtual input, its held input and the held block ([`list_inputs`]).
const ATTACK_VIRTUAL_INPUT: &str = "attack_primary_virtual";
const ATTACK_HOLD_INPUT: &str = "attack_primary_hold";
const BLOCK_HOLD_INPUT: &str = "block_depressed";

/// The mark of an ability step in [`CageRunner::running`].
pub const STEP_MARK: &str = "*";
/// How long before a transition clip starts the runner takes the client's proposal of the
/// step it leads to, ms: two input records at 30 Hz (our choice; the client's walk and the
/// server's part by one or two frames: [`CageRunner::follow_proposal`]).
const PROPOSAL_LEAD_MS: u64 = 67;
/// Microseconds in one millisecond.
const US_PER_MS: u64 = 1_000;
/// Microseconds in half a millisecond: the runner's whole milliseconds are the nearest ones
/// ([`clock_ms`]).
const US_PER_HALF_MS: u64 = US_PER_MS / 2;
/// Microseconds in one second.
const US_PER_S: f32 = 1_000_000.0;
/// Microseconds in a millisecond, for a time in milliseconds with its fraction.
const US_PER_MS_F32: f32 = 1_000.0;
/// The smallest stick tilt that takes the place of the move keys in a facing entry
/// (`DAT_147f41070`, Observed).
const STICK_DEADZONE: f32 = 1e-7;
/// `UseMountTurnRate` 1: the entry turns at its mount's rate (`FUN_142b27320` reads the mount's
/// rates from 1 on, Observed).
const MOUNT_TURN_RATE_ON: i32 = 1;
/// `UseMountTurnRate` 2: as 1, and with `IsBackwardsMountMovement` the target is the input way
/// turned round (`FUN_142b277d0`, Observed).
const MOUNT_TURN_RATE_REVERSIBLE: i32 = 2;
/// The direction tag of a back roll (the dodge's `NavDirection` group).
const BACK_NAV_TAG: &str = "BackNav";
/// The fragment of a side sprint's turn the other way (`playeractions_sprint.actionlist`).
const SPRINT_180_TURN_FRAGMENT: &str = "Sprint_LeftToRight_180";
/// The side sprint's turns the other way (`playeractions_sprint.actionlist`).
pub const SIDE_SPRINT_180_ACTIONS: [&str; 2] = ["Sprint_RightToLeft_180", "Sprint_LeftToRight_180"];
/// The stop of a walk, a run or a sprint (`playeractions_nav.actionlist`).
const NAV_STOP_FRAGMENT: &str = "Nav_Stop";
/// How fast a `Nav_Stop` that holds the move keys brakes the body, m/s²: our rule, the client's
/// ground deceleration (the `Deceleration` source of the move step `FUN_142a29f70`, 20 m/s²,
/// Observed in its constants), not its key entry's `Decel` (40, and 12 with a melee weapon,
/// staff or gauntlet). Retail run `rapid-movement-and-weapons` (2026-12-16): the stop records
/// after a new move key braked at 18 to 20 m/s² with every weapon (Inferred: the client takes
/// the ground deceleration for a key entry with no speed in the stop; the code that picks it
/// is Unknown).
const NAV_STOP_HOLD_BRAKE_MPS2: f32 = crate::character::DECELERATION_MPS2;
/// The tag of the `Nav_Stop` rows that stop a sprint.
const SPRINT_TAG: &str = "Sprint";
/// The fragment of the bow's hip shot (`playeractions_archery.actionlist` `Bow_Shoot_HipFire`).
/// Observed (retail client traces 2026-12-16 d and 2026-12-17 a, 618 records of
/// `Strafe_Bow_HipAim` under the hip shot): the body moved at 2.24 m/s (median, 90th
/// percentile 2.71), the `Nav` row `Bow_Hipfire_Movespeed`; ours kept the sprint's 5.5 m/s,
/// so its walk tag stayed `Sprint` and the stop was `Nav_Stop_Bow_Stand_Sprint` where the
/// client played `Nav_Stop_Bow_Stand_Run` (live 2026-12-17, records 3298 to 3311: the client
/// dropped the hip shot every other record, the double fire the owner saw).
const BOW_HIP_FIRE_FRAGMENT: &str = "Bow_Shoot_HipFire";
/// The marker of a `Nav_Stop` row in which the move actions do not start.
const PREVENT_NAV_MARKER: &str = "PreventNav";
/// The move keys of the lists (the `Keys` of their `AnalogInput` tests).
const MOVE_KEY_INPUTS: [&str; 4] = ["ForwardNav", "moveback", "moveleft", "moveright"];

/// A move key ([`MOVE_KEY_INPUTS`]) or the stick is held in this record.
fn holds_a_move(state: &RunnerState, frame: &CageFrame<'_>) -> bool {
    frame.stick.is_some()
        || MOVE_KEY_INPUTS
            .iter()
            .any(|key| state.input_in(0, key, false))
}
/// The fragments whose clip root turns the body on foot ([`ClipTurn`]): the sprint's turn the
/// other way from the stick or the keys (`Sprint_180_Turn`, `RotationMultiplier` 1, no facing
/// entry, `InheritVelocity` up to 6 m/s). Observed (VM 2026-12-13, a pad player's records 2447
/// to 2484): ours steered that turn by the stick, and the client was pulled back through it.
/// The other entries with a `RotationMultiplier` (the side sprint 180s, which
/// [`crate::character::Sprint180Root`] slides, the inventory's and a social action's) do not
/// turn the body until each one is checked.
pub const TURNING_CLIP_FRAGMENTS: [&str; 1] = ["Sprint_180_Turn"];
/// Milliseconds in one second.
const MS_PER_S: f64 = 1_000.0;
/// The most passes of the queue resolve in one record (Observed: the controller update's loop
/// around `FUN_146dcff10` stops after 5 passes).
const RESOLVE_PASSES: usize = 5;
/// The most walks of the action lists in one record: a walk that started an action is followed
/// by one more, with the record's inputs and no time ([`CageRunner::step`]). Observed (shared
/// retail captures, 245 keyboard crouch toggles that got an answer): the state with the posture
/// transition's sequence is numbered with the toggle record itself 210 times, with the record
/// after it once. `IdlePoseTransition_StandToCrouch` comes before `ToggleCrouch` in the walk's
/// vector order (findings, section 6.2 step 3) and starts only on the `Crouch_Desired` that
/// `ToggleCrouch` sets as it starts, so one walk starts it a record late. Inferred: a second
/// walk in the record; the client code that walks again is Unknown. A walk whose activities
/// changed a tag is followed by one more too. Observed (shared retail captures, 2026-12-09): a
/// hip shot's `EnableAiming` marker sets `HipAim`, and the aim layer that waits on it started
/// in the marker's record: the blunderbuss marker at 0 ms gave the aim at the shot record 901
/// of 901, the musket marker at 67 ms two records after the shot 27 of 27; ours read the tag
/// a record later.
const RECORD_WALKS: usize = 2;
/// The records a layer fragment with no row for its tags is shown before its action ends
/// ([`CageRunner::rowless_fragment_ended`]).
const ROWLESS_FRAGMENT_RECORDS: u64 = 2;

/// The CAGE inputs of the ability keys' presses, by key (Observed: the client's input actions
/// 402, 115 and 139, `player-abilities.json` `inputs`).
const ABILITY_PRESS_INPUTS: [&str; 3] = ["ability1", "ability2", "ability3"];
/// The CAGE inputs of the ability keys' holds, by key (input actions 39, 332 and 207). Observed
/// in the live replays of 2026-12-04 and 2026-12-06: the record of a press holds only the press
/// input, each record after it while the key stays down the hold input, and the let-go record
/// `abilityN_release`.
const ABILITY_HOLD_INPUTS: [&str; 3] = ["ability1_hold", "ability2_hold", "ability3_hold"];
/// The markers whose clips steer a hit's root motion along the camera yaw.
const STEER_MARKERS: [&str; 3] = [
    "ApplyCameraRelativeRotation",
    "ApplyRotation",
    "ApplyRotationFast",
];

/// One action of the grid: its list in the cage table (`PlayerCage::lists`) and its place in the
/// list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ActionRef {
    /// The list's place in the cage table.
    pub list: usize,
    /// The action's place in its list.
    pub action: usize,
}

/// The client's active ability move (`IfActiveAbilityMoveName`): the newest press of an ability
/// key whose slot holds an ability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ActiveMove {
    /// The key: 0, 1 or 2.
    key: usize,
    /// CRC-32 of the lowercase id of the ability in the key's slot.
    ability: u32,
    /// The record of the press ([`RunnerState::records`]).
    record: u64,
    /// The records its key was down from the press on, the press's own included; 0 once the key
    /// was let go.
    held: u32,
    /// An action cleared it (`ClearActiveAbilityMoveInput`): it names its ability to no test.
    cleared: bool,
}

/// What a running action asks of the player's ability state (cooldowns, mana, heart rune charge,
/// spells and hits), in record order ([`RunnerState::take_ability_effects`]).
#[derive(Debug, Clone, PartialEq)]
pub enum AbilityEffect {
    /// The action started (installed; a reinstall in place is no start).
    Started {
        /// The action.
        action: ActionRef,
        /// The ability step whose transition clip in its own list asked for it.
        from: Option<ActionRef>,
    },
    /// The action stopped.
    Stopped(ActionRef),
    /// The action went on with another fragment (a transition clip or a reaction).
    Fragment(ActionRef),
    /// The action casts `spell` as `kind`: an action cast whose condition came to hold (as an
    /// activity comes on: Inferred from the activity rule, [`CageRunner`] step 4), or a cast clip
    /// of its fragment (`from_clip`) whose start passed and whose condition holds.
    Cast {
        /// The action.
        action: ActionRef,
        /// The spell.
        spell: Box<SpellRow>,
        /// How it aims.
        kind: CastKind,
        /// A cast clip of the fragment cast it.
        from_clip: bool,
    },
    /// A mana clip of the action's fragment started: its cost is paid.
    ManaPay {
        /// The action.
        action: ActionRef,
        /// The cost.
        cost: f32,
    },
    /// The action takes `amount` points of the heart rune charge (`ConsumeCharge`).
    ChargeTake {
        /// The action.
        action: ActionRef,
        /// The points (0 to 100).
        amount: u32,
    },
    /// The action starts the cooldown of `ability` (`SetCooldownTimer`): a cooldown activity
    /// came on or went off ([`AbilityUse::cooldowns`]), or a fragment started to play that
    /// starts it as it starts ([`AbilityUse::fragment_cooldowns`]).
    Cooldown {
        /// The action.
        action: ActionRef,
        /// The ability whose cooldown starts.
        ability: String,
        /// How long it runs.
        length: CooldownLength,
    },
    /// A fragment with a hit started to play in an ability step ([`Running::is_step`]).
    Strike {
        /// The action.
        action: ActionRef,
        /// The hit, its held parts kept and its case picked in the record it started.
        hit: Box<BasicAttack>,
        /// How long (ms since the fragment started) its root motion steers along the camera.
        steer_until_ms: f32,
        /// The fragment's own time in the record it started, ms: its record's frame
        /// ([`RunnerState::record_start_us`]). The hit's windows count from the fragment's start,
        /// this long before the record's time ([`hit_start_ms`]).
        fragment_elapsed_ms: u64,
    },
    /// A fragment with a shot (a projectile or a hit scan) started to play in an action that is
    /// no ability step: a basic attack's shot, one per fragment start (a hip fire again is a new
    /// start of its fragment).
    Shot {
        /// The action.
        action: ActionRef,
        /// The shot, its held parts kept and its case picked in the record it started.
        hit: Box<BasicAttack>,
        /// The fragment's own time in the record it started, ms ([`AbilityEffect::Strike`]).
        fragment_elapsed_ms: u64,
    },
    /// A fragment with a melee hit started to play in an action that is no ability step: a basic
    /// attack's swing, one per fragment start. A melee stance's attack keys swing by the
    /// stance's own attack table; a magic weapon has no melee row there, and its swings are
    /// these: the void gauntlet's blade plays `VoidGauntlet_Blade_Attack_Light_C1` to `_C3` and
    /// `VoidGauntlet_Blade_Attack_Heavy` (`playeractions_ability_voidgauntlet.actionlist`, build
    /// 25810808: plain actions of no ability, hits `VoidGauntlet_Blade_Light` and `_Heavy`).
    Swing {
        /// The action.
        action: ActionRef,
        /// The swing, its held parts kept and its case picked in the record it started.
        hit: Box<BasicAttack>,
        /// The fragment's own time in the record it started, ms ([`AbilityEffect::Strike`]).
        fragment_elapsed_ms: u64,
    },
}

/// The time a hit of a fragment counts its windows from: the time of the record its fragment
/// started in (`record_ms`) less the fragment's own time in that record
/// (`fragment_elapsed_ms`, [`RunnerState::record_start_us`]). Observed (retail own rifle ledgers,
/// findings 6.12 of `2026-12-03-cage-engine.md`): the musket's windows pass in the record whose
/// frame ends their time after the start of the start record's frame. Wind Chill's aim
/// (`playeractions_ability_icemagic.actionlist`, build 25810808) holds its last damage window
/// `Atk11` at `[2000, 2000]` ms and moves on to its outro at 2000 ms: a hit clock one frame behind
/// the fragment's opens `Atk11` after the outro cut it.
#[must_use]
pub const fn hit_start_ms(record_ms: u64, fragment_elapsed_ms: u64) -> u64 {
    record_ms.saturating_sub(fragment_elapsed_ms)
}

/// The frame's tags ([`CageFrame::tags`]) that the actions' `SetMannequinTagFromSource` unset
/// while the frame gives the same tags: the tag state leaves them out until an action sets them
/// again or the frame's tags change (the server's gear moved the hand). Observed in
/// `playeractions_sheathe.actionlist`: `Sheathe_MainHand_1_UB` unsets the paper doll tags of
/// `MAIN_HAND_OPTION_1` and sets `Unarmed` as it starts, and puts the weapon away at its
/// `sheathe_weapon` marker; every other main-hand unset of the player lists comes with a
/// `SheatheWeapon` of `ACTIVE_MAIN_HAND_WEAPON` as it starts. Retail: 87 of 89 sheathe key
/// presses with the weapon drawn changed the first slot in the press record (two at rest:
/// 2026-06-14 00:12:17.510 UTC, record 2756, idle `31/4042` to `31/1081`; 2026-07-08
/// 17:22:47.530 UTC, record 954, run `26/2035` to `26/3050`).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct FrameTagsOut {
    /// The frame's tags the taken-out tags are of.
    of: Vec<String>,
    /// The tags of `of` the actions took out.
    tags: Vec<String>,
}

impl FrameTagsOut {
    /// Follows the frame's tags `frame`: a change of them brings every tag back.
    fn follow(&mut self, frame: &[String]) {
        if self.of != frame {
            self.of = frame.to_vec();
            self.tags.clear();
        }
    }

    /// An action makes the change `change` of the tag `tag`, with the frame's tags `frame`.
    fn change(&mut self, frame: &[String], tag: &str, change: TagChange) {
        self.follow(frame);
        match change {
            TagChange::Unset => {
                if frame.iter().any(|held| held.eq_ignore_ascii_case(tag))
                    && !self.tags.iter().any(|out| out.eq_ignore_ascii_case(tag))
                {
                    self.tags.push(tag.to_owned());
                }
            }
            TagChange::Set => self.tags.retain(|out| !out.eq_ignore_ascii_case(tag)),
            TagChange::Keep => {}
        }
    }

    /// The tag `tag` of the frame's tags `frame` is taken out.
    fn holds(&self, frame: &[String], tag: &str) -> bool {
        self.of == frame && self.tags.iter().any(|out| out.eq_ignore_ascii_case(tag))
    }
}

/// Tag case delays shorter than this take effect in the record the case comes on, ms
/// ([`tag_delay_ms`]).
const TAG_DELAY_AT_ONCE_BELOW_MS: u32 = 100;

/// How long after it comes on a tag case with the `DelayTimer` `delay_ms` makes its start
/// change, ms. Observed (retail own records 2026-12-16 b and d): `Bow_ReadyWeapon` sets `Aim`
/// 70 ms after its install in the lists, yet the aim layer played the bow aim sequences that
/// need `Aim` (`Aim_Bow_Aim` 420, `Aim_Bow_Aim_Idle` 421) from the install record in 17 of 17
/// starts, and the body the aim strafe (`Strafe_Bow_Aim` 1245) from that record or the next;
/// the server's late `Aim` played the plain `Aim` (386) and `Strafe_Bow` (2746) for 3 records
/// and made take-overs (live 2026-12-17 18:35:45, records 3545 to 3547). It is the only tag case
/// of the lists under 200 ms; the longer ones wait (`ChargeTimer`, `Sprint`). Unknown: why the
/// client applies it at once.
fn tag_delay_ms(delay_ms: u32) -> u64 {
    if delay_ms < TAG_DELAY_AT_ONCE_BELOW_MS {
        0
    } else {
        u64::from(delay_ms)
    }
}

/// An activity that is on: the case it took and when its start change is due.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct On<C> {
    /// The case it took as it came on (`None`: no case, no change).
    case: Option<C>,
    /// The start of the record it came on in, runner clock microseconds
    /// ([`RunnerState::record_start_us`]): its delay counts from there.
    on_us: u64,
    /// How long after it came on its start change is due, ms (a tag case's `DelayTimer`).
    delay_ms: u64,
    /// Its start change is made.
    started: bool,
}

impl<C: Clone> On<C> {
    /// The activities of one kind of a running action after the record that started at runner
    /// clock `record_start_us`: each is on while `holds` says so, with the case `pick` gives as
    /// it comes on and its start change due `delay_ms` of that case after the record's start.
    /// The client counts a `DelayTimer` down by the frame times of the records from the one it
    /// came on in, as it counts a fragment's time ([`span_ms`]). Observed (patched client trace,
    /// live 2026-12-18 02:29:55 UTC, records 2414 to 2420): the musket's
    /// `Musket_StickyBomb_Throw_FullBody` unsets `SmokeAim` 200 ms after it comes on; the client
    /// changed it in record 2419, 5 records after the press record, where the server's delay
    /// from the press record's end changed it in 2420, took the client over in 2419 and ended
    /// its throw.
    fn next<A>(
        activities: &[A],
        before: &[Option<Self>],
        record_start_us: u64,
        holds: impl Fn(&A) -> bool,
        pick: impl Fn(&A) -> Option<C>,
        delay_ms: impl Fn(&C) -> u64,
    ) -> Vec<Option<Self>> {
        activities
            .iter()
            .zip(before)
            .map(|(activity, on)| match (on, holds(activity)) {
                (Some(on), true) => Some(on.clone()),
                (None, true) => {
                    let case = pick(activity);
                    Some(Self {
                        on_us: record_start_us,
                        delay_ms: case.as_ref().map_or(0, &delay_ms),
                        case,
                        started: false,
                    })
                }
                (_, false) => None,
            })
            .collect()
    }

    /// The changes from `before` to `now` at runner clock `clock_us`: each case that goes off
    /// (`false`) and each whose start change comes due (`true`, marked made in `now`).
    fn changes(before: &[Option<Self>], now: &mut [Option<Self>], clock_us: u64) -> Vec<(C, bool)> {
        let mut changes = Vec::new();
        for (was, now) in before.iter().zip(now.iter_mut()) {
            match (was, now) {
                (Some(was), None) => changes.extend(was.case.clone().map(|case| (case, false))),
                (_, Some(now)) if !now.started && span_ms(now.on_us, clock_us) >= now.delay_ms => {
                    now.started = true;
                    changes.extend(now.case.clone().map(|case| (case, true)));
                }
                _ => {}
            }
        }
        changes
    }
}

/// What one activities pass gives a running action's ability parts
/// ([`CageRunner::ability_clips`]).
struct Clips {
    /// Each cast's condition holds now.
    casts_on: Vec<bool>,
    /// How far into its fragment the clips ran, ms.
    clips_ms: u64,
    /// It took its heart rune charge.
    charge_taken: bool,
    /// The cooldowns its fragment started as it started to play
    /// ([`AbilityUse::cooldowns_of_fragment`]).
    cooldowns: Vec<String>,
    /// Its ability effects, in order.
    effects: Vec<AbilityEffect>,
}

/// An action that runs.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Running {
    /// Its place in [`CageRunner::order`].
    entry: usize,
    /// The runner clock it was installed at, microseconds (`IfActionStatus Installed
    /// ActiveTime`, [`span_ms`]). A reinstall in place keeps it (Inferred: the action stays
    /// installed).
    installed_us: u64,
    /// The fragment it plays now.
    fragment: String,
    /// The fragment whose slayer state it plays in: its fragment, or the one a tag source's
    /// fragment plays in place of ([`CageRunner::start_fragment`],
    /// [`CageRunner::change_to_fragment_case`]).
    state_fragment: String,
    /// The layer and state a fragment case keeps: the state the action played in before the
    /// case, when retail also played the case's fragment there; the state of the action whose
    /// transition clip started it, when retail never started its fragment
    /// ([`CageRunner::install`]); `None` when its state is [`Running::state_fragment`]'s
    /// ([`CageRunner::slayer_state`]).
    case_state: Option<(u8, u8)>,
    /// The runner clock its fragment started at, microseconds: the start of the frame of the
    /// record that started it, so the fragment's time counts that record's frame
    /// ([`RunnerState::record_start_us`], [`Running::fragment_elapsed_ms`]).
    fragment_us: u64,
    /// The runner clock its layer state started at, microseconds: the start the client gets
    /// ([`LayerPlay::started_ms`]). The record of its install, or of a fragment switch that
    /// changes its layer state: a switch in the same state keeps the start
    /// ([`CageRunner::switch_fragment`]); an action a transition clip asked for plays its
    /// fragment from the clip's record and starts its state in the record after
    /// ([`TransitionAsk`]).
    layer_start_us: u64,
    /// How its fragment's end is read: a hit reaction's (`SetReactionFragment`) reaches it,
    /// every other passes it ([`FragmentEnd`]).
    #[serde(with = "fragment_end_form")]
    fragment_end: FragmentEnd,
    /// The fragment row it played in the record before, by its place in its list's fragments;
    /// `None` in the record of its install or of a fragment switch ([`CageRunner::row_index`]).
    row: Option<usize>,
    /// The sequence it played in the record before; `None` as for [`Running::row`]
    /// ([`CageRunner::layers`]).
    sequence: Option<u32>,
    /// The jump the full-body layer showed as it started ([`JumpHold::Jump`]): a landing plays
    /// that jump's landing sequences ([`landed_fragment`]).
    #[serde(default)]
    from_jump: FromJump,
    /// It is a jump that started while an aim action ran: the client plays its strafe jump
    /// ([`STRAFE_JUMP_FRAGMENT`]).
    #[serde(default)]
    strafe_jump: bool,
    /// The tag changes that the exits of the actions its install stopped made after its enter
    /// ([`CageRunner::exits_after_enter`]): its row and sequence read the tag state before them
    /// while the fragment of its install plays ([`CageRunner::row_tags`]).
    #[serde(default)]
    late_exit: Option<InterruptedExit>,
    /// The scopes it holds.
    scopes: Vec<String>,
    /// Each of its tag activities: off, or on.
    tags_on: Vec<Option<On<TagCase>>>,
    /// Each of its state activities: off, or on.
    states_on: Vec<Option<On<StateCase>>>,
    /// Each of its tag group clears: on.
    clears_on: Vec<bool>,
    /// It is a step of an ability: it uses one as it starts ([`AbilityUse::uses_ability`]: a
    /// move, a mana cost, a cooldown, or a perform of an ability the character holds), or a
    /// transition clip of an ability step in its own list asked for it. Only a step's fragments
    /// strike their hits ([`AbilityEffect::Strike`]); the other hits are the basic attacks':
    /// their shots go out as [`AbilityEffect::Shot`], their melee hits as
    /// [`AbilityEffect::Swing`].
    ability_step: bool,
    /// Its fragment starts a cooldown as it starts to play
    /// ([`AbilityUse::cooldowns_of_fragment`]): while it plays it is a step of that ability, as
    /// an [`Running::ability_step`] is for the whole action.
    fragment_step: bool,
    /// Each of its casts: its condition held in the activities before (a cast fires as its
    /// condition comes to hold).
    casts_on: Vec<bool>,
    /// Each of its cooldown activities ([`AbilityUse::cooldowns`]): on.
    #[serde(default)]
    cooldowns_on: Vec<bool>,
    /// How far into its fragment its clips ran, ms; `None` before the first activities of the
    /// fragment.
    clips_ms: Option<u64>,
    /// It took its heart rune charge.
    charge_taken: bool,
    /// The transitions of its fragment, by index, whose input and condition held while their
    /// buffered clip played: each is taken once its instant clip starts.
    buffered: Vec<usize>,
    /// The step of its fragment that waits for its buffered clip's exit
    /// ([`BUFFERED_EXIT_RECORDS`]).
    buffered_exit: Option<BufferedExit>,
}

/// A step that waits for its buffered clip's exit ([`BUFFERED_EXIT_RECORDS`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct BufferedExit {
    /// The transition, by its index in the fragment row.
    transition: usize,
    /// The records left before it starts, this one counted.
    records_left: u8,
}

/// The carried form of a [`FragmentEnd`] (a handoff carries the runner state): whether the
/// time reaches the end ([`FragmentEnd::Reached`]) or passes it ([`FragmentEnd::Passed`]), or
/// the stun it reaches ([`FragmentEnd::Stunned`]).
mod fragment_end_form {
    use nw_content::player_abilities::FragmentEnd;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    enum Carried {
        /// [`FragmentEnd::Reached`] (true) or [`FragmentEnd::Passed`].
        Reached(bool),
        /// [`FragmentEnd::Stunned`]: the stun, ms.
        Stunned(u64),
    }

    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "the signature `serde(with)` asks for"
    )]
    pub(super) fn serialize<S: Serializer>(end: &FragmentEnd, to: S) -> Result<S::Ok, S::Error> {
        match *end {
            FragmentEnd::Stunned(stun_ms) => Carried::Stunned(stun_ms),
            FragmentEnd::Reached => Carried::Reached(true),
            FragmentEnd::Passed => Carried::Reached(false),
        }
        .serialize(to)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<FragmentEnd, D::Error> {
        Ok(match Carried::deserialize(from)? {
            Carried::Stunned(stun_ms) => FragmentEnd::Stunned(stun_ms),
            Carried::Reached(true) => FragmentEnd::Reached,
            Carried::Reached(false) => FragmentEnd::Passed,
        })
    }
}

/// The key motion of an entry that gives the keys a speed ([`AbilityKeys`]); `None` for an
/// entry with no speed above 0.
fn moving_keys(keys: KeyMotion) -> Option<AbilityKeys> {
    let speed = keys
        .speed_mps
        .filter(|speed| speed.iter().any(|part| *part > 0.0))?;
    Some(AbilityKeys {
        speed_mps: [speed[0], speed[1]],
        brake_mps2: keys.brake_mps2(),
    })
}

impl Running {
    /// It is a step of an ability now: the whole action ([`Running::ability_step`]) or its
    /// fragment ([`Running::fragment_step`]).
    const fn is_step(&self) -> bool {
        self.ability_step || self.fragment_step
    }

    /// How long its fragment has played at runner clock `clock_us`, ms ([`span_ms`]).
    const fn fragment_elapsed_ms(&self, clock_us: u64) -> u64 {
        span_ms(self.fragment_us, clock_us)
    }

    /// Its fragment's time in the record of `state` ([`FragmentRow::done_at`]).
    const fn fragment_time(&self, state: &RunnerState) -> FragmentTime {
        FragmentTime {
            at_record_start_ms: self.fragment_elapsed_ms(state.record_start_us),
            at_record_end_ms: self.fragment_elapsed_ms(state.clock_us),
        }
    }
}

/// `hit` is a shot: a projectile or a hit scan, not a melee hit.
fn is_shot(hit: &BasicAttack) -> bool {
    !matches!(hit.hit, AttackHit::Melee { .. })
}

/// `hit`, of a fragment of `action`, is a shot that the action's spell is: the action casts a
/// spell (Inferred: the fragment's `CAGE-CastSpell` clip and the action's cast name the same
/// spell, so the shot is the spell's). Observed (`playeractions_ability_firemagic.actionlist`,
/// build 25810808): `Fire_Staff_Cast_Primary` shoots `Firestaff_PrimaryAttackC1` and casts
/// `Elemental_Fire_Projectile` of that row.
fn shot_is_spell(action: &ListAction, hit: &BasicAttack) -> bool {
    is_shot(hit) && !action.casts.is_empty()
}

/// The fragment an action starts with ([`CageRunner::start_fragment`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct StartFragment {
    /// The fragment it plays.
    played: String,
    /// The fragment whose slayer state it plays in.
    state: String,
}

/// What a running action does when it asks to start again ([`CageRunner::reinstall_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reinstall {
    /// It plays on as it was.
    Leave,
    /// It plays on; its activities marked `ResetWhenReinstalled` start again.
    InPlace,
    /// It stops and asks to start again through the queue.
    Restart,
}

/// The fragment of an upper layer that plays on after its action's deactivation ended the
/// action before the fragment played out by its `IfFragmentDone` with an exit offset, not by
/// another test ([`CageRunner::ends_by_fragment_done`]): the layer shows
/// it until it plays out or another action takes the layer, and while it plays, an attack key
/// held from a press before the action's install gives no `attack_primary_virtual`
/// ([`RunnerWorld::presses_only`]); a key held from a press after it does.
///
/// Observed (retail own ledgers of the pinned build, upper slot children 16 to 18): the ice
/// gauntlet's `Ability_IceMagic_Heavy` (1,030 ms, `IfFragmentDone` 0.2 s before its end) went to
/// the rest 31 records after its start in 2 of 2 heavies that nothing followed; a charge came 24
/// records after its start only in heavies with a new press of the key in the 20 records before
/// it (27 of 27, each press after the heavy's start; all retail magic charges: 385 of 387
/// within 20 records of a press). Observed
/// (patched client traces 2026-12-07 to 2026-12-11, 30 heavies with the key held from its
/// press): the client still played the heavy 26 to 28 records after its start, until the
/// server's charge took it over; ours ended it at 24 and started the held key's charge, the
/// client lost the held key for a record in the take-over and cast a light attack. Inferred: the
/// client's action ends at its deactivation, its fragment plays on in its scope, and the held
/// key starts an upper action again only once the layer rested (as after the staffs' heavy
/// casts, [`CageRunner::stop_played_out`]).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct LayerTail {
    /// The ended action as it ran: its fragment, row, sequence and starts.
    running: Running,
    /// The play its layer shows.
    play: LayerPlay,
    /// Its fragment played out in this record: its layer rests, and it is gone in the next.
    played_out: bool,
}

/// The clip the body layer plays: the action that plays it, its state and sequence, and the
/// runner clock its layer state started at, microseconds. Another action that starts on the
/// body in place of it with the same state and sequence keeps that start ([`CageRunner::layers`]):
/// the aimed walk's `Nav_Start` hands on to `Nav` about 733 ms into the walk, both on fragment
/// `Strafe`. Observed (patched client trace, retail run 2026-12-16): the body layer never
/// restarted its clip with the same state and sequence (0 times, all weapons; 16 aimed walks
/// over 900 ms), and the client asked for no new play at the handoff. Observed (own captures
/// `Local2Retail-movement-01`, 2026-12-17, the same moves on both servers): the retail server
/// sent no restart of an aimed walk clip; ours sent 14 in 110 s (`Strafe_2H_Ranged_Aim` 7,
/// `Strafe_Bow_Aim` 6, `Strafe_Bow_HipAim` 1), each 20 to 26 records after the walk's start,
/// at the handoff. Observed (retail own states, `seqmine-2026-11-17/attackseq3`, own player,
/// pinned-build ledgers): 14 restarts of `Strafe_Bow_Aim` in 2,588 aimed walks of 900 ms and
/// more, at 187 to 4,165 ms, none at a fixed handoff time. The same action starting again (a
/// second dodge) still starts anew. The client's mechanism is Unknown (Inferred: the
/// controller keeps a fragment that resolves to the same clip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct BodyClip {
    entry: usize,
    state: u8,
    sequence: u32,
    start_us: u64,
}

/// What a player's runner holds from record to record.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RunnerState {
    /// The runner clock, microseconds: the sum of the records' frame times, the one clock of the
    /// runner. The fractions add up: a client's frame of 33.3 ms read as 33 ms puts a 633 ms
    /// window one record late after 19 records (Observed, retail own rifle ledgers: the musket's
    /// windows of 267 ms, 633 ms, 633 ms and 300 ms pass 267, 599, 599 and 267 ms after the
    /// record that started them). Every time of the lists counts from a point of this clock
    /// ([`span_ms`]).
    clock_us: u64,
    /// The runner clock at the start of this record's frame, microseconds: a fragment that
    /// starts in the record counts the record's frame, as the sequence time on the wire does
    /// (`slayer.rs` module text); with it the retail windows above pass in the record they pass
    /// in on retail.
    record_start_us: u64,
    /// The running actions, in start order.
    running: Vec<Running>,
    /// The actions whose buffer condition kept their wish to start in the record before
    /// ([`CageRunner::order`]): they ask to start in this record.
    kept: Vec<usize>,
    /// The actions whose buffer condition keeps their wish to start in this record: they ask to
    /// start in the next.
    wishes: Vec<usize>,
    /// The Mannequin tags the actions set.
    tags: Vec<String>,
    /// The frame's tags the actions took out ([`FrameTagsOut`]).
    frame_tags_out: FrameTagsOut,
    /// The tags of `tags` that the actions set from a main-hand slot of the paper doll
    /// (`SetMannequinTagFromSource` [`PAPERDOLL_SOURCE`]): the weapon tags of the draws
    /// ([`CageRunner::drop_earlier_weapon_tags`]).
    hand_source_tags: Vec<String>,
    /// The sprint stop that gave way ([`CageRunner::note_sprint_stop`]): the runner clock its
    /// fragment started at and the start of the record it gave way in, microseconds.
    #[serde(default)]
    sprint_stop_gave_way: Option<(u64, u64)>,
    /// The body layer's clip after the record before ([`CageRunner::layers`]).
    #[serde(default)]
    body_clip: Option<BodyClip>,
    /// The inputs the lists read in the newest records ([`list_inputs`]), newest first. An input
    /// an action clears (`ClearInput`, `SetToggleInput`) reads off for the rest of the record and
    /// leaves the history; the next record reads it as it comes (Observed in the lists: the great
    /// axe's press start clears `attack_primary_hold` as it starts, and its light transition
    /// waits for `attack_primary_hold` to be off; the client plays the heavy while the key stays
    /// held, so the hold reads on again).
    history: VecDeque<Vec<String>>,
    /// For each record of `history`, whether its `attack_primary_virtual` is the held attack
    /// key's ([`list_inputs`]) and not the record's own press.
    held_virtual: VecDeque<bool>,
    /// The cooldowns the actions that started in this record started (`SetCooldownTimer`): the
    /// engine takes them after the record, and the record's later walks read them as running
    /// (`IfCooldownTimer`), as the client's own timer runs from the activity on
    /// (`ApplyCooldownIfExitShootersStance` waits for `Musket_ShootersStance_Shoot`, which starts
    /// the cooldown, and for no running cooldown: it does not start it a second time); each with
    /// its length.
    cooldowns_started: Vec<(String, CooldownLength)>,
    /// An action with an ability move (`IfActiveAbilityMoveName`) started in this record: a new
    /// use of the ability, whose spell no raycast placed yet. The engine takes it after the
    /// record (the spawn state goes back to `RaycastNone`); the record's later walks read it so
    /// (`SpellSpawnLocationState`). Observed (live 2026-11-10 and the life staff list): each
    /// Sacred Ground press plays its aim and casts at its click;
    /// `Ability_Life_Staff_HealingWave_Loop` starts on `RaycastPassed` while the press's own
    /// `Ability_Life_Staff_HealingWave` plays, so with the use before's placed spell the
    /// second walk of the press record started the loop and cast with no aim and no click.
    new_use: bool,
    /// The hands/slots whose items are sheathed ([`resolve_slot`]): the frame's drawn state and
    /// active slot as they change ([`CageFrame::drawn`], [`CageFrame::active_slot`]), and the
    /// `SheatheWeapon` activities between changes.
    sheathed: Vec<String>,
    /// The frame's drawn state the slots took last; `None` before the first record.
    frame_drawn: Option<bool>,
    /// The active main-hand weapon slot index (`0` = option 1, `1` = option 2, `2` = option 3).
    active_slot: u8,
    /// The frame's active main-hand slot index the slots took last; `None` before the first record.
    frame_active_slot: Option<u8>,
    /// The weapon option an action put in use (`SetActiveWeapon`, such as `heart-gem-slot`): the
    /// slot `ACTIVE_MAIN_HAND_WEAPON` names while it is set.
    weapon_option: Option<String>,
    /// An action's activity sheathed or drew a slot or set the active weapon in this record.
    hand_moved: bool,
    /// The main hand the actions' activities left, when it is not the one of the frame they
    /// read: the server's gear takes it ([`RunnerState::take_hand_change`]).
    hand_change: Option<MainHand>,
    /// The status effect changes of the actions' `ModifyStatusEffects` activities since the
    /// last drain, in order: the sim's status effect store takes them after each step.
    effect_changes: Vec<EffectChange>,
    /// The loads of the actions' `SetLoadedAmmo` activities since the last drain, in order:
    /// the sim's gear takes them after each step ([`RunnerState::take_ammo_loads`]).
    #[serde(default)]
    ammo_loads: Vec<AmmoLoad>,
    /// The actions that wait to start (`IfActionStatus Pending`), each with the runner clock it
    /// began to wait at, microseconds: the wishes kept from the record before and, in this
    /// record, each action the queue took that has not started yet.
    pending: Vec<(usize, u64)>,
    /// The actions that stopped in this record (`IfActionStatus Exiting`).
    exiting: Vec<usize>,
    /// The actions of an upper layer whose fragment played out in this record (done, or
    /// deactivated with it: [`CageRunner::go_on`]): they stop after the record's walks
    /// ([`CageRunner::step`]).
    played_out: Vec<usize>,
    /// The fragments of upper layers that play on after their actions ended ([`LayerTail`]).
    tails: Vec<LayerTail>,
    /// The body play of an action that an install of this record stopped while the install
    /// took no body layer: the body shows it to the record's end, and no full-body action
    /// starts before the next record ([`CageRunner::hold_stopped_body`]).
    body_held: Option<LayerPlay>,
    /// The start of the newest record with a press of the attack key, runner clock in
    /// microseconds: its own `attack_primary_virtual`, not the held key's ([`list_inputs`]).
    press_us: Option<u64>,
    /// The runner clock each action that ran stopped last at, microseconds (`IfActionStatus
    /// None ActiveTime`; an action that never ran is in no status since the runner started).
    ended_us: HashMap<usize, u64>,
    /// The hit the damage tests read in this record ([`Damage`]): the record's end takes it,
    /// whether an action read it or not, and `ClearDamaged` takes it at once. Observed (client
    /// program, findings 6.15): the damage tests need the open window of the
    /// `ReactionTrackingComponent` (`comp+0xc0 < comp+0xc4`), and the end of each Mannequin
    /// update (`FUN_144838490`) closes it (the component's consume, slot `+0x118`); no player
    /// action clears it itself. Retail newchar 94.211 s: one level 0 hit, one shake `3317`. The
    /// record's two walks are one client update (Inferred, [`RECORD_WALKS`]): both read it.
    damage: Option<Damage>,
    /// An activity's `Disable` cleared the interactor's can-interact flag and no `Enable` set it
    /// again since ([`CAN_INTERACT_TEST`]).
    interactor_disabled: bool,
    /// A `BlockEmotes` activity is on ([`StateCase::BlockEmotes`], [`EMOTE_ENABLED_TEST`]).
    emotes_blocked: bool,
    /// The emote id of the request whose emote ended (its `PlayerEmoteController` went off, or a
    /// `BlockEmotes` came on) while the records still carry it ([`EMOTE_ENABLED_TEST`]).
    emote_ended: Option<u32>,
    /// The records read.
    records: u64,
    /// The active ability move.
    active_move: Option<ActiveMove>,
    /// The ability effects of the actions since the last drain, in order. A handoff carries
    /// none: the sim drains them after each record (`world::cage`), and a handoff goes between
    /// records.
    #[serde(skip)]
    ability_effects: Vec<AbilityEffect>,
    /// The entries that a transition clip of an ability step asked for in this record, each with
    /// the step's entry.
    handed_on: Vec<(usize, usize)>,
    /// The entries that a transition clip asked for in this record, each with the layer and
    /// state the asking action played in ([`CageRunner::install`]).
    handed_states: Vec<(usize, (u8, u8))>,
    /// The actions that a transition clip on a key asked for in the record before: each starts
    /// in this record ([`TransitionAsk`]).
    transition_asks: Vec<TransitionAsk>,
    /// The entries that start in this record by a transition clip of the record before, each
    /// with the start of the clip's record: their fragment plays from it ([`TransitionAsk`]).
    handed_clips_us: Vec<(usize, u64)>,
    /// The jump a fall right after it shows ([`CageRunner::hold_jump_through_fall`]).
    jump_hold: JumpHold,
    /// The tag changes that the exits of the actions an install stopped made in this record,
    /// each with the action that installed ([`CageRunner::row_tags`]).
    interrupted_exits: Vec<InterruptedExit>,
    /// The tag changes that the reset activities of a reinstall in place made in this record,
    /// each with the action reinstalled: they are part of its exits when an install stops it
    /// in the record ([`CageRunner::reset_activities`]).
    reset_exits: Vec<InterruptedExit>,
    /// The tag changes of the exits of the actions an install stopped in this record, in their
    /// order, each with the action that installed; its first activities replay them after its
    /// own ([`CageRunner::exits_after_enter`]).
    exit_tag_changes: Vec<(usize, Vec<(String, TagChange)>)>,
    /// The tag changes of the exits of the actions whose deactivation finished them in this
    /// record: the record's first walk reads the tags without them ([`CageRunner::go_on`]).
    end_exits: Option<EndExits>,
}

/// The tag changes that the exits of the actions whose deactivation finished them made in a
/// record ([`RunnerState::end_exits`]).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct EndExits {
    /// The tags the exits took out.
    removed: Vec<String>,
    /// The tags the exits put in.
    added: Vec<String>,
}

impl EndExits {
    /// The changes from the tag state `before` to `after`; `None` when there are none.
    fn of(before: &[String], after: &[String]) -> Option<Self> {
        InterruptedExit::of(0, before, after).map(|exit| Self {
            removed: exit.removed,
            added: exit.added,
        })
    }

    /// The tag state `tags` without these changes.
    fn undone(&self, tags: &[String]) -> Vec<String> {
        let mut own: Vec<String> = tags
            .iter()
            .filter(|tag| {
                !self
                    .added
                    .iter()
                    .any(|added| added.eq_ignore_ascii_case(tag))
            })
            .cloned()
            .collect();
        for tag in &self.removed {
            if !own.iter().any(|held| held.eq_ignore_ascii_case(tag)) {
                own.push(tag.clone());
            }
        }
        own
    }
}

/// The tag changes that the exits of the actions an install stopped made: the installing
/// action picks its row and sequence in the record of its install from the tag state before
/// them ([`CageRunner::row_tags`]). Observed (sweep C text): the install's stop of an action
/// that loses its scopes (`FUN_146daac60`, from `FUN_146daad40`) only puts the action on a list
/// of the controller (`+0x110`); it sets no status and runs no exit activity, and the end
/// (`FUN_140c99650`, status 4) is a separate step. Observed (VM test 2026-12-10, player 3001,
/// records 1632, 1724, 2050, 2054, 2123, 2253, 2338 and 4169, patched client trace pid 3546659):
/// the client's own fall after `Sprint`, `Sprint_Start` or a forward `Strafe` played the
/// `ForwardNav` row (`Fall_ForwardNav` `1674`, `Fall_2H_Melee_ForwardNav` `4587`), also with a
/// side key held, where ours played the plain row: `Sprint`'s non-strafe `ForwardNav` activity
/// is `on_exit Unset`. Retail own ledgers: a `Fall_*_ForwardNav` came after `Sprint` or
/// `Strafe` 2,430 times. The list's reader is `FUN_146dd04a0` (from the install and from Resolve
/// `FUN_146dcff10`): it calls each listed action's Exit after the new action's Enter
/// ([`CageRunner::exits_after_enter`]). Here the exit changes are in the tag state from the
/// install on, so the record's conditions and the later records (the landing, the sprint) read
/// them as before. The reset
/// activities of a reinstall in place earlier in the record are exits of the stopped action
/// too: the live grid reinstalls `Sprint` in each record (`Sprint -> *` `Always`).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct InterruptedExit {
    /// The action that installed (of a reset: the action reinstalled).
    installer: usize,
    /// The tags the exits took out.
    removed: Vec<String>,
    /// The tags the exits put in.
    added: Vec<String>,
}

impl InterruptedExit {
    /// The changes from the tag state `before` to `after`, with the action `installer`; `None`
    /// when there are none.
    fn of(installer: usize, before: &[String], after: &[String]) -> Option<Self> {
        let missing = |from: &[String], tags: &[String]| -> Vec<String> {
            from.iter()
                .filter(|tag| !tags.iter().any(|own| own.eq_ignore_ascii_case(tag)))
                .cloned()
                .collect()
        };
        let removed = missing(before, after);
        let added = missing(after, before);
        (!removed.is_empty() || !added.is_empty()).then_some(Self {
            installer,
            removed,
            added,
        })
    }

    /// These changes without the removed tags that `replaced` names; `None` when none are left.
    fn without_replaced(mut self, replaced: impl Fn(&str) -> bool) -> Option<Self> {
        self.removed.retain(|tag| !replaced(tag));
        (!self.removed.is_empty() || !self.added.is_empty()).then_some(self)
    }

    /// The changes of all `exits` together, with the action `installer`; `None` when there are
    /// none.
    fn joined<'e>(installer: usize, exits: impl Iterator<Item = &'e Self>) -> Option<Self> {
        let mut joined = Self {
            installer,
            ..Self::default()
        };
        let add = |into: &mut Vec<String>, tags: &[String]| {
            for tag in tags {
                if !into.iter().any(|own| own.eq_ignore_ascii_case(tag)) {
                    into.push(tag.clone());
                }
            }
        };
        for exit in exits {
            add(&mut joined.removed, &exit.removed);
            add(&mut joined.added, &exit.added);
        }
        (!joined.removed.is_empty() || !joined.added.is_empty()).then_some(joined)
    }
}

/// The jump an action started from ([`Running::from_jump`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum FromJump {
    /// No jump showed on the full-body layer.
    #[default]
    None,
    /// A jump showed.
    Jump,
    /// A strafe jump showed ([`Running::strafe_jump`]).
    StrafeJump,
}

/// What a fall right after a jump shows on the full-body layer
/// ([`CageRunner::hold_jump_through_fall`]).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
enum JumpHold {
    /// No jump came right before.
    #[default]
    None,
    /// The jump's play, which the newest record showed, and whether it is a strafe jump.
    Jump(LayerPlay, bool),
    /// The fall plays from this runner time, ms: the record its hold ended in.
    Fall(u64),
}

impl JumpHold {
    /// The jump an action that starts now starts from.
    fn landing_from(&self) -> FromJump {
        match self {
            Self::Jump(_, true) => FromJump::StrafeJump,
            Self::Jump(_, false) => FromJump::Jump,
            Self::None | Self::Fall(_) => FromJump::None,
        }
    }
}

/// An action that a transition clip on a key of an action off the full-body layer asked for
/// ([`CageRunner::key_clip`]; a full-body action's key clip starts it in the clip's record). In
/// the clip's record the asking action plays on, and its layer shows the asked action's fragment in the
/// asking action's state and start; the asked action starts in the record after, as the asking
/// action stops. Observed (retail own ledgers, layer 1): the hatchet's
/// `Throw_ReadyWeapon_UpperBody` to `Hatchet_AimThrow_FullBody` on `attack_primary`, 753 of 757
/// throws changed the sequence first and the state and start in the record after;
/// `Bow_Reload_UpperBody` to `Bow_Shoot` on `aim_shoot_release`, 1,033 of 1,060; to
/// `Bow_AimChargeShoot_SubState` on `aim_shoot_hold`, 25 of 25. Every clip on a virtual input, an
/// ability move or no input changed all three in one record (the bow's and musket's reloads, the
/// staffs' abilities, the jumps' landings: none of about 18,000 in two records). Observed
/// (client trace, live 2026-12-09, records 3925 and 3926): the client showed the throw in the
/// ready's state 35 in the click record and started state 32 in the record after; ours started
/// state 32 in the click record, and the client took over. Inferred: the client reads a key
/// event in its controller update, after the record's action update, and a virtual input or an
/// ability move before it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct TransitionAsk {
    /// The asking action.
    asker: usize,
    /// The asked action.
    next: usize,
    /// The asked action's fragment, which the asking action's layer shows in the clip's record.
    fragment: String,
    /// The layer and state the asking action played in ([`RunnerState::handed_states`]).
    layer_state: Option<(u8, u8)>,
    /// The asking action is a step of an ability that hands it on ([`RunnerState::handed_on`]).
    hands_on_step: bool,
    /// The start of the clip's record, microseconds: the asked action's fragment plays from it.
    /// Observed (client trace, live 2026-12-09, records 3925 to 3943): the throw clicked in
    /// record 3925 started state 32 in 3926 and went back to the ready in 3943, 18 records after
    /// the click; retail's ready came 17 records after the throw's state start in 28 of 31.
    clip_us: u64,
}

/// A status effect change a running action asks of the character (`ModifyStatusEffects`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EffectChange {
    /// The effect (`StatusID`) goes on.
    Apply(String),
    /// The effect (`StatusID`) comes off.
    Remove {
        /// The effect.
        effect: String,
        /// `OnlyRemoveOneStack`: one stack comes off.
        one_stack: bool,
        /// `OnlyRemoveOwnedStatusEffects`: it comes off only when the character applied it.
        owned_only: bool,
    },
}

/// The main hand of a player: the active main-hand option and whether its weapon is out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MainHand {
    /// The active main-hand option index (`0` = `MAIN_HAND_OPTION_1`, `1` =
    /// `MAIN_HAND_OPTION_2`, `2` = `MAIN_HAND_OPTION_3`).
    pub active_slot: u8,
    /// The weapon of the active option is out.
    pub drawn: bool,
}

impl MainHand {
    /// The main hand of `frame` ([`CageFrame::active_slot`], [`CageFrame::drawn`]).
    const fn of(frame: &CageFrame<'_>) -> Self {
        Self {
            active_slot: frame.active_slot,
            drawn: frame.drawn,
        }
    }
}

impl RunnerState {
    /// The state of a player who stands: the tag state holds `Stand`, the posture group's tag
    /// that the posture actions set and keep (Inferred: a character comes into the world
    /// standing; the nav actions test `Stand` for a standing move).
    ///
    /// Its hands take the first frame's drawn state ([`CageFrame::drawn`]).
    #[must_use]
    pub fn standing() -> Self {
        Self {
            tags: vec![STAND_TAG.to_owned()],
            ..Self::default()
        }
    }

    /// Input `input` reads on in the record `back` records before the newest
    /// ([`Self::history`]); with `presses_only` the held attack key's `attack_primary_virtual`
    /// ([`list_inputs`]) reads off.
    fn input_in(&self, back: usize, input: &str, presses_only: bool) -> bool {
        let held = presses_only
            && input.eq_ignore_ascii_case(ATTACK_VIRTUAL_INPUT)
            && self.held_virtual.get(back).copied().unwrap_or(false);
        !held
            && self
                .history
                .get(back)
                .is_some_and(|record| record.iter().any(|own| own.eq_ignore_ascii_case(input)))
    }

    /// The runner time: the frame times of the records read, ms ([`clock_ms`]).
    #[must_use]
    pub const fn now_ms(&self) -> u64 {
        clock_ms(self.clock_us)
    }

    /// The Mannequin tags the running actions set.
    #[must_use]
    pub fn tags(&self) -> &[String] {
        &self.tags
    }

    /// The status effect changes of the actions since the last drain, in order.
    pub fn take_effects(&mut self) -> Vec<EffectChange> {
        std::mem::take(&mut self.effect_changes)
    }

    /// The loads of the weapon in the hand that the actions set since the last drain, in
    /// order ([`StateCase::LoadedAmmo`]).
    pub fn take_ammo_loads(&mut self) -> Vec<AmmoLoad> {
        std::mem::take(&mut self.ammo_loads)
    }

    /// The ability effects of the actions since the last drain, in order.
    pub fn take_ability_effects(&mut self) -> Vec<AbilityEffect> {
        std::mem::take(&mut self.ability_effects)
    }

    /// The main hand the actions' `SheatheWeapon` and `SetActiveWeapon` activities left since the
    /// last drain, when it is not the frame's: the server's gear takes it, and the frames after
    /// it hold it. The retail server runs the same lists, so one rule holds for every list
    /// (Observed in `playeractions_sheathe.actionlist`: `Unsheathe_MainHand_<n>_UB` sheathes the
    /// active option, draws option n and sets it active as it starts, the draw of option 3 at
    /// its `Unsheathe_Weapon` marker; `Sheathe_MainHand_<n>_UB` sheathes option n at its
    /// `sheathe_weapon` marker or as it stops; the attack, block and ability actions draw the
    /// active option as they start; the death, swim, mount, interaction and inventory actions
    /// sheathe it).
    pub const fn take_hand_change(&mut self) -> Option<MainHand> {
        self.hand_change.take()
    }

    /// The main hand the runner holds: its active option and whether that option is sheathed.
    fn main_hand(&self) -> MainHand {
        let active = MAIN_HAND_SLOTS
            .get(usize::from(self.active_slot))
            .copied()
            .unwrap_or(MAIN_HAND_SLOTS[0]);
        MainHand {
            active_slot: self.active_slot,
            drawn: !self.sheathed.iter().any(|slot| slot == active),
        }
    }

    /// An ability step that plays a fragment runs ([`Running::is_step`]). An ability action
    /// without a fragment plays no move: the hatchet's `Hatchet_Berserk_Cooldown` holds Berserk's
    /// cooldown for as long as the `Hatchet_Berserk` effect lasts, and the hatchet's attacks
    /// play in that time (`playeractions_ability_hatchet.actionlist`, build 25810808: the action
    /// has no `FragmentName`, only two `SetCooldownTimer`).
    #[must_use]
    pub fn plays_ability_step(&self) -> bool {
        self.running
            .iter()
            .any(|running| running.is_step() && !running.fragment.is_empty())
    }

    /// The key (0, 1 or 2) whose press made the active ability move; `None` before a press
    /// started one.
    pub fn ability_key(&self) -> Option<usize> {
        self.active_move.as_ref().map(|active| active.key)
    }

    /// The character took the hit `damage`: the damage tests read it in the next record only
    /// ([`RunnerState::damage`]), in place of any hit before it.
    pub fn hit(&mut self, damage: Damage) {
        self.damage = Some(damage);
    }

    /// The hit the damage tests read now.
    #[must_use]
    pub const fn damage(&self) -> Option<&Damage> {
        self.damage.as_ref()
    }
}

/// The frame time `frame_s` (a record's, seconds) in microseconds ([`CageFrame::frame_us`]).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a frame time of a fraction of a second"
)]
pub fn frame_us(frame_s: f32) -> u64 {
    (frame_s.max(0.0) * US_PER_S).round() as u64
}

/// The runner time of a clock of `clock_us` microseconds, ms: the nearest
/// ([`RunnerState::now_ms`]).
#[must_use]
pub const fn clock_ms(clock_us: u64) -> u64 {
    (clock_us + US_PER_HALF_MS) / US_PER_MS
}

/// The time from runner clock `since_us` to runner clock `now_us`, ms: the exact span to the
/// nearest millisecond, rounded once ([`clock_ms`]). The runner compares every time of the lists
/// (clip, window and marker starts, `IfFragmentDone`, `ActiveTime`, `DelayTimer`) with such a
/// span, and the lists' times are the client's seconds to the nearest millisecond
/// ([`list_ms`]): a time of k/30 s then passes k - 1 records after the start record in 1/30 s
/// frames, at any phase of the clock (k below 500), as the client counts the fragment's time
/// (scope `+0xf8`) and each clip's wait (`FUN_146dc0500`) down by the records' frame times
/// from its start record on. Observed (retail, `combat/player-sequences.json` holds): every
/// heavy that follows its charge at 0.667 s starts 19 records after the charge's start record
/// (axe, rapier, sword, great axe, warhammer, fire staff, life staff, ice gauntlet), the
/// flail's at 0.5 s 14. The difference of two rounded clock times lost up to 1 ms: a 667 ms
/// transition went on one record late in one clock phase of three.
const fn span_ms(since_us: u64, now_us: u64) -> u64 {
    clock_ms(now_us.saturating_sub(since_us))
}

/// The inputs the lists read in a record whose inputs are `inputs`: those, and
/// `attack_primary_virtual` while the attack key is held without block, on a keyboard and on a
/// pad (both hold sets have `attack_primary_hold`). The record carries the virtual only in the
/// press record (input 203), but the client's lists read it on while the key is held (Observed,
/// traced live try 2026-12-07 22:57 UTC, findings `2026-12-07-runner-live-test.md`: the
/// greatsword's `Attack_Heavy_Charged`, which clears the virtual as it starts, went on to
/// `Attack_Start_Charge_C2` by it 764 ms later with the key held; the fire staff started its
/// charge again by it after `Magic_Staff_Cast_Primary_C2` ended, the key held). Without block as
/// the press's virtual (Inferred).
/// Also whether that virtual is the held key's (`true`) and not the record's own.
fn list_inputs(inputs: &[String]) -> (Vec<String>, bool) {
    let on = |input: &str| inputs.iter().any(|own| own.eq_ignore_ascii_case(input));
    let mut read = inputs.to_vec();
    let held = on(ATTACK_HOLD_INPUT) && !on(BLOCK_HOLD_INPUT) && !on(ATTACK_VIRTUAL_INPUT);
    if held {
        read.push(ATTACK_VIRTUAL_INPUT.to_owned());
    }
    (read, held)
}

/// A time of the lists, `seconds`, in whole milliseconds: the nearest. The content builder writes
/// every list time so, and the runner compares it with a span rounded the same way
/// ([`span_ms`]).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a list time of a few seconds"
)]
#[must_use]
pub fn list_ms(seconds: f64) -> u64 {
    (seconds * MS_PER_S).round().max(0.0) as u64
}

/// One input record for the runner.
#[derive(Clone)]
pub struct CageFrame<'a> {
    /// The record's frame time, microseconds ([`frame_us`]).
    pub frame_us: u64,
    /// The named inputs on in the record (the input words by the client's input order).
    pub inputs: Vec<String>,
    /// The item classes of the weapon in hand (the weapon lists of the grid that are on).
    pub weapon_classes: Vec<String>,
    /// The tags the server's state gives the tag state: the drawn weapon's and its shield's.
    pub tags: Vec<String>,
    /// The weapon in the hand is out, as the server's gear has it (the hand changes the runner's
    /// own actions report, [`RunnerState::take_hand_change`], and the server's own rules: a stow
    /// for gathering, the attack that shows the weapon
    /// in the hand, the fishing cast; a character comes into the world with the weapon as it
    /// left it). The
    /// runner's sheathed hands take it at the first record and at each change (Observed, live
    /// try 2026-12-03 16:25 UTC: a character that logged in with its great axe out drew it with
    /// no action; a runner that started it sheathed played the unarmed stand and started no
    /// attack in 15,660 records). Between its changes the lists' own `SheatheWeapon` steps hold
    /// (Observed, `rubber1` try 2026-12-03: an interaction sheathes the hand and sets
    /// `AutoUnsheathe`; a runner that drew the hand again at the next record never started the
    /// unsheathe that clears the tag, and the tag ended its block at every record).
    pub drawn: bool,
    /// The active main-hand weapon option index (`0` = `MAIN_HAND_OPTION_1`, `1` =
    /// `MAIN_HAND_OPTION_2`, `2` = `MAIN_HAND_OPTION_3`).
    pub active_slot: u8,
    /// The left stick of a game pad in the record: right and forward, each -1 to 1, as the
    /// camera sees it; `None` at rest (a keyboard's moves are its move inputs).
    pub stick: Option<[f32; 2]>,
    /// How far the body faces clockwise of the camera, degrees (the angle of a character
    /// relative `IfAnalogInput`).
    pub body_turn_deg: f32,
    /// The player's settings mask (message 2515; [`UNCHANGED_CLIENT_SETTINGS`] before one comes):
    /// bit i is the setting `PlayerCage::player_settings[i]`.
    pub settings: u32,
    /// The input record's flags (the record's prefix integer; Inferred, findings
    /// `2026-12-03-player-settings.md`): bit 8 a camera lock, bit 26 a game pad
    /// ([`GAMEPAD_FLAG_BIT`]). Bit 10 is the bit `IfCameraStickyLockActive` reads (Observed,
    /// `FUN_142bfc500`), so the runner reads it as the client does; that it means a sticky lock
    /// is doubtful: 72 % of the retail records set it (findings
    /// `2026-12-06-input-history-and-answers.md`).
    pub record_flags: u64,
    /// The abilities mapped to each ability key over every weapon tree, by key
    /// ([`ABILITY_PRESS_INPUTS`]), as CRC-32 of their lowercase ids: a press starts the first
    /// one an action of a list on for `weapon_classes` uses ([`CageRunner::key_ability`]).
    pub key_abilities: Vec<Vec<u32>>,
    /// The server's own state for the tests no list holds (status effects, cooldowns, mana,
    /// slots, engine conditions such as `Exhausted`, `IfCanSprint`, `MoveSpeed`).
    pub engine: &'a dyn CageWorld,
}

/// The sequence one layer plays after a record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LayerPlay {
    /// The Slayer layer (0 to 3).
    pub layer: u8,
    /// Its state, counted from 0.
    pub state: u8,
    /// Its sequence, counted from 0; `None` for the upper layer at rest.
    pub sequence: Option<u32>,
    /// The fragment it plays; empty for the upper layer at rest.
    pub fragment: String,
    /// The runner time the fragment started, ms.
    pub started_ms: u64,
}

impl LayerPlay {
    /// Whether this play starts anew against `before` of the same layer: another state, an
    /// action's fragment that started again, or an action against the rest. The rest of the
    /// upper layer has no start of its own (the runner gives it the runner time of each record).
    /// The server's own states and a client's record follow it alike.
    #[must_use]
    pub fn starts_after(&self, before: &Self) -> bool {
        self.state != before.state
            || self.sequence.is_some() != before.sequence.is_some()
            || (self.sequence.is_some() && self.started_ms != before.started_ms)
    }
}

/// The step a client's proposal takes ([`CageRunner::follow_proposal`]).
enum ProposedStep {
    /// The running action at `index` goes on with the fragment, on `scopes`.
    Fragment {
        /// The running action.
        index: usize,
        /// The fragment's scopes.
        scopes: Vec<String>,
    },
    /// `entry` starts; the running action at `stops` (its transition clip's) stops.
    Action {
        /// The running action whose transition clip leads to `entry`.
        stops: Option<usize>,
        /// The action that starts.
        entry: usize,
    },
    /// `through` starts in place of the running action at `stops`, and in the same record a
    /// transition clip of its start fragment that is on from its start
    /// ([`CageRunner::steps_on_at_start_to`]) starts the action that plays the fragment.
    Through {
        /// The running action whose transition clip leads to `through`.
        stops: usize,
        /// The action the step goes through.
        through: usize,
    },
}

/// The runner over one grid table.
#[derive(Debug)]
pub struct CageRunner {
    cage: Arc<PlayerCage>,
    slayer: Arc<PlayerSlayer>,
    states: Arc<FragmentStates>,
    /// Every action of the grid in grid order, then file order.
    order: Vec<ActionRef>,
    /// The alias of each entry of `order` (its place in `cage.aliases`).
    alias_of: Vec<Option<usize>>,
    /// The rule of each alias pair (`from * aliases + to`): the last rule of the file that names
    /// both (its place in `rules`).
    cells: Vec<Option<usize>>,
    /// The grid rules as the runner reads them: `cage.rules` without the sprint input mode
    /// branches ([`without_sprint_input_mode`]).
    rules: Vec<GridRule>,
    /// The place in `cage.virtual_inputs` of each virtual input, by its lowercase name.
    virtual_inputs: HashMap<String, usize>,
    /// The place in `cage.fragment_roots` of each fragment root, by its lowercase fragment
    /// name and its tags.
    fragment_roots: HashMap<(String, Vec<String>), usize>,
}

impl CageRunner {
    /// The runner of `cage`, numbering sequences with `slayer` and placing fragments
    /// with `states`.
    #[must_use]
    pub fn new(
        cage: Arc<PlayerCage>,
        slayer: Arc<PlayerSlayer>,
        states: Arc<FragmentStates>,
    ) -> Self {
        let alias_index: HashMap<String, usize> = cage
            .aliases
            .iter()
            .enumerate()
            .map(|(index, alias)| (alias.to_ascii_lowercase(), index))
            .collect();
        let order: Vec<ActionRef> = cage
            .lists
            .iter()
            .enumerate()
            .flat_map(|(list, cage_list)| {
                (0..cage_list.list.actions.len()).map(move |action| ActionRef { list, action })
            })
            .collect();
        let alias_of = order
            .iter()
            .map(|entry| {
                cage.alias_of(
                    entry.list,
                    &cage.lists[entry.list].list.actions[entry.action].name,
                )
                .and_then(|alias| alias_index.get(&alias.to_ascii_lowercase()).copied())
            })
            .collect();
        let count = cage.aliases.len();
        let mut cells = vec![None; count * count];
        let named = |names: &[String]| -> Vec<usize> {
            if names.iter().any(|name| name == ANY_ALIAS) {
                return (0..count).collect();
            }
            names
                .iter()
                .filter_map(|name| alias_index.get(&name.to_ascii_lowercase()).copied())
                .collect()
        };
        for (index, rule) in cage.rules.iter().enumerate() {
            for from in named(&rule.from) {
                for to in named(&rule.to) {
                    cells[from * count + to] = Some(index);
                }
            }
        }
        let rules = cage
            .rules
            .iter()
            .map(|rule| GridRule {
                condition: rule.condition.as_ref().map(without_sprint_input_mode),
                ..rule.clone()
            })
            .collect();
        let virtual_inputs = cage
            .virtual_inputs
            .iter()
            .enumerate()
            .map(|(index, (name, _))| (name.to_ascii_lowercase(), index))
            .collect();
        let fragment_roots = cage
            .fragment_roots
            .iter()
            .enumerate()
            .map(|(index, root)| {
                (
                    (root.fragment.to_ascii_lowercase(), root.tags.clone()),
                    index,
                )
            })
            .collect();
        Self {
            cage,
            slayer,
            states,
            order,
            alias_of,
            cells,
            rules,
            virtual_inputs,
            fragment_roots,
        }
    }

    /// The condition of virtual input `input` (any case); `None` for an input that no virtual
    /// input list names.
    fn virtual_input(&self, input: &str) -> Option<&Condition> {
        self.virtual_inputs
            .get(&input.to_ascii_lowercase())
            .map(|index| &self.cage.virtual_inputs[*index].1)
    }

    fn action(&self, entry: usize) -> &ListAction {
        let ActionRef { list, action } = self.order[entry];
        &self.cage.lists[list].list.actions[action]
    }

    /// The grid rule from running entry `from` to entry `to`; `None` when an alias is missing.
    fn cell(&self, from: usize, to: usize) -> Option<&GridRule> {
        let count = self.cage.aliases.len();
        let (from, to) = (self.alias_of[from]?, self.alias_of[to]?);
        self.cells[from * count + to].map(|rule| &self.rules[rule])
    }

    fn ignored_by_grid(&self, entry: usize) -> bool {
        let ActionRef { list, action } = self.order[entry];
        let name = &self.cage.lists[list].list.actions[action].name;
        self.cage.lists[list]
            .aliased
            .iter()
            .any(|grid| grid.ignored_by_grid && grid.name.eq_ignore_ascii_case(name))
    }

    /// The entry of the action named `name` in the list of `entry` (any case).
    /// The entry named `name` (any case) in the same action list as `entry`, or — when the
    /// transition targets an action in another active list (e.g. `Attack_Start_Charge_Upperbody`
    /// in `playeractions_attack` transitioning to `Fire_Staff_Cast_Primary` in
    /// `playeractions_ability_firemagic`) — in any list active for `weapon_classes`.
    fn transition_target(
        &self,
        entry: usize,
        name: &str,
        weapon_classes: &[String],
    ) -> Option<usize> {
        let list = self.order[entry].list;
        self.order
            .iter()
            .position(|other| {
                other.list == list
                    && self.cage.lists[list].list.actions[other.action]
                        .name
                        .eq_ignore_ascii_case(name)
            })
            .or_else(|| {
                self.order.iter().position(|other| {
                    self.list_on(other.list, weapon_classes)
                        && self.cage.lists[other.list].list.actions[other.action]
                            .name
                            .eq_ignore_ascii_case(name)
                })
            })
    }

    /// The fragment row of fragment `fragment` of the list of `entry` for the tag state `tags`
    /// and the row `kept` a running action played in the record before ([`Self::row_index`]).
    fn row(
        &self,
        entry: usize,
        fragment: &str,
        tags: &[&str],
        kept: Option<usize>,
    ) -> Option<&FragmentRow> {
        self.row_index(entry, fragment, tags, kept)
            .map(|at| &self.cage.lists[self.order[entry].list].list.fragments[at])
    }

    /// The place in its list's fragments of the fragment row of fragment `fragment` of the list
    /// of `entry` for the tag state `tags`: of the rows whose tags the state all holds, the one
    /// with the most tags; else `kept`, the row a running action played in the record before
    /// ([`Running::row`]); else, for an install or a fragment switch, the first of the name.
    ///
    /// Observed in the client's own plays, with no take-over between: the row of a playing
    /// fragment changes when its tags give another row, as the looping `Idle` and `Strafe` rows
    /// do on `Aim`, `Blocking` and `HeavyAim` (play 20261204: `Strafe_Bow_Aim` to `Strafe_Bow`
    /// 7 times, `Strafe_1H_Melee_Axe` to and from `Strafe_1H_Melee_Aim` 10 times,
    /// `Idle_Bow_Aim` to `Idle_Bow`, `Idle_MagicGauntlet_Ice_Blocking` to
    /// `Idle_MagicGauntlet_Ice`; play 20261205g: `Idle_MagicStaff_HeavyAim_Fire` to
    /// `Idle_MagicStaff_Fire`). It does not change when no row holds: no `Nav_Stop` changed its
    /// row inside one `Nav_Stop` in the plays 20261204, 20261205g and 20261206c, though
    /// `Nav_Stop` clears its tag group `NavigationType` once its `PreventNav` and `ResumeNav`
    /// are over (267 ms; the client's `IfThenElse` update `FUN_142b16810` tests its condition in
    /// each update and changes its branch at most once a tick) and no row of the character
    /// holds after that (each needs `Walk`, `Run` or `Sprint`, or `Crouch`, `Prone`,
    /// `Exhausted` or `GenericTagB`). Play 20261206c from record 3340 plays
    /// `Nav_Stop_MagicGauntlet_Stand_Sprint_VoidGauntlet` for 39 records, where the first row of
    /// the name (`Crouch`, `Exhausted`) ends `Nav_Stop` on its `NavStop_Exit` at 333 ms.
    /// Unknown: the client code that changes the row.
    ///
    /// An off-hand sequence that builds on another entry of the fragment than the tag state
    /// picks plays that entry's row ([`Self::off_hand_body`]).
    fn row_index(
        &self,
        entry: usize,
        fragment: &str,
        tags: &[&str],
        kept: Option<usize>,
    ) -> Option<usize> {
        let rows = &self.cage.lists[self.order[entry].list].list.fragments;
        let held = |row: &FragmentRow| {
            row.tags
                .iter()
                .all(|tag| tags.iter().any(|own| own.eq_ignore_ascii_case(tag)))
        };
        let named = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.name.eq_ignore_ascii_case(fragment));
        self.off_hand_body(fragment, tags)
            .and_then(|body| {
                named
                    .clone()
                    .find(|(_, row)| {
                        row.tags.len() == body.len()
                            && body
                                .iter()
                                .all(|tag| row.tags.iter().any(|own| own.eq_ignore_ascii_case(tag)))
                    })
                    .map(|(at, _)| at)
            })
            .or_else(|| {
                named
                    .clone()
                    .filter(|(_, row)| held(row))
                    .max_by_key(|(_, row)| row.tags.len())
                    .map(|(at, _)| at)
            })
            .or(kept)
            .or_else(|| named.clone().next().map(|(at, _)| at))
    }

    /// The tags of the entry of `fragment` that the client plays and times its off-hand
    /// sequence of the tag state `tags` by ([`Self::sequence_tags`]), when that sequence builds
    /// on another entry than the tags pick ([`PlayerSlayer::body_entry_for`]); `None` with no
    /// off-hand entry. The client's sequence of a fragment is the one of all its scopes'
    /// entries: the body's entry, and the `Offhand` scope's own. Observed (live 2026-12-14
    /// 02:15:15 UTC, PC, a flail and a shield; patched client trace
    /// `ownaction-slayer-20261213e`): the sheathe key's `Sheathe_UpperBody` played `3309`, built
    /// on the plain one-hand sheathe's 600 ms (`2698`), and the client's own layer rested 13 to
    /// 14 records after the start; ours timed it by the flail's own row of 800 ms, kept the
    /// layer 4 records longer, and the client took its state back and replayed the sheathe each
    /// record, so the flail never went to the back.
    fn off_hand_body(&self, fragment: &str, tags: &[&str]) -> Option<&[String]> {
        let looked_up = Self::sequence_tags(tags);
        if looked_up.len() == tags.len() {
            return None;
        }
        self.slayer
            .body_entry_for(played_fragment(fragment), &looked_up)
    }

    /// Whether the input requirements of `entry` held in the newest records, within their back
    /// ticks.
    fn inputs_held(&self, state: &RunnerState, entry: usize) -> bool {
        let ActionRef { list, action } = self.order[entry];
        let name = &self.cage.lists[list].list.actions[action].name;
        let Some(grid) = self.cage.lists[list]
            .aliased
            .iter()
            .find(|grid| grid.name.eq_ignore_ascii_case(name))
        else {
            return true;
        };
        let records = grid.input_back_ticks.unwrap_or_default() as usize + 1;
        grid.input_requirements.iter().all(|input| {
            state
                .history
                .iter()
                .take(records)
                .any(|on| on.iter().any(|own| own.eq_ignore_ascii_case(input)))
        })
    }

    /// The cage table the runner runs.
    #[must_use]
    pub fn cage(&self) -> &PlayerCage {
        &self.cage
    }

    /// Whether the basic attack `attack` of a stance is a shot that the spell of its action is:
    /// its action (by its name in any case) casts a spell, so the runner casts the spell
    /// ([`AbilityEffect::Cast`]) and shoots no shot of the fragment, and the attack key lands
    /// none of its own. Observed (build 25810808): the fire staff's and the life staff's light
    /// and charged attacks.
    #[must_use]
    pub fn is_spell_shot(&self, attack: &BasicAttack) -> bool {
        (0..self.order.len())
            .map(|entry| self.action(entry))
            .any(|action| {
                action.name.eq_ignore_ascii_case(&attack.action) && shot_is_spell(action, attack)
            })
    }

    /// The list that `action` is in, and the action.
    #[must_use]
    pub fn list_action(&self, action: ActionRef) -> (&AbilityList, &ListAction) {
        let list = &self.cage.lists[action.list].list;
        (list, &list.actions[action.action])
    }

    /// Whether a running action's fragment sets marker `marker` after the record `frame` read
    /// into `state` (the ability aim view, `ForceStrafeNav`, `ForceWalk`, `CanTransition`): the
    /// clips of the record's controller update count ([`RunnerWorld::with_clips_now`]).
    #[must_use]
    pub fn marker(&self, state: &RunnerState, frame: &CageFrame<'_>, marker: &str) -> bool {
        RunnerWorld::of(self, state, frame)
            .with_clips_now()
            .marker(marker)
    }

    /// What the running actions in `state` after the record `frame` give the body
    /// ([`ActionMotion`]): the facing entry of the last started running action whose facing
    /// activity holds ([`CageRunner::facing_of`]), and the clip motion in the record of the last
    /// started one whose `AnimationDrivenMotion` holds and whose fragment entry has a root
    /// ([`CageRunner::driven_step_of`]), the brake of the last started one whose key motion
    /// entry holds that gives the keys no speed ([`KeyMotion::holds`]), and the key motion of the
    /// last started ability step whose key motion entry gives the keys a speed
    /// ([`AbilityKeys`]). Inferred: the client
    /// runs the `OnUpdate` of each
    /// installed facing activity, in an order that cannot be read (the activities tick
    /// `FUN_142a689f0`); the last started stands for it. The player lists hold one facing
    /// activity in each branch of an action.
    #[must_use]
    pub fn body_motion(&self, state: &RunnerState, frame: &CageFrame<'_>) -> ActionMotion {
        let latest_first = || (0..state.running.len()).rev();
        ActionMotion {
            facing: latest_first().find_map(|index| self.facing_of(state, frame, index)),
            driven: latest_first().find_map(|index| self.driven_step_of(state, frame, index)),
            key_hold_brake_mps2: latest_first()
                .find_map(|index| Some((index, self.key_motion(state, frame, index)?)))
                .filter(|(_, keys)| KeyMotion::holds(keys))
                .map(|(index, keys)| {
                    if state.running[index]
                        .fragment
                        .eq_ignore_ascii_case(NAV_STOP_FRAGMENT)
                    {
                        NAV_STOP_HOLD_BRAKE_MPS2
                    } else {
                        keys.brake_mps2()
                    }
                }),
            ability_keys: latest_first()
                .filter(|index| state.running[*index].is_step())
                .find_map(|index| self.key_motion(state, frame, index))
                .and_then(moving_keys),
            hip_fire_keys: self.hip_fire_keys(state, frame),
        }
    }

    /// The key speed of the free move action's row while the bow's hip shot plays
    /// ([`ActionMotion::hip_fire_keys`]): the latest running action that is no ability step and
    /// whose key motion entry gives the keys a speed. The action list picks the row
    /// (`playeractions_nav.actionlist` `Nav`, `Bow_Hipfire_Movespeed`: `Speed` 2.25, `Accel` and
    /// `Decel` 25, under `Bow` and `IfFragmentPlaying Bow_Shoot_HipFire`). `None` while no
    /// `Bow_Shoot_HipFire` runs: the other rows of `Nav` keep the body's own pace.
    fn hip_fire_keys(&self, state: &RunnerState, frame: &CageFrame<'_>) -> Option<AbilityKeys> {
        if !state
            .running
            .iter()
            .any(|running| running.fragment.eq_ignore_ascii_case(BOW_HIP_FIRE_FRAGMENT))
        {
            return None;
        }
        (0..state.running.len())
            .rev()
            .filter(|index| !state.running[*index].is_step())
            .find_map(|index| self.key_motion(state, frame, index).and_then(moving_keys))
    }

    /// The key motion entry of running action `index` after the record `frame`
    /// ([`Self::motion_entry`]).
    fn key_motion(
        &self,
        state: &RunnerState,
        frame: &CageFrame<'_>,
        index: usize,
    ) -> Option<KeyMotion> {
        self.motion_entry(state, frame, index, |entry| match entry {
            BodyMotion::Keys(keys) => Some(*keys),
            _ => None,
        })
        .map(|(_, keys)| keys)
    }

    /// The first body motion activity of running action `index` whose branches hold after the
    /// record `frame`, and whose entry `pick` takes, with its place in the action: the entry is
    /// its first `<Conditional>` that holds, else its `<Default>`
    /// ([`nw_formats::mannequin::MotionActivity::case_in`]). The activities see the clips of
    /// this record ([`RunnerWorld::with_clips_now`]).
    fn motion_entry<T>(
        &self,
        state: &RunnerState,
        frame: &CageFrame<'_>,
        index: usize,
        pick: impl Fn(&BodyMotion) -> Option<T>,
    ) -> Option<(usize, T)> {
        let world = RunnerWorld::of(self, state, frame)
            .of_running(index)
            .with_clips_now();
        self.action(state.running[index].entry)
            .motion_activities
            .iter()
            .enumerate()
            .filter(|(_, activity)| activity.condition.holds_in(&world))
            .find_map(|(at, activity)| Some((at, pick(activity.case_in(&world)?)?)))
    }

    /// The facing of running action `index` after the record `frame` ([`BodyFacing`]): its
    /// `InputRelativeFacing` or `CameraRelativeFacing` entry. An `InputRelativeFacing` reads
    /// its inputs now: each named input is 1 when it is on (a virtual input when its condition
    /// holds), and the stick of `AnalogInputOverride="LeftAnalog"` takes their place when it is
    /// tilted (`FUN_142b29fd0`, Observed). A mount's entry (`UseMountTurnRate` 1 or 2) turns at
    /// the mount's rate, its game pad's rates while the record's game pad flag is on
    /// ([`crate::character::MountFacing`], `FUN_142b27320`, Observed). Not read: the closest
    /// target (`UseClosestTarget`, which no player facing entry sets) and the right stick (the
    /// record has none).
    fn facing_of(
        &self,
        state: &RunnerState,
        frame: &CageFrame<'_>,
        index: usize,
    ) -> Option<BodyFacing> {
        let world = RunnerWorld::of(self, state, frame)
            .of_running(index)
            .with_clips_now();
        let on = |input: &str| {
            let held = !input.is_empty()
                && self.virtual_input(input).map_or_else(
                    || world.input(input),
                    |condition| condition.holds_in(&world),
                );
            if held { 1.0 } else { 0.0 }
        };
        let running = &state.running[index];
        let (at, (turn_rate, exponential, aim)) =
            self.motion_entry(state, frame, index, |entry| match entry {
                BodyMotion::InputFacing(facing) => {
                    let keys = [
                        on(&facing.inputs.right) - on(&facing.inputs.left),
                        on(&facing.inputs.forward) - on(&facing.inputs.backward),
                    ];
                    let stick = frame
                        .stick
                        .filter(|_| facing.stick == AnalogStick::Left)
                        .filter(|stick| stick.iter().any(|axis| axis.abs() > STICK_DEADZONE));
                    let way = match stick {
                        Some([right, forward]) if facing.invert_stick => [-right, -forward],
                        Some(stick) => stick,
                        None => keys,
                    };
                    let length = way[0].hypot(way[1]);
                    let aim = FacingAim::Input {
                        way: if length > 0.0 {
                            [way[0] / length, way[1] / length]
                        } else {
                            [0.0; 2]
                        },
                        repeat_initial_input: facing.repeat_initial_input,
                        force_left_above_deg: facing.force_left_turn_above_deg,
                        turn_away_tolerance_deg: facing.turn_away_from_camera_tolerance_deg,
                        mount: (facing.mount_turn_rate >= MOUNT_TURN_RATE_ON).then(|| {
                            MountFacing {
                                gamepad: world.record_flag(GAMEPAD_FLAG_BIT),
                                reversed: facing.mount_turn_rate == MOUNT_TURN_RATE_REVERSIBLE
                                    && facing.backwards_mount,
                            }
                        }),
                    };
                    Some((facing.turn_rate, facing.exponential, aim))
                }
                BodyMotion::CameraFacing(facing) => {
                    let aim = FacingAim::Camera {
                        face_the_camera: facing.face_the_camera,
                        on_enter: facing.camera_dir_on_enter,
                    };
                    Some((facing.turn_rate, facing.exponential, aim))
                }
                _ => None,
            })?;
        Some(BodyFacing {
            turn_rate,
            exponential,
            aim,
            activity: (running.entry, running.installed_us, at),
        })
    }

    /// The clip motion of running action `index` in the record `frame` ([`DrivenStep`]): the
    /// root of its fragment entry ([`PlayerCage::fragment_roots`]) from the record's start to
    /// its end, times the `MotionMultiplier` of its `AnimationDrivenMotion` entry
    /// ([`CageRunner::motion_entry`]). Observed (`playeractions_dodge.actionlist`): the roll's
    /// translation entries hold on the `Dodge_Roll*_Translation` markers (0 to 567 ms), so the
    /// roll goes its root times the multiplier to 567 ms and its root alone after.
    ///
    /// An entry that reads the clip of another layer than the full-body one (`UseLayer`) gives
    /// the body no step and leaves it to the keys. Observed: the one such entry of the player
    /// grid is the running inventory's (`Inventory_UpperBody`, `UseLayer="4"`, multiplier 0
    /// while not idle; content table 25810808), and with the inventory open the client kept its
    /// forward key and ran (local live 2026-12-10 15:26:29 UTC, client trace counters 15057 to
    /// 15117). Ours stood the body for that entry, and the client was pulled back after the
    /// close (live 2026-12-12 19:44:23 UTC mounted, 19:44:43 UTC on foot).
    fn driven_step_of(
        &self,
        state: &RunnerState,
        frame: &CageFrame<'_>,
        index: usize,
    ) -> Option<DrivenStep> {
        let (_, row) = self.motion_entry(state, frame, index, |entry| match entry {
            BodyMotion::Driven(row) => Some(*row),
            _ => None,
        })?;
        if row.layer != i32::from(BODY_LAYER) {
            return None;
        }
        let keys = self
            .motion_entry(state, frame, index, |entry| {
                matches!(entry, BodyMotion::Keys(_)).then_some(())
            })
            .is_some();
        let keeps = row.inherit_velocity || row.inherit_xy_only;
        let root_only = !(keys || keeps);
        let kept = (keeps && !keys).then_some(KeptVelocity {
            max_mps: row.inherit_max_mps,
            reduce_initial_mps: row.reduce_initial_inherited_xy_mps,
            decel_mps2: [row.decel_mps2[0], row.decel_mps2[1]],
        });
        let running = &state.running[index];
        let tags = self.tag_state(&state.tags, &state.frame_tags_out, frame);
        let fragment = self.row(running.entry, &running.fragment, &tags, running.row)?;
        // A fragment entry with no root in the table has a clip whose root does not move (or a
        // hit, whose attack moves the body: [`crate::tracking::TrackedBody`]): a root-only
        // action stands the body, any other leaves it to the keys. The jump's sprint landings
        // leave it to the keys too ([`SPRINT_LANDING_FRAGMENTS`]).
        let Some(root) = self
            .fragment_roots
            .get(&(fragment.name.to_ascii_lowercase(), fragment.tags.clone()))
        else {
            let sprint_landing = SPRINT_LANDING_FRAGMENTS
                .iter()
                .any(|landing| landing.eq_ignore_ascii_case(&fragment.name));
            return (root_only && !sprint_landing).then_some(DrivenStep {
                local_m: [0.0; 2],
                back: false,
                root_only,
                fragment_start_us: running.fragment_us,
                kept: None,
                turn: None,
            });
        };
        let root = &self.cage.fragment_roots[*root];
        let motion = &root.motion;
        let since_ms = |clock_us: u64| {
            // A fragment's time is a few seconds.
            #[allow(clippy::cast_precision_loss)]
            let elapsed_us = clock_us.saturating_sub(running.fragment_us) as f32;
            elapsed_us / US_PER_MS_F32
        };
        let (from_ms, to_ms) = (since_ms(state.record_start_us), since_ms(state.clock_us));
        let turning = TURNING_CLIP_FRAGMENTS
            .iter()
            .any(|name| fragment.name.eq_ignore_ascii_case(name));
        // Inferred: once a turning clip's root has turned the body round, the root no longer
        // moves it and the stick or the keys do. Observed (retail, two traced runs of
        // 2026-12-14, five `Sprint_180_Turn` turns): the body slid on its old way for 6 records,
        // then ran the new way and reached its sprint speed 6 records later, while the root
        // (done turning at 267 ms) still went the old way to 300 ms and never passed 5.6 m/s.
        if turning
            && root
                .turned_ms()
                .is_some_and(|turned_ms| from_ms >= turned_ms)
        {
            return None;
        }
        let from = motion.offset_at(from_ms);
        let to = motion.offset_at(to_ms);
        // Inferred: the root's yaw turns the body times the entry's `RotationMultiplier`, as its
        // place moves it times its `MotionMultiplier`.
        let turn = (turning && !root.yaws_rad.is_empty()).then(|| {
            let from_rad = root.yaw_at(from_ms) * row.rotation_multiplier;
            ClipTurn {
                from_rad,
                by_rad: root.yaw_at(to_ms) * row.rotation_multiplier - from_rad,
            }
        });
        Some(DrivenStep {
            local_m: [
                (to[0] - from[0]) * row.motion_multiplier,
                (to[1] - from[1]) * row.motion_multiplier,
            ],
            back: tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case(BACK_NAV_TAG)),
            root_only,
            fragment_start_us: running.fragment_us,
            kept,
            turn,
        })
    }

    /// The slide of the `Sprint_*_180` turn clip ([`crate::character::Sprint180Root`]): the
    /// root of the untagged `Sprint_LeftToRight_180` fragment entry
    /// ([`PlayerCage::fragment_roots`]); every weapon's entry of both turn clips slides the same
    /// (content table, build 25810808).
    #[must_use]
    pub fn sprint_180_root(&self) -> Option<crate::character::Sprint180Root> {
        let root = self
            .fragment_roots
            .get(&(SPRINT_180_TURN_FRAGMENT.to_ascii_lowercase(), Vec::new()))?;
        crate::character::Sprint180Root::of(&self.cage.fragment_roots[*root].motion)
    }

    /// Whether player setting `name` is on in settings mask `settings`: the bit of its place in
    /// the lists' setting names (`IfPlayerSetting`, `FUN_142c46d70`); false for a name the lists
    /// do not hold.
    #[must_use]
    pub fn setting_on(&self, settings: u32, name: &str) -> bool {
        self.cage
            .player_settings
            .iter()
            .position(|own| own.eq_ignore_ascii_case(name))
            .is_some_and(|bit| settings >> bit & 1 == 1)
    }

    /// The names of the actions that run in `state`, with their fragments, scopes and the
    /// runner time their fragments started, in start order (for logs and checks); an ability
    /// step ([`Running::is_step`]) has the mark [`STEP_MARK`] before its name.
    #[must_use]
    pub fn running(&self, state: &RunnerState) -> Vec<String> {
        state
            .running
            .iter()
            .map(|running| {
                format!(
                    "{}{}:{}[{}]@{}",
                    if running.is_step() { STEP_MARK } else { "" },
                    self.action(running.entry).name,
                    running.fragment,
                    running.scopes.join(","),
                    clock_ms(running.fragment_us)
                )
            })
            .collect()
    }

    /// An action named `action` (any case, in any list) runs in `state`.
    #[must_use]
    pub fn runs(&self, state: &RunnerState, action: &str) -> bool {
        state
            .running
            .iter()
            .any(|running| self.action(running.entry).name.eq_ignore_ascii_case(action))
    }

    /// The parts of the activation of the action named `action` (any case) that do not hold in
    /// `state` and `frame`, as text (for logs and checks); `None` when no action has that name.
    #[must_use]
    pub fn explain(
        &self,
        state: &RunnerState,
        frame: &CageFrame<'_>,
        action: &str,
    ) -> Option<String> {
        let entry = (0..self.order.len())
            .find(|entry| self.action(*entry).name.eq_ignore_ascii_case(action))?;
        let world = RunnerWorld::of(self, state, frame);
        let mut failing = Vec::new();
        if let Some(condition) = &self.action(entry).activation {
            failing_parts(condition, &world, &mut failing);
        }
        Some(failing.join("; "))
    }

    /// Starts `entry` at once: the running actions on its fragment's scopes (every action for a
    /// fragment on no scope) and a running `entry` stop, it is installed and the activities
    /// come on. The index of its running action.
    fn force_start(&self, state: &mut RunnerState, frame: &CageFrame<'_>, entry: usize) -> usize {
        let tags = self.tag_state(&state.tags, &state.frame_tags_out, frame);
        let fragment = self.start_fragment(entry, &RunnerWorld::of(self, state, frame));
        let scopes = self
            .row(entry, &fragment.played, &tags, None)
            .map(|row| row.scopes.clone())
            .unwrap_or_default();
        let stops: Vec<usize> = state
            .running
            .iter()
            .enumerate()
            .filter(|(_, running)| {
                running.entry == entry
                    || scopes.is_empty()
                    || running.scopes.iter().any(|scope| scopes.contains(scope))
            })
            .map(|(index, _)| index)
            .collect();
        for index in stops.into_iter().rev() {
            self.stop(state, frame, index);
        }
        self.install(state, frame, entry, fragment, scopes);
        let index = state.running.len() - 1;
        self.activities(state, frame);
        index
    }

    /// Takes the client's proposal of sequence `sequence` (counted from 0; the record's row 1)
    /// where the grid's own rules allow it, and gives the layers that play then; `None` when a
    /// running action plays its fragment already or the rules refuse it. The client runs its
    /// own walk of the action lists each frame, with the exact frame times and its own input
    /// clears; a walk the server runs alone misses it by a frame or two at times, and each miss
    /// pulls the client back (an outside note, 2026-12-07: a server that takes the client's
    /// action when the rules allow it; live 2026-12-08, the user saw restarts and rubber bands).
    /// The rules ([`Condition::inputs_may_make_hold`]): the client's input and frame time count
    /// as the client sent them; the tags, the cooldowns, the mana, the engine tests, the
    /// weapon's lists and the grid's transition rules must allow the step. Two ways, in order:
    /// - a step of a running action: a transition clip of its fragment leads to the fragment,
    ///   on now or within [`PROPOSAL_LEAD_MS`], and its condition can hold; also through an
    ///   action whose clip on from its start leads on to the fragment and can hold in that
    ///   record ([`Self::steps_on_at_start_to`]);
    /// - a new action of a list on for the weapon: it plays the fragment (its own or a fragment
    ///   case), its activation can hold and the grid lets it start.
    ///
    /// The step is taken only when the server then plays sequence `sequence` itself, with its
    /// own tags: live 2026-12-08 record 4282, the client's greatsword idle `1135` came while the
    /// server held the hatchet.
    pub fn follow_proposal(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        sequence: u32,
    ) -> Option<Vec<LayerPlay>> {
        let fragment = self.slayer.fragment_name(sequence)?;
        if state
            .running
            .iter()
            .any(|running| running.fragment.eq_ignore_ascii_case(fragment))
        {
            return None;
        }
        let mut trial = state.clone();
        let index = match self.proposed_step(&trial, frame, fragment)? {
            ProposedStep::Fragment { index, scopes } => {
                self.switch_fragment(&mut trial, index, fragment.to_owned(), scopes);
                index
            }
            ProposedStep::Action { stops, entry } => {
                if let Some(index) = stops {
                    self.stop(&mut trial, frame, index);
                }
                self.force_start(&mut trial, frame, entry)
            }
            ProposedStep::Through { stops, through } => {
                self.stop(&mut trial, frame, stops);
                let started = self.force_start(&mut trial, frame, through);
                self.activities(&mut trial, frame);
                let ProposedStep::Action {
                    stops: Some(from),
                    entry,
                } = self.proposed_step(&trial, frame, fragment)?
                else {
                    return None;
                };
                if from != started {
                    return None;
                }
                self.stop(&mut trial, frame, from);
                self.force_start(&mut trial, frame, entry)
            }
        };
        if !trial.running[index].fragment.eq_ignore_ascii_case(fragment) {
            self.apply_fragment_case(&mut trial, index, fragment.to_owned());
        }
        self.activities(&mut trial, frame);
        let plays = self.layers(&mut trial, frame);
        plays
            .iter()
            .any(|play| play.sequence == Some(sequence))
            .then(|| {
                *state = trial;
                plays
            })
    }

    /// The step that plays proposed fragment `fragment` where the rules allow it
    /// ([`Self::follow_proposal`]); `None` when they allow none.
    fn proposed_step(
        &self,
        state: &RunnerState,
        frame: &CageFrame<'_>,
        fragment: &str,
    ) -> Option<ProposedStep> {
        let tags = self.tag_state(&state.tags, &state.frame_tags_out, frame);
        for (index, running) in state.running.iter().enumerate() {
            let Some(row) = self.row(running.entry, &running.fragment, &tags, running.row) else {
                continue;
            };
            let elapsed = running.fragment_elapsed_ms(state.clock_us);
            // A transition clip's condition sees this record's clips ([`RunnerWorld::clips_us`]).
            let world = RunnerWorld::of(self, state, frame)
                .of_running(index)
                .with_clips_now();
            for transition in &row.transitions {
                let near = transition.on_at(elapsed)
                    || transition.on_at(elapsed.saturating_add(PROPOSAL_LEAD_MS));
                let allowed = near
                    && transition
                        .input
                        .as_ref()
                        .is_none_or(|input| world.input_may_hold(input))
                    && transition
                        .condition
                        .as_ref()
                        .is_none_or(|condition| condition.inputs_may_make_hold(&world));
                if !allowed {
                    continue;
                }
                match &transition.to {
                    TransitionTo::Fragment(to) if to.eq_ignore_ascii_case(fragment) => {
                        return Some(ProposedStep::Fragment {
                            index,
                            scopes: self
                                .row(running.entry, to, &tags, None)
                                .map_or_else(|| running.scopes.clone(), |row| row.scopes.clone()),
                        });
                    }
                    TransitionTo::Action(name) => {
                        let target =
                            self.transition_target(running.entry, name, &frame.weapon_classes);
                        if let Some(entry) =
                            target.filter(|entry| self.plays_fragment(*entry, fragment))
                        {
                            return Some(ProposedStep::Action {
                                stops: Some(index),
                                entry,
                            });
                        }
                        if let Some(through) = target.filter(|through| {
                            self.steps_on_at_start_to(
                                *through,
                                fragment,
                                &tags,
                                &frame.weapon_classes,
                            )
                        }) {
                            return Some(ProposedStep::Through {
                                stops: index,
                                through,
                            });
                        }
                    }
                    TransitionTo::Fragment(_) => {}
                }
            }
        }
        let world = RunnerWorld::of(self, state, frame);
        (0..self.order.len())
            .find(|entry| {
                self.plays_fragment(*entry, fragment)
                    && self.list_on(self.order[*entry].list, &frame.weapon_classes)
                    && !state.running.iter().any(|running| running.entry == *entry)
                    && self
                        .action(*entry)
                        .activation
                        .as_ref()
                        .is_some_and(|condition| condition.inputs_may_make_hold(&world))
                    && self.grid_lets(state, frame, *entry)
            })
            .map(|entry| ProposedStep::Action { stops: None, entry })
    }

    /// Whether a transition clip of the own fragment of `entry` (for the tag state `tags`) that
    /// is on from the fragment's start leads to an action that plays `fragment`: the step to
    /// `entry` goes on to `fragment` in its own record when that clip's condition holds
    /// ([`ProposedStep::Through`]). The sword's light chain goes through its charge starts so:
    /// `Attack_Primary_Strike3` to `Attack_Start_Charge`, whose clip to `Attack_Primary_C1` is
    /// on from 0 to 333 ms while the key is neither pressed nor held.
    ///
    /// Observed (retail newchar 2026-09-18, own ledger, `seqmine-2026-11-17/attackseq3`): with
    /// the key let go, the client's row 1 named the next light and the server's own state
    /// started that light in the same record, with no charge start before it: sword records
    /// 1742 (`484`), 1785 (`463`), 1925, 1939, 2146, 2179, 2482, 2499 and 2542, great sword
    /// 5269 (`486`), 5341, 7588 (`494`), 7638, 7660, 11849 and 11896. Observed (client trace
    /// 2026-12-11 21:06:03.472, layer 0): the client played `Attack_Start_Charge` (`1594`) and
    /// `Attack_Primary` (`472`) in one frame. Live 2026-12-11, record 52527: the runner, in
    /// step with the client's `Attack_Primary_Strike2` since 52514, refused the client's
    /// `Attack_Primary_Strike3` (`495`), started `Attack_Start_Charge_C3` at the next press
    /// (52528) and the light at its release (52530); behind the client, it refused each next
    /// proposal as too early and fell 2 records further behind at each light (24 by 52706).
    fn steps_on_at_start_to(
        &self,
        entry: usize,
        fragment: &str,
        tags: &[&str],
        weapon_classes: &[String],
    ) -> bool {
        self.row(entry, &self.action(entry).fragment, tags, None)
            .is_some_and(|row| {
                row.transitions.iter().any(|transition| {
                    transition.on_at(0)
                        && matches!(&transition.to, TransitionTo::Action(name)
                            if self
                                .transition_target(entry, name, weapon_classes)
                                .is_some_and(|next| self.plays_fragment(next, fragment)))
                })
            })
    }

    /// Whether `entry` plays fragment `fragment` (any case): its own or one of its fragment
    /// cases.
    fn plays_fragment(&self, entry: usize, fragment: &str) -> bool {
        let action = self.action(entry);
        action.fragment.eq_ignore_ascii_case(fragment)
            || action
                .fragment_cases
                .iter()
                .any(|case| case.fragment.eq_ignore_ascii_case(fragment))
    }

    /// The fragment `entry` starts with in `world`: its own fragment, or the fragment a tag
    /// source it takes tags from as it starts gives ([`CageWorld::source_fragment`]: a
    /// gatherable's `GatheringFragment`), in the slayer state of its own. A fragment case plays
    /// in place of its own once it is installed ([`CageRunner::change_to_fragment_case`]).
    /// Observed (`combat/fragment-states.json`, the retail starts of each fragment by state):
    /// `Emote_Pondering` in the gather's state 8 in 31 of 31 starts, `Interact_BlacksmithLoop`
    /// in 32 of 32, `Emote_Wings` in 95 of 103 (the rest in the emote state 28).
    ///
    /// An action with a `PlayerEmoteController` plays the fragment of the record's emote
    /// ([`StateCase::EmoteController`]) when its list has a row of it, as the client's controller
    /// gives the action the emote's fragment only when the action's fragment table holds it
    /// (`FUN_142b495f0`). Observed (retail capture `Emotes`): each of 145 emote starts put the
    /// own layer in the emote state 28 (the state of the action's own `Emote_Wave`) with an
    /// `Emote_` sequence; in each of the 127 starts with input records it was the sequence of the
    /// fragment of the record's emote (`Emote_SwingDance_1` for `Emote_DanceSwing1`).
    fn start_fragment(&self, entry: usize, world: &RunnerWorld<'_>) -> StartFragment {
        let action = self.action(entry);
        let own = action.fragment.clone();
        let from_source = action
            .state_activities
            .iter()
            .filter(|activity| activity.condition.holds_in(world))
            .filter_map(|activity| activity.case_in(world))
            .find_map(|case| match case {
                StateCase::SourceTags {
                    source,
                    on_enter: TagChange::Set,
                    ..
                } => world.frame.engine.source_fragment(source),
                StateCase::EmoteController => world
                    .frame
                    .engine
                    .emote()
                    .and_then(|emote| emote.fragment)
                    .filter(|fragment| self.row(entry, fragment, &[], None).is_some()),
                _ => None,
            });
        let from_jump = jump_landings(world.state.jump_hold.landing_from())
            .find(|(landing, _)| landing.eq_ignore_ascii_case(&own))
            .map(|(_, landed)| *landed)
            .filter(|landed| self.row(entry, landed, &[], None).is_some())
            .map(str::to_owned);
        StartFragment {
            played: from_source.or(from_jump).unwrap_or_else(|| own.clone()),
            state: own,
        }
    }

    /// Installs `entry` with `fragment` on `scopes` at the runner time: it waits no more, it
    /// clears the active move it clears as it starts, and it starts
    /// ([`AbilityEffect::Started`]).
    fn install(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        entry: usize,
        fragment: StartFragment,
        scopes: Vec<String>,
    ) {
        let action = self.action(entry);
        let uses_ability = action
            .ability
            .as_ref()
            .is_some_and(|ability| ability.uses_ability(&RunnerWorld::of(self, state, frame)));
        state.pending.retain(|(own, _)| *own != entry);
        let from = state
            .handed_on
            .iter()
            .find(|(to, _)| *to == entry)
            .map(|(_, from)| self.order[*from]);
        Self::clear_move(state, action, |clear| clear.on_enter);
        if let Some(ability) = &action.ability {
            state.new_use |= ability.move_name.is_some();
        }
        let fragment_step = Self::fragment_cooldowns(action, &fragment.played)
            .next()
            .is_some();
        // An action a transition clip asked for plays in the asking action's layer and state
        // when retail never started its fragment (no row in the table). Observed (live
        // 2026-12-09 02:07:38 UTC, patched client trace): `Musket_ShootersStance_Ready` went on
        // to `Musket_ShootersStance_Aim_SubState`, the client played
        // `Ability_Musket_ShootersStance_Aim` on layer 1 while ours sent no upper-body action,
        // and each own state took the client over (the jerky stance). Retail (own ability
        // rows, `combat/player-sequences.json`, 21 uses): the stance's second slot changed only
        // its sequence, from the ready's to the aim's, 267 ms after the start.
        let case_state = state
            .handed_states
            .iter()
            .find(|(to, _)| *to == entry)
            .map(|&(_, layer_state)| layer_state)
            .filter(|_| self.states.of(played_fragment(&fragment.state)).is_none());
        let clip_us = state
            .handed_clips_us
            .iter()
            .find(|(to, _)| *to == entry)
            .map_or(state.record_start_us, |&(_, clip_us)| clip_us);
        // The jump stops the aim it starts from: the aim is running or stopped in this record,
        // or a reload after an aimed shot still aims down the sights (on, or taken out by the
        // exits of the actions this install stopped).
        let aims_down_sights = state
            .tags
            .iter()
            .chain(
                state
                    .interrupted_exits
                    .iter()
                    .filter(|exit| exit.installer == entry)
                    .flat_map(|exit| &exit.removed),
            )
            .any(|tag| tag.eq_ignore_ascii_case(AIM_DOWN_SIGHTS_TAG));
        let strafe_jump = played_fragment(&fragment.played) == JUMP_V2_FRAGMENT
            && (aims_down_sights
                || state
                    .running
                    .iter()
                    .map(|running| running.entry)
                    .chain(state.exiting.iter().copied())
                    .any(|entry| self.has_alias(entry, AIM_ALIAS)));
        state.running.push(Running {
            entry,
            installed_us: state.clock_us,
            fragment: fragment.played,
            state_fragment: fragment.state,
            case_state,
            fragment_us: clip_us,
            layer_start_us: state.record_start_us,
            fragment_end: FragmentEnd::Passed,
            row: None,
            sequence: None,
            from_jump: state.jump_hold.landing_from(),
            strafe_jump,
            late_exit: None,
            scopes,
            tags_on: vec![None; action.tag_activities.len()],
            states_on: vec![None; action.state_activities.len()],
            clears_on: vec![false; action.group_clears.len()],
            ability_step: uses_ability || from.is_some(),
            fragment_step,
            casts_on: vec![false; action.casts.len()],
            cooldowns_on: vec![
                false;
                action
                    .ability
                    .as_ref()
                    .map_or(0, |ability| ability.cooldowns.len())
            ],
            clips_ms: None,
            charge_taken: false,
            buffered: Vec::new(),
            buffered_exit: None,
        });
        let index = state.running.len() - 1;
        self.change_to_fragment_case(state, frame, index);
        self.keep_handed_layer_start(state, clip_us);
        state.ability_effects.push(AbilityEffect::Started {
            action: self.order[entry],
            from,
        });
        self.cooldown_activities(state, frame, index);
    }

    /// The cooldown activities of the running action at `index` ([`AbilityUse::cooldowns`])
    /// that come on or go off as their branches come to hold or stop holding start their
    /// cooldowns ([`AbilityEffect::Cooldown`]); the record's later walks read them
    /// ([`RunnerState::cooldowns_started`]). An action's first ones come on as it installs, so
    /// the walks after its start in the record read them, as they read its start. Before, every
    /// cooldown of an action started as it started whatever its branch: a Power Shot load
    /// (`Musket_PowerShot_Upperbody`) started the table's Power Shot and Powder Burn cooldowns
    /// and `PowerShotActive` the Power Shot one again in the same record (live 2026-12-13, 04:40:08
    /// UTC, four loads), where the load's own is endless until the shot's marker
    /// (`DisableChargedShot`) starts the table's, and Powder Burn's starts only on a loaded Powder
    /// Burn.
    fn cooldown_activities(&self, state: &mut RunnerState, frame: &CageFrame<'_>, index: usize) {
        let action = self.action(state.running[index].entry);
        let Some(ability) = &action.ability else {
            return;
        };
        let cooldowns_now: Vec<bool> = {
            let world = RunnerWorld::of(self, state, frame)
                .of_running(index)
                .with_clips_now();
            ability
                .cooldowns
                .iter()
                .map(|cooldown| cooldown.condition.holds_in(&world))
                .collect()
        };
        let before = std::mem::replace(
            &mut state.running[index].cooldowns_on,
            cooldowns_now.clone(),
        );
        let at = self.order[state.running[index].entry];
        for ((cooldown, was), now) in ability.cooldowns.iter().zip(&before).zip(&cooldowns_now) {
            let start = match (was, now) {
                (false, true) => cooldown.on_enter,
                (true, false) => cooldown.on_exit,
                _ => continue,
            };
            Self::start_cooldown(state, at, cooldown, start);
        }
    }

    /// Cooldown activity `cooldown` of action `at` starts its cooldown as `start` says.
    fn start_cooldown(
        state: &mut RunnerState,
        at: ActionRef,
        cooldown: &CooldownActivity,
        start: CooldownStart,
    ) {
        let Some(length) = cooldown.length(start) else {
            return;
        };
        state
            .cooldowns_started
            .push((cooldown.ability.clone(), length));
        state.ability_effects.push(AbilityEffect::Cooldown {
            action: at,
            ability: cooldown.ability.clone(),
            length,
        });
    }

    /// The cooldown activities of the running action of entry `entry`, which ends or
    /// reinstalls in place, that are on (`cooldowns_on`) go off (their `OnExit`); with
    /// `only_resets`, only those that a reinstall ends.
    fn cooldowns_off(
        &self,
        state: &mut RunnerState,
        entry: usize,
        cooldowns_on: &mut [bool],
        only_resets: bool,
    ) {
        let Some(ability) = &self.action(entry).ability else {
            return;
        };
        let at = self.order[entry];
        for (cooldown, on) in ability.cooldowns.iter().zip(cooldowns_on) {
            if *on && (cooldown.resets || !only_resets) {
                *on = false;
                Self::start_cooldown(state, at, cooldown, cooldown.on_exit);
            }
        }
    }

    /// The first fragment case (`ChangeActionFragment`) of the running action at `index` that
    /// holds plays in place of its own fragment, in that fragment's slayer state; a tag
    /// source's fragment plays on ([`CageRunner::start_fragment`]). The client tests the cases
    /// with the action installed at its fragment's time 0, so a case reads the markers of the
    /// action's own fragment. Observed (client trace, live 2026-12-07): with a light load
    /// `Dodge` plays `Dodge_Roll_Fast` at once, with no `Dodge_Roll` before it, and its case
    /// holds only with `ApplyAlignRotation`, a marker of `Dodge_Roll` from 0 to 67 ms; the
    /// runner that tested the cases before the install played `Dodge_Roll` for every load.
    fn change_to_fragment_case(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        index: usize,
    ) {
        let action = self.action(state.running[index].entry);
        let world = RunnerWorld::of(self, state, frame).of_running(index);
        let Some(fragment) = action
            .fragment_cases
            .iter()
            .find(|case| case.condition.holds_in(&world))
            .map(|case| case.fragment.clone())
        else {
            return;
        };
        self.apply_fragment_case(state, index, fragment);
    }

    /// The running action at `index` plays its fragment case `fragment`, in the slayer state
    /// it plays in when retail played `fragment` there too, else in that fragment's own state;
    /// a tag source's fragment plays on ([`CageRunner::start_fragment`]). Observed (live
    /// 2026-12-08, quest talk): `CommittedInteraction` plays its case `Idle` for
    /// `IsRequestingInteraction OpenConversation`, and the client kept state 23 (its own
    /// fragment's) where `Idle` alone plays in 30; each E press of the talk was then a take-over
    /// that replayed the press. The census has `Idle` in state 23 in 1,773 starts.
    fn apply_fragment_case(&self, state: &mut RunnerState, index: usize, fragment: String) {
        let action = self.action(state.running[index].entry);
        let running = &mut state.running[index];
        let kept = self
            .slayer_state(running)
            .filter(|&(layer, state)| self.states.plays_in(&fragment, layer, state));
        if running.fragment == running.state_fragment {
            running.fragment_step = Self::fragment_cooldowns(action, &fragment).next().is_some();
            running.fragment.clone_from(&fragment);
        }
        running.state_fragment = fragment;
        running.case_state = kept;
    }

    /// The layer and state `running` plays in: the one its fragment case keeps, else its state
    /// fragment's, else its action's own fragment's ([`Running::case_state`],
    /// [`FragmentStates::of`], [`played_fragment`]). Observed (live 2026-12-08 11:39 UTC, records
    /// 1098 to 1160): `GreatAxe_Whirlwind` went on with `Ability_GreatAxe_Whirlwind_Exit_Short`,
    /// a fragment with no row in the table (no retail start of its own sequences); the client
    /// kept the action's state 7 (`Ability_GreatAxe_Whirlwind`'s) while ours sent no first layer.
    fn slayer_state(&self, running: &Running) -> Option<(u8, u8)> {
        running
            .case_state
            .or_else(|| self.states.of(played_fragment(&running.state_fragment)))
            .or_else(|| {
                self.states
                    .of(played_fragment(&self.action(running.entry).fragment))
            })
    }

    /// Stops the running action at `index`: it clears the active move it clears as it stops,
    /// its activities that are on go off, and it is exiting in this record
    /// ([`AbilityEffect::Stopped`]). Gives the tag changes of its exit, in their order.
    fn stop(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        index: usize,
    ) -> Vec<(String, TagChange)> {
        let old = state.running.remove(index);
        state.exiting.push(old.entry);
        state.ended_us.insert(old.entry, state.clock_us);
        Self::clear_move(state, self.action(old.entry), |clear| clear.on_exit);
        let tag_changes = self.end_activities(state, frame, &old);
        state
            .ability_effects
            .push(AbilityEffect::Stopped(self.order[old.entry]));
        tag_changes
    }

    /// The active move names its ability no more when `action` clears that ability's move at the
    /// step `at` picks (its start or its stop: `ClearActiveAbilityMoveInput`).
    fn clear_move(state: &mut RunnerState, action: &ListAction, at: impl Fn(&MoveClear) -> bool) {
        if let Some(active) = state.active_move.as_mut()
            && action
                .move_clears
                .iter()
                .any(|clear| at(clear) && lowercase_crc32(&clear.ability) == active.ability)
        {
            active.cleared = true;
        }
    }

    /// The list of `list` is on for a weapon with the item classes `weapon_classes`: it names
    /// none of them (it runs with any weapon) or one of them (any case).
    fn list_on(&self, list: usize, weapon_classes: &[String]) -> bool {
        let classes = &self.cage.lists[list].list.weapon_classes;
        classes.is_empty()
            || classes.iter().any(|class| {
                weapon_classes
                    .iter()
                    .any(|own| own.eq_ignore_ascii_case(class))
            })
    }

    /// The lists on for a weapon with the item classes `weapon_classes` ([`Self::list_on`]), in
    /// grid order.
    pub fn lists_on<'a>(
        &'a self,
        weapon_classes: &'a [String],
    ) -> impl Iterator<Item = &'a AbilityList> + 'a {
        (0..self.cage.lists.len())
            .filter(move |list| self.list_on(*list, weapon_classes))
            .map(|list| &self.cage.lists[list].list)
    }

    /// The ability a press of a key whose mapped abilities are `mapped` (CRC-32 of lowercase
    /// ids, over every weapon tree) starts with a weapon of the item classes `weapon_classes`:
    /// the first that an action of a list on for the weapon uses (`AbilityUse MoveName`).
    pub fn key_ability(&self, weapon_classes: &[String], mapped: &[u32]) -> Option<u32> {
        mapped.iter().copied().find(|crc| {
            self.lists_on(weapon_classes)
                .flat_map(|list| &list.actions)
                .filter_map(|action| action.ability.as_ref()?.move_name.as_deref())
                .any(|name| lowercase_crc32(name) == *crc)
        })
    }

    /// The mana of cost `id` (`ManaCosts_Player`, any case): each list holds the rows its
    /// actions and fragment entries name, from the one table.
    #[must_use]
    pub fn mana_cost(&self, id: &str) -> Option<f32> {
        self.cage
            .lists
            .iter()
            .find_map(|cage| cage.list.mana_cost(id))
    }

    /// The cooldown time of ability `id` (`Cooldowns_Player`, any case), ms: each list holds the
    /// rows its actions and fragment entries name, from the one table.
    #[must_use]
    pub fn cooldown_ms(&self, id: &str) -> Option<u64> {
        self.cage
            .lists
            .iter()
            .find_map(|cage| cage.list.cooldown_ms(id))
    }

    /// The ability keys of the record `frame`: the press of a key that starts an ability
    /// ([`Self::key_ability`]) makes that ability the active move from this record on; while the
    /// active move's key stays down its hold counts one record more, and a record without it
    /// ends the count.
    fn read_ability_keys(&self, state: &mut RunnerState, frame: &CageFrame<'_>) {
        let key_on = |names: &[&str]| {
            names.iter().position(|name| {
                frame
                    .inputs
                    .iter()
                    .any(|own| own.eq_ignore_ascii_case(name))
            })
        };
        let held = key_on(&ABILITY_HOLD_INPUTS);
        if let Some(key) = key_on(&ABILITY_PRESS_INPUTS)
            && let Some(ability) = frame
                .key_abilities
                .get(key)
                .and_then(|mapped| self.key_ability(&frame.weapon_classes, mapped))
        {
            state.active_move = Some(ActiveMove {
                key,
                ability,
                record: state.records,
                held: 1,
                cleared: false,
            });
        } else if let Some(active) = state.active_move.as_mut() {
            active.held = if held == Some(active.key) {
                active.held.saturating_add(1)
            } else {
                0
            };
        }
    }

    /// The running action at `index` goes on with `fragment` on `scopes` from the runner time:
    /// its clips and its buffered transitions start again with it ([`AbilityEffect::Fragment`]).
    /// Its layer start moves when the switch changes its layer state or plays its fragment
    /// again. Observed (retail captures, 2026-12-09): a step to another fragment in one state
    /// kept the layer start in 1,283 of 1,283 matched steps (`Reload_Start` to `Reload_Finish`
    /// 896 of 896); the live client kept it where ours sent a new one (2026-12-09 17:07 UTC,
    /// records 9636 and 10193, `Firearm_Reload_Finish_UpperBody`). Observed (patched client
    /// trace, live 2026-12-10 01:02:36 UTC, record 5664): the bow's hip shot played itself
    /// again through its own transition clip and the client started its upper layer anew in
    /// that record; ours kept the old start, and the client replayed the old shot (the rapid
    /// twitch and sound). Retail (`seqmine-2026-11-17/attackseq3`): 1,471 upper-layer steps
    /// kept the state and sequence with a new start.
    fn switch_fragment(
        &self,
        state: &mut RunnerState,
        index: usize,
        fragment: String,
        scopes: Vec<String>,
    ) {
        let started_us = state.record_start_us;
        let state_before = self.slayer_state(&state.running[index]);
        let plays_again = state.running[index].fragment == fragment;
        let running = &mut state.running[index];
        running.state_fragment.clone_from(&fragment);
        running.case_state = None;
        running.fragment_step = Self::fragment_cooldowns(self.action(running.entry), &fragment)
            .next()
            .is_some();
        running.fragment = fragment;
        running.fragment_us = started_us;
        if plays_again || self.slayer_state(running) != state_before {
            running.layer_start_us = started_us;
        }
        running.fragment_end = FragmentEnd::Passed;
        running.row = None;
        running.sequence = None;
        running.late_exit = None;
        running.scopes = scopes;
        running.clips_ms = None;
        running.buffered.clear();
        running.buffered_exit = None;
        let action = self.order[running.entry];
        state.ability_effects.push(AbilityEffect::Fragment(action));
    }

    /// The cooldowns that fragment `fragment` of `action` starts as it starts to play
    /// ([`AbilityUse::cooldowns_of_fragment`]).
    fn fragment_cooldowns<'a>(
        action: &'a ListAction,
        fragment: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        action
            .ability
            .iter()
            .flat_map(move |ability| ability.cooldowns_of_fragment(fragment))
    }

    /// Entry `entry` waits to start from this record on, unless it waits already.
    fn wait(state: &mut RunnerState, entry: usize) {
        if !state.pending.iter().any(|(own, _)| *own == entry) {
            state.pending.push((entry, state.clock_us));
        }
    }

    /// Reads one input record of the player whose runner state is `state`; the layers that play
    /// after it.
    pub fn step(&self, state: &mut RunnerState, frame: &CageFrame<'_>) -> Vec<LayerPlay> {
        state.record_start_us = state.clock_us;
        state.clock_us = state.clock_us.saturating_add(frame.frame_us);
        // An ended request holds only while the records name it ([`EMOTE_ENABLED_TEST`]).
        if state.emote_ended != frame.engine.emote().map(|emote| emote.id) {
            state.emote_ended = None;
        }
        let (inputs, held_virtual) = list_inputs(&frame.inputs);
        let pressed = !held_virtual
            && inputs
                .iter()
                .any(|input| input.eq_ignore_ascii_case(ATTACK_VIRTUAL_INPUT));
        if pressed {
            state.press_us = Some(state.record_start_us);
        }
        state.history.push_front(inputs);
        state.history.truncate(INPUT_HISTORY_RECORDS);
        state.held_virtual.push_front(held_virtual);
        state.held_virtual.truncate(INPUT_HISTORY_RECORDS);
        state.records = state.records.saturating_add(1);
        state.handed_on.clear();
        state.handed_states.clear();
        state.handed_clips_us.clear();
        state.interrupted_exits.clear();
        state.reset_exits.clear();
        state.exit_tag_changes.clear();
        self.read_ability_keys(state, frame);
        state.kept = std::mem::take(&mut state.wishes);
        state.exiting.clear();
        // Only a kept wish waits on from the record before (Inferred: the queue is built again
        // each record, findings 6.2).
        let kept = state.kept.clone();
        state.pending.retain(|(entry, _)| kept.contains(entry));
        for entry in kept {
            Self::wait(state, entry);
        }
        let first_hand = state.frame_drawn.is_none();
        if first_hand {
            Self::follow_frame_hand(state, frame);
        }
        state.cooldowns_started.clear();
        Self::drop_earlier_weapon_tags(state, frame);
        state.frame_tags_out.follow(&frame.tags);
        state.new_use = false;
        self.play_out_tails(state, frame);
        state.body_held = None;
        let (mut asked, mut finished) = self.go_on(state, frame, GoOn::Every);
        self.note_sprint_stop(state, frame);
        for _ in 0..RECORD_WALKS {
            let queue = self.queue(state, frame, &asked, &finished);
            let started = self.start(state, frame, &queue, &asked);
            state.end_exits = None;
            let tags_before = state.tags.clone();
            // A walk that started an action already ran the activities after its pass
            // ([`CageRunner::start`]); the next walk's queue reads their tags before they run
            // again. Observed (VM 2026-12-10 14:48:18, record 13986, and 14:37:54, record 5618):
            // `MountActive` sets `OneTimeScriptDone` while `Mount` is off and sets `Mount` in
            // the same pass (`playeractions_mount.actionlist`); a second run in that walk read
            // `Mount` on and took `OneTimeScriptDone` off, so `MountMountUp`, which needs it,
            // never started, and a rider at rest kept the foot `Idle` (`1080`) for the ride.
            // The client played the mount-up (`2373`) in that record.
            if !started {
                self.activities(state, frame);
            }
            if !started && state.tags == tags_before {
                break;
            }
            asked.clear();
            finished.clone_from(&state.exiting);
            if started {
                let (asked_now, ended_now) = self.go_on(state, frame, GoOn::InstalledNow);
                asked.extend(asked_now);
                finished.extend(ended_now);
            }
        }
        self.stop_played_out(state, frame);
        state.damage = None;
        if !first_hand {
            Self::follow_frame_hand_after_walk(state, frame);
        }
        Self::note_hand_change(state, frame);
        self.layers(state, frame)
    }

    /// The sheathed slots take the main hand of `frame` ([`CageFrame::drawn`],
    /// [`CageFrame::active_slot`]).
    fn follow_frame_hand(state: &mut RunnerState, frame: &CageFrame<'_>) {
        state.frame_drawn = Some(frame.drawn);
        state.frame_active_slot = Some(frame.active_slot);
        state.active_slot = frame.active_slot;
        state
            .sheathed
            .retain(|slot| !MAIN_HAND_SLOTS.contains(&slot.as_str()) && slot != OFF_HAND);
        for (idx, &slot_name) in MAIN_HAND_SLOTS.iter().enumerate() {
            if !frame.drawn || idx != usize::from(frame.active_slot) {
                state.sheathed.push(slot_name.to_owned());
            }
        }
        if !frame.drawn {
            state.sheathed.push(OFF_HAND.to_owned());
        }
    }

    /// The tag state the sequence of a layer is looked up with: `tags`, and the `Offhand`
    /// scope's own tag while `tags` hold an off-hand stance that the scope has entries for
    /// ([`OFF_HAND_ENTRY_TAGS`]). The client's sequence of a fragment is the one of all its
    /// scopes' entries; the `Offhand` scope looks up its entry with its own tag added, and the
    /// sequences built on the body's with that entry name `Offhand` (`1318`
    /// `Attack_Start_Charge_Offhand_1H_Melee_Flail_Shield_OH` on `3651`, `3200`
    /// `Strafe_Offhand_1H_Melee_Flail_Shield_OH` on `1042`). Observed (VM test 2026-12-10,
    /// player 3000, flail and shield; patched client trace 20261209e): the client's own layer 0
    /// played these from its first drawn record (1085) to the stow (3228): `1318`, `5045`,
    /// `2615`, `3413`, `3200`, `1877`, `1395`.
    fn sequence_tags<'t>(tags: &[&'t str]) -> Vec<&'t str> {
        let mut looked_up = tags.to_vec();
        let off_hand_entry = tags.iter().any(|tag| {
            OFF_HAND_ENTRY_TAGS
                .iter()
                .any(|own| own.eq_ignore_ascii_case(tag))
        });
        if off_hand_entry {
            looked_up.push(OFF_HAND_SCOPE_TAG);
        }
        looked_up
    }

    /// After the walks of a record, a change of the frame's main hand comes into the sheathed
    /// slots, unless the record's actions moved the hand: those that drew or put away the hand
    /// left it as the frame has it, or left another one ([`Self::note_hand_change`]). So the
    /// actions of the record in which the hand changes read it as it was: an attack that draws
    /// the weapon reads its main hand sheathed, and its state activity that sets the off-hand
    /// slot's tags while the main hand is sheathed runs (`Attack_Start_Charge` state 24:
    /// `SetMannequinTagFromSource` `ACTIVE_OFF_HAND_WEAPON` for a sword or a flail with an
    /// off-hand item; 151 such states in the lists, 82 of them in the sheathe list's draws, whose
    /// activations read the hand sheathed). Observed (VM test 2026-12-10, player 3000, flail and
    /// shield, input records `weapon_shield=true`; patched client trace 20261209e): at the
    /// attack that drew the flail (record 1085, drawn false to true) the client's own
    /// `Attack_Start_Charge` played the shield row `1318`
    /// (`Attack_Start_Charge_Offhand_1H_Melee_Flail_Shield_OH`), and its own moves after kept
    /// the shield rows (`Sprint` `2615`, `Strafe` `3200`, `Dodge_Roll_Fast` `3413`) until the
    /// weapon went away (3228); ours read the hand drawn from the frame before the walk, never
    /// set `Shield_OH` and played the plain rows, which took the client over 3 records later
    /// each time. Inferred: the client's sheathed state changes only by its actions' `Sheathe`
    /// states and the server's replicated hand, so a change the actions did not make is the
    /// server's (a stow) and comes in after them.
    fn follow_frame_hand_after_walk(state: &mut RunnerState, frame: &CageFrame<'_>) {
        if state.frame_drawn == Some(frame.drawn)
            && state.frame_active_slot == Some(frame.active_slot)
        {
            return;
        }
        if state.main_hand() == MainHand::of(frame) {
            state.frame_drawn = Some(frame.drawn);
            state.frame_active_slot = Some(frame.active_slot);
        } else if !state.hand_moved {
            Self::follow_frame_hand(state, frame);
        }
    }

    /// The actions of an upper layer whose fragment played out in the record stop after its
    /// walks ([`RunnerState::played_out`]): the record's queue reads them still running, with
    /// their tags, and the record's layers rest. Observed (patched client traces 2026-12-09,
    /// the key held): in the record in which the life, fire and ice staffs' heavy casts played
    /// out, the client's upper layer rested (state 44), and the held key's
    /// `Attack_Start_Charge_Upperbody`, which needs the cast's `AttackAction` off, started in
    /// the record after; ours started it in the cast's last record, the client took over and
    /// lost the held key for a record, and its next cast was light. Its upper layer rested 165
    /// times in that play, its body layer never. Inferred: the client's queue of a record
    /// comes before its action update ends a played-out action; why the body layer does not
    /// rest is Unknown.
    fn stop_played_out(&self, state: &mut RunnerState, frame: &CageFrame<'_>) {
        for entry in std::mem::take(&mut state.played_out) {
            if let Some(index) = state
                .running
                .iter()
                .position(|running| running.entry == entry)
            {
                self.stop(state, frame, index);
            }
        }
    }

    /// Whether the deactivation of the running action at `index` holds only by its
    /// `IfFragmentDone` tests: it does not hold when no fragment is done. Only such an end leaves
    /// a tail ([`LayerTail`]). Observed (patched client trace and live log 2026-12-13 04:20:34.018
    /// and 04:24:58.087 UTC): `Inventory_UpperBody` ended at its `Inventory_Exit_Done` marker
    /// (0 ms in the moving `Inventory_UpperBody_Exit` entry of 1,800 ms), the client's upper layer
    /// rested in that record, and ours showed the exit as a tail for 1.3 and 1.8 s more: 201
    /// take-overs in one run.
    fn ends_by_fragment_done(
        &self,
        state: &RunnerState,
        frame: &CageFrame<'_>,
        index: usize,
    ) -> bool {
        let world = RunnerWorld::of(self, state, frame)
            .of_running(index)
            .with_fragments_undone();
        self.action(state.running[index].entry)
            .deactivation
            .as_ref()
            .is_some_and(|condition| !condition.holds_in(&world))
    }

    /// The tail ([`LayerTail`]) of `running`, an action of an upper layer that its deactivation
    /// ends before its fragment played out; `None` on the body and aim layers, and for a
    /// put-away ([`Self::puts_a_main_hand_away`]).
    fn tail_of(&self, running: &Running) -> Option<LayerTail> {
        if self.puts_a_main_hand_away(running.entry) {
            return None;
        }
        let (layer, slayer_state) = self.slayer_state(running)?;
        (layer != BODY_LAYER && layer != AIM_LAYER).then(|| LayerTail {
            play: LayerPlay {
                layer,
                state: slayer_state,
                sequence: running.sequence,
                fragment: running.fragment.clone(),
                started_ms: clock_ms(running.layer_start_us),
            },
            running: running.clone(),
            played_out: false,
        })
    }

    /// The action of `entry` puts a main-hand option away as it enters a branch (the
    /// `Sheathe_MainHand_*_UB` actions at their `sheathe_weapon` marker): its layer rests in the
    /// record its deactivation ends it, with no tail. Observed (retail own ledgers, 127 presses
    /// of the sheathe key with the great sword, sequence 2011, row of 1,000 ms): the second slot
    /// went to the rest (0x2d) 24 records after its start, at its `IfFragmentDone` 0.2 s before
    /// the end; two put-aways of the sword and shield (sequence 3299, row of 600 ms) went to it
    /// 12 records after the start. Observed (patched client trace and live log 2026-12-13
    /// 01:30:13 UTC, sword and shield): ours kept the sheathe 6 records longer as a tail, and the
    /// client took over its own state in each of those records, replayed the sheathe from frame
    /// 12 and never moved the sword to the back.
    fn puts_a_main_hand_away(&self, entry: usize) -> bool {
        self.action(entry).state_activities.iter().any(|activity| {
            activity
                .cases
                .iter()
                .map(|(_, case)| case)
                .chain(&activity.default)
                .any(|case| {
                    matches!(
                        case,
                        StateCase::Sheathe {
                            slot,
                            sheathe: true,
                            on_enter: TagChange::Set,
                            ..
                        } if MAIN_HAND_SLOTS.iter().any(|main| main.eq_ignore_ascii_case(slot))
                    )
                })
        })
    }

    /// The tails ([`LayerTail`]) that played out in the record before are gone; those whose
    /// fragment plays out in this record leave their layer at rest.
    fn play_out_tails(&self, state: &mut RunnerState, frame: &CageFrame<'_>) {
        state.tails.retain(|tail| !tail.played_out);
        let tags = self.tag_state(&state.tags, &state.frame_tags_out, frame);
        let played_out: Vec<bool> = state
            .tails
            .iter()
            .map(|tail| {
                let running = &tail.running;
                self.row(running.entry, &running.fragment, &tags, running.row)
                    .is_none_or(|row| {
                        row.done_at(running.fragment_time(state), 0, running.fragment_end)
                    })
            })
            .collect();
        for (tail, played_out) in state.tails.iter_mut().zip(played_out) {
            tail.played_out = played_out;
        }
    }

    /// The weapon tags that the draws set for an earlier weapon (`hand_source_tags`) leave the
    /// actions' tags as the frame's drawn weapon tags change to another weapon's, unless that
    /// weapon has them too. Observed (live 2026-12-07, player 2945): the server's gear drew the
    /// musket, the spear and the war hammer with no draw action of the runner, and the fire
    /// staff's `Fire` stayed in the tag state; `Attack_Start_Charge` holds only with no `Fire`
    /// (`playeractions_attack.actionlist`), so the spear's key started no attack in 31 presses,
    /// where the client swung (`Attack_Start_Charge_2H_Melee_Spear`). While no weapon is drawn
    /// (the frame gives no tag or only [`SHEATHED_HAND_TAG`]) the tags stay, as the client's do (its bag played
    /// `Inventory_UpperBody_MagicStaff_Fire_Idle` with the musket sheathed in the hand).
    fn drop_earlier_weapon_tags(state: &mut RunnerState, frame: &CageFrame<'_>) {
        let sheathed_hand = frame.tags.iter().all(|tag| tag == SHEATHED_HAND_TAG);
        if sheathed_hand || state.frame_tags_out.of == frame.tags {
            return;
        }
        let drawn = |tag: &String| frame.tags.iter().any(|own| own.eq_ignore_ascii_case(tag));
        let earlier: Vec<String> = state
            .hand_source_tags
            .iter()
            .filter(|tag| !drawn(tag))
            .cloned()
            .collect();
        state
            .tags
            .retain(|tag| !earlier.iter().any(|old| old.eq_ignore_ascii_case(tag)));
        state.hand_source_tags.retain(drawn);
    }

    /// The main-hand paper doll source made the change `change` of `tag`
    /// ([`RunnerState::hand_source_tags`]).
    fn note_hand_source_tag(state: &mut RunnerState, tag: &str, change: TagChange) {
        let held = &mut state.hand_source_tags;
        match change {
            TagChange::Set => {
                if !held.iter().any(|own| own.eq_ignore_ascii_case(tag)) {
                    held.push(tag.to_owned());
                }
            }
            TagChange::Unset => held.retain(|own| !own.eq_ignore_ascii_case(tag)),
            TagChange::Keep => {}
        }
    }

    /// The main hand the actions' activities moved in this record, when it is not the one of
    /// `frame`, becomes the hand change ([`RunnerState::take_hand_change`]); the frame's main
    /// hand that the slots took last is that hand, as the server's gear takes it.
    fn note_hand_change(state: &mut RunnerState, frame: &CageFrame<'_>) {
        if !std::mem::take(&mut state.hand_moved) {
            return;
        }
        let hand = state.main_hand();
        if hand == MainHand::of(frame) {
            return;
        }
        state.frame_drawn = Some(hand.drawn);
        state.frame_active_slot = Some(hand.active_slot);
        state.hand_change = Some(hand);
    }

    /// The frame of a record in which the runner's own actions drew a main-hand option that the
    /// frame has away ([`RunnerState::take_hand_change`]): the drawn option's paper doll tags
    /// ([`CageWorld::source_tags`]) in place of the frame's, for the layers the record plays.
    /// The server's gear draws the hand after the record ([`CageFrame::drawn`]), so the frame
    /// still gives the empty hand's [`SHEATHED_HAND_TAG`], which took the weapon class group from
    /// the tags the draw sets. Observed (live 2026-12-08, replay `test-20261208c`, records 3429
    /// and 3751): the client's weapon key record played the hatchet's stand (`4077`) and draw
    /// (`3249`); ours played the empty hand's (`1080`, `3054`) and changed them in the record
    /// after, and the client took both layers over.
    fn drawn_hand_frame<'f>(state: &RunnerState, frame: &CageFrame<'f>) -> Option<CageFrame<'f>> {
        let hand = state.hand_change.filter(|hand| hand.drawn)?;
        let slot = MAIN_HAND_SLOTS.get(usize::from(hand.active_slot))?;
        Some(CageFrame {
            tags: frame.engine.source_tags(PAPERDOLL_SOURCE, slot),
            drawn: true,
            active_slot: hand.active_slot,
            ..frame.clone()
        })
    }

    /// The tag state over the actions' tags `own`: the frame's that the actions did not take
    /// out (`out`), and those of `own` that share no tag group with one of them (a group's tags
    /// share one value of the tag state: the drawn weapon's `2H_Melee` puts out the `Unarmed`
    /// that the inventory actions set; live try 2026-12-03 16:25 UTC).
    fn tag_state<'s>(
        &self,
        own: &'s [String],
        out: &FrameTagsOut,
        frame: &'s CageFrame<'_>,
    ) -> Vec<&'s str> {
        let in_frame: Vec<&String> = frame
            .tags
            .iter()
            .filter(|tag| !out.holds(&frame.tags, tag))
            .collect();
        let taken: Vec<&TagGroup> = self
            .cage
            .tag_groups
            .iter()
            .filter(|group| {
                in_frame
                    .iter()
                    .any(|tag| group.tags.iter().any(|own| own.eq_ignore_ascii_case(tag)))
            })
            .collect();
        in_frame
            .into_iter()
            .chain(own.iter().filter(|tag| {
                !taken
                    .iter()
                    .any(|group| group.tags.iter().any(|own| own.eq_ignore_ascii_case(tag)))
            }))
            .map(String::as_str)
            .collect()
    }

    /// The transition clip `transition` acts on a key event: its condition tests a key that is
    /// no virtual input ([`PlayerCage::virtual_inputs`]) and does not test it under a `Not`
    /// ([`TransitionAsk`]).
    fn key_clip(&self, transition: &FragmentTransition) -> bool {
        fn tests_key(runner: &CageRunner, condition: &Condition) -> bool {
            match condition {
                Condition::All(parts) | Condition::Any(parts) => {
                    parts.iter().any(|part| tests_key(runner, part))
                }
                Condition::Input(input) => runner.virtual_input(&input.name).is_none(),
                _ => false,
            }
        }
        transition
            .condition
            .as_ref()
            .is_some_and(|condition| tests_key(self, condition))
    }

    /// The action just installed keeps the layer start of the transition clip that asked for it
    /// (`clip_us`, its record) when it plays in the asking action's layer state: the layers
    /// showed its fragment there in that state ([`TransitionAsk`]). Retail (`switch_fragment`'s
    /// ledgers): a step in one state kept the layer start in 1,283 of 1,283 steps; the
    /// hatchet's throw, in another state, took its state and start a record later in 753 of
    /// 757. Live (client trace 2026-12-11, records 6155 to 6158): the staff charge's light step
    /// (state 32 to 32), asked in one record and installed in the next, took the next record as
    /// its start, and the client played the light cast again with its sound.
    fn keep_handed_layer_start(&self, state: &mut RunnerState, clip_us: u64) {
        let Some(running) = state.running.last() else {
            return;
        };
        let asker_state = state
            .handed_states
            .iter()
            .find(|(to, _)| *to == running.entry)
            .map(|&(_, layer_state)| layer_state);
        let same_state = asker_state.is_some() && self.slayer_state(running) == asker_state;
        if same_state && let Some(running) = state.running.last_mut() {
            running.layer_start_us = clip_us;
        }
    }

    /// What the transition clip of `running` that hands on to `next` asks for in this record. A
    /// step of an ability hands the ability on to the action its transition clip asks for in
    /// its own list (the great axe's `GreatAxe_Engage` to its swings); an action of another list
    /// is no step of it (`Musket_PowderBurn` to the firearms list's `Firearm_ReadyWeapon`).
    fn transition_ask(&self, state: &RunnerState, running: &Running, next: usize) -> TransitionAsk {
        TransitionAsk {
            asker: running.entry,
            next,
            fragment: self.action(next).fragment.clone(),
            layer_state: self.slayer_state(running),
            hands_on_step: running.is_step()
                && self.order[next].list == self.order[running.entry].list,
            clip_us: state.record_start_us,
        }
    }

    /// Whether transition clip `switched` of an action on `layer` starts its asked action in
    /// the record after its own ([`TransitionAsk`]): a key clip off the body layer. A key clip
    /// of a full-body action starts the asked action in the clip's own record. Observed (retail
    /// own ledgers, `seqmine-2026-11-17/attackseq3`): 164 of 165 heavy attacks that
    /// `attack_primary_release` started from a charge start (`Attack_Heavy*`, layer 0) took
    /// their state, sequence and start in the release record, in one own state (the tutorial
    /// sword's 549 at record 2124, the key let go in 2124).
    fn asks_after_its_record(
        &self,
        layer: Option<u8>,
        switched: Option<&FragmentTransition>,
    ) -> bool {
        layer != Some(BODY_LAYER) && switched.is_some_and(|transition| self.key_clip(transition))
    }

    /// Whether the running action at `index` was installed in this record by a transition
    /// clip's hand-on ([`CageRunner::hand_on`]).
    fn handed_now(state: &RunnerState, index: usize) -> bool {
        let running = &state.running[index];
        running.installed_us == state.clock_us
            && state
                .handed_clips_us
                .iter()
                .any(|(entry, _)| *entry == running.entry)
    }

    /// The asking action of `ask` finishes and its asked action is asked for in this record,
    /// with the asking action's layer state, ability step and clip record.
    fn hand_on(
        state: &mut RunnerState,
        ask: &TransitionAsk,
        asked: &mut Vec<usize>,
        finished: &mut Vec<usize>,
    ) {
        if let Some(index) = state
            .running
            .iter()
            .position(|running| running.entry == ask.asker)
        {
            finished.push(index);
        }
        asked.push(ask.next);
        state.handed_clips_us.push((ask.next, ask.clip_us));
        if let Some(layer_state) = ask.layer_state {
            state.handed_states.push((ask.next, layer_state));
        }
        if ask.hands_on_step {
            state.handed_on.push((ask.next, ask.asker));
        }
    }

    /// Step 1 ([`CageRunner`]): the actions that finish, the fragments that switch; the
    /// entries the transition clips ask for, and the entries whose deactivation finished them.
    /// The queue skips a finished entry in the record (Observed, findings 6.2 steps 2 and 3,
    /// 6.5: the action update `FUN_14484d5f0` sets status 4 `Finished` on the action whose
    /// deactivation holds, and the walk of all actions that follows in the same queue update
    /// skips status 4): an action whose deactivation and activation both hold stops and does not
    /// start again until the record after. A transition clip that is on goes before the
    /// action's deactivation: the lists put transitions at the very end of their fragments, where
    /// `IfFragmentDone` holds too (build 25810808: 138 entries; the sword's
    /// `Attack_Start_Charge`, 0.667 s, goes on to `Attack_Heavy_Charged` at 0.667 s, and its
    /// action stops on `IfFragmentDone` or `block`: a full charge swings by itself).
    ///
    /// The record's first queue walk reads the tags before the exits of the actions whose
    /// deactivation finished them ([`RunnerState::end_exits`]). Observed (sweep C text):
    /// `FUN_140c99650` only sets status 4 on the action and its children, and the queue
    /// `FUN_14484c2d0` then only takes the action off its installed list before its walk tests
    /// the activations (`FUN_142a67df0`); no exit activity runs between. Observed (patched
    /// client trace and sim logs 2026-12-11, records 15520 and 352 of two plays): at a key
    /// release in `Sprint_Start`, whose deactivation holds with no move key, the client played
    /// `Nav_Stop` (`2767`, which needs `Walk`, `Run` or `Sprint`) and slid on 0.26 to 0.39 m;
    /// ours ran `Sprint_Start`'s exit first (`Sprint` off), started `Idle` and held the body.
    ///
    /// A transition to a fragment on none of the action's scopes ends the action, and its
    /// activation may start it again in the record. Observed: retail raises the block again
    /// from the record of the press in 41 own presses 1 to 20 records into
    /// `Block_UpperBody_Lower`, whose transition goes on to `Idle` (`FullBody`) on the press; the
    /// client does the same (play-20261204 records 4896, 5090, 5148). Inferred: the client
    /// requeues the action on the new fragment (`FUN_142a68ad0`, controller `Requeue`); how
    /// that reaches the start fragment is Unknown.
    fn go_on(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        which: GoOn,
    ) -> (Vec<usize>, Vec<usize>) {
        let mut asked = Vec::new();
        let mut ended = Vec::new();
        let mut finished = Vec::new();
        if which == GoOn::Every {
            for ask in std::mem::take(&mut state.transition_asks) {
                Self::hand_on(state, &ask, &mut asked, &mut finished);
            }
        }
        for index in 0..state.running.len() {
            let ends_at_install = self.aimed_stop_ends_at_install(state, index);
            if finished.contains(&index)
                || (which == GoOn::InstalledNow
                    && !Self::handed_now(state, index)
                    && !ends_at_install)
            {
                continue;
            }
            // An action installed in this record does not ask to start again in it.
            let reinstall = match which {
                GoOn::Every => self.reinstall_of(state, frame, index),
                GoOn::InstalledNow => Reinstall::Leave,
            };
            match reinstall {
                Reinstall::Leave => {}
                Reinstall::InPlace => self.reset_activities(state, frame, index),
                Reinstall::Restart => {
                    asked.push(state.running[index].entry);
                    finished.push(index);
                    continue;
                }
            }
            let running = state.running[index].clone();
            let action = self.action(running.entry);
            let world = RunnerWorld::of(self, state, frame).of_running(index);
            let deactivated = ends_at_install
                || action
                    .deactivation
                    .as_ref()
                    .is_some_and(|condition| condition.holds_in(&world));
            let tags = self.tag_state(&state.tags, &state.frame_tags_out, frame);
            let elapsed = running.fragment_elapsed_ms(state.clock_us);
            let Some(row) = self.row(running.entry, &running.fragment, &tags, running.row) else {
                if deactivated || self.rowless_fragment_ended(&running, state, frame) {
                    finished.push(index);
                    ended.push(running.entry);
                }
                continue;
            };
            let holds = |transition: &FragmentTransition, world: &RunnerWorld<'_>| {
                transition
                    .input
                    .as_ref()
                    .is_none_or(|input| world.input(input))
                    && transition
                        .condition
                        .as_ref()
                        .is_none_or(|condition| condition.holds_in(world))
            };
            // A transition whose input and condition hold while its buffered clip plays is kept
            // until its instant clip starts (`CAGE-TransitionBuffered`, [`FragmentTransition`]):
            // the flail's abilities chain from presses in the buffer window of the one before.
            // In the buffer window only a press of the attack key counts, not the held key
            // (Observed, traced live try 2026-12-08: the great sword and the flail with the key
            // let go inside the window took no step, findings `2026-12-07-runner-live-test.md`).
            // A step with a buffered clip that holds in the first record of its instant clip
            // starts at the buffered clip's exit, [`BUFFERED_EXIT_RECORDS`] later (the great
            // sword with the key held took `Attack_Heavy_Charged`'s step about 764 ms in, traced
            // live try 2026-12-07).
            // A transition clip acts in the controller update that installs it, after the
            // action update: its condition sees the clips of this record
            // ([`RunnerWorld::clips_us`]).
            let clip_world = RunnerWorld::of(self, state, frame)
                .of_running(index)
                .with_clips_now();
            let press_world = RunnerWorld::of(self, state, frame)
                .of_running(index)
                .with_clips_now()
                .of_presses();
            let newly_buffered: Vec<usize> =
                row.transitions
                    .iter()
                    .enumerate()
                    .filter(|(at, transition)| {
                        transition.buffer_start_ms.is_some_and(|start_ms| {
                            (start_ms..transition.start_ms).contains(&elapsed)
                        }) && !running.buffered.contains(at)
                            && holds(transition, &press_world)
                    })
                    .map(|(at, _)| at)
                    .collect();
            // A transition clip with a key lockout ([`FragmentTransition::locked_key`]) takes only
            // a press of the attack key, also once its instant clip plays. Observed (patched
            // client traces 2026-12-07 and 2026-12-08, the key held): the client took no locked
            // step (staffs' and ice gauntlet's casts to the charge, the flail's
            // `Attack_Heavy_Charged_C2` at 733 ms) and took the unlocked ones (the great sword's
            // `Attack_Heavy_Charged` to C2, the void blade's heavy to its charge). Retail (own
            // staff ledgers, findings `2026-12-01-staff-held-heavy.md`): a staff key held from
            // its press got one heavy cast and no new one. Inferred: `FUN_14257e240` locks the
            // key to the press that fired a clip before.
            let instant_world = |transition: &FragmentTransition| {
                if transition.locked_key.is_some() {
                    &press_world
                } else {
                    &clip_world
                }
            };
            let waiting = running.buffered_exit;
            let candidate = row.transitions.iter().enumerate().find(|(at, transition)| {
                waiting.is_none_or(|exit| exit.transition != *at)
                    && transition_on(&running.fragment, transition, elapsed)
                    && (running.buffered.contains(at)
                        || newly_buffered.contains(at)
                        || holds(transition, instant_world(transition)))
            });
            let elapsed_before = running.fragment_elapsed_ms(state.record_start_us);
            let (switched, buffered_exit) = match (waiting, candidate) {
                (Some(exit), _) if exit.records_left <= 1 => {
                    (row.transitions.get(exit.transition), None)
                }
                (_, Some((at, transition)))
                    if transition.buffer_start_ms.is_some()
                        && matches!(transition.to, TransitionTo::Action(_))
                        && row
                            .scopes
                            .iter()
                            .any(|scope| scope.eq_ignore_ascii_case(FULL_BODY_SCOPE))
                        && !transition.on_at(elapsed_before) =>
                {
                    let exit = BufferedExit {
                        transition: at,
                        records_left: BUFFERED_EXIT_RECORDS,
                    };
                    (None, Some(exit))
                }
                (_, Some((_, transition))) => (Some(transition), None),
                (Some(exit), None) => (
                    None,
                    Some(BufferedExit {
                        records_left: exit.records_left - 1,
                        ..exit
                    }),
                ),
                (None, None) => (None, None),
            };
            let switch = switched.map(|transition| &transition.to);
            let next_fragment = match switch {
                Some(TransitionTo::Fragment(fragment)) => Some((
                    fragment.clone(),
                    self.row(running.entry, fragment, &tags, None)
                        .map_or_else(|| running.scopes.clone(), |row| row.scopes.clone()),
                )),
                _ => None,
            };
            let next_action = match switch {
                Some(TransitionTo::Action(name)) => {
                    Some(self.transition_target(running.entry, name, &frame.weapon_classes))
                }
                _ => None,
            };
            let played_out = row.length_ms > 0
                && row.done_at(running.fragment_time(state), 0, running.fragment_end);
            let layer = self.slayer_state(&running).map(|(layer, _)| layer);
            let done = switch.is_none() && played_out && layer != Some(AIM_LAYER);
            if which == GoOn::InstalledNow && !ends_at_install {
                // The pass in the install record only shows an asked action
                // ([`GoOn::InstalledNow`]), and ends an aimed walk's stop
                // ([`Self::aimed_stop_ends_at_install`]).
                if let Some(Some(next)) = next_action
                    && self.asks_after_its_record(layer, switched)
                {
                    let ask = self.transition_ask(state, &running, next);
                    state.transition_asks.push(ask);
                }
                continue;
            }
            state.running[index].buffered.extend(newly_buffered);
            state.running[index].buffered_exit = buffered_exit;
            // The action update of the record comes before its controller update, where the
            // transition clip acts: the action that its transition moves on runs its activities
            // of the record first ([`CageRunner::activities_of`]).
            if switch.is_some() {
                self.activities_of(state, frame, index);
            }
            if let Some((fragment, scopes)) = next_fragment {
                let leaves_its_scopes = !running.scopes.is_empty()
                    && !scopes.is_empty()
                    && !scopes.iter().any(|scope| running.scopes.contains(scope));
                if leaves_its_scopes {
                    finished.push(index);
                } else {
                    self.switch_fragment(state, index, fragment, scopes);
                }
            } else if let Some(next) = next_action {
                if let Some(next) = next {
                    let ask = self.transition_ask(state, &running, next);
                    if self.asks_after_its_record(layer, switched) {
                        state.transition_asks.push(ask);
                    } else {
                        Self::hand_on(state, &ask, &mut asked, &mut finished);
                    }
                }
            } else if deactivated || done {
                if deactivated {
                    ended.push(running.entry);
                }
                if played_out && layer.is_some_and(|layer| layer != BODY_LAYER) {
                    state.played_out.push(running.entry);
                } else {
                    if deactivated
                        && !played_out
                        && row.length_ms > 0
                        && !row.loops
                        && self.ends_by_fragment_done(state, frame, index)
                    {
                        state.tails.extend(self.tail_of(&running));
                    }
                    finished.push(index);
                }
            }
        }
        finished.sort_unstable();
        finished.dedup();
        // The actions whose deactivation finished them stop last: the record's first queue
        // walk reads the tags without their exits ([`RunnerState::end_exits`]).
        let (ends, others): (Vec<usize>, Vec<usize>) = finished
            .into_iter()
            .partition(|index| ended.contains(&state.running[*index].entry));
        // Their entries are read before the other stops move the running list's indices.
        let ends: Vec<_> = ends
            .into_iter()
            .map(|index| state.running[index].entry)
            .collect();
        for index in others.into_iter().rev() {
            self.stop(state, frame, index);
        }
        let tags_before_ends = state.tags.clone();
        for entry in ends {
            if let Some(index) = state
                .running
                .iter()
                .position(|running| running.entry == entry)
            {
                self.stop(state, frame, index);
            }
        }
        state.end_exits = EndExits::of(&tags_before_ends, &state.tags);
        (asked, ended)
    }

    /// What the running action at `index` does when it asks to start again: its own grid cell
    /// lets it (not `Never`, not ignored by the grid: the action's flag `+0x181`) and its
    /// activation holds or its wish was kept; then the hook with the action as both sides
    /// (findings 6.4): a `Passive` cell leaves it, a condition cell whose condition fails
    /// leaves it (its buffer condition keeps the wish), `Aggressive` restarts it, else it is
    /// reinstalled in place. Its activation tests its own fragment, as its deactivation does:
    /// Observed (sweep C text), `FUN_14484d5f0` tests both through the action's condition
    /// container (`+0x170`, `FUN_142a67df0` and `FUN_142a67eb0`). Observed (retail own ledger,
    /// bow hip shots, 2026-12-16): a tap inside `Bow_Shoot_HipFire` (`Not IfFragmentPlaying`,
    /// host fragment) restarted nothing and `AimPose` played on.
    fn reinstall_of(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        index: usize,
    ) -> Reinstall {
        let entry = state.running[index].entry;
        if state.running[index].scopes.is_empty() {
            // Only the actions of the controller's scopes are updated so (findings 6.2 step 2).
            return Reinstall::Leave;
        }
        let Some(rule) = self.cell(entry, entry).filter(|rule| {
            rule.transition != RuleTransition::Never && !self.ignored_by_grid(entry)
        }) else {
            return Reinstall::Leave;
        };
        let world = RunnerWorld::of(self, state, frame).of_running(index);
        let asks = state.kept.contains(&entry)
            || self
                .action(entry)
                .activation
                .as_ref()
                .is_some_and(|condition| condition.holds_in(&world));
        if !asks || rule.scope == ScopeBehavior::Passive {
            return Reinstall::Leave;
        }
        if !cell_lets(Some(rule), &world) {
            if cell_buffers(Some(rule), &world) {
                state.wishes.push(entry);
            }
            return Reinstall::Leave;
        }
        if rule.scope == ScopeBehavior::Aggressive {
            Reinstall::Restart
        } else {
            Reinstall::InPlace
        }
    }

    /// The activities marked `ResetWhenReinstalled` of the running action at `index` that are
    /// on go off; [`CageRunner::activities`] starts them again in this record.
    fn reset_activities(&self, state: &mut RunnerState, frame: &CageFrame<'_>, index: usize) {
        let entry = state.running[index].entry;
        let tags_before = state.tags.clone();
        let action = self.action(entry);
        for (activity, slot) in action.tag_activities.iter().zip(0..) {
            if activity.resets
                && let Some(case) = state.running[index].tags_on[slot]
                    .take()
                    .and_then(|on| on.case)
            {
                self.change_tag(&mut state.tags, &case.tag, case.on_exit);
            }
        }
        for (activity, slot) in action.state_activities.iter().zip(0..) {
            if activity.resets
                && let Some(case) = state.running[index].states_on[slot]
                    .take()
                    .and_then(|on| on.case)
            {
                self.change_state(state, frame, (&case, Some(index)), false);
            }
        }
        for (clear, slot) in action.group_clears.iter().zip(0..) {
            if clear.resets
                && std::mem::take(&mut state.running[index].clears_on[slot])
                && clear.on_exit
            {
                self.clear_group(state, &clear.group);
            }
        }
        let mut cooldowns_on = std::mem::take(&mut state.running[index].cooldowns_on);
        self.cooldowns_off(state, entry, &mut cooldowns_on, true);
        state.running[index].cooldowns_on = cooldowns_on;
        if let Some(exit) = InterruptedExit::of(entry, &tags_before, &state.tags) {
            state.reset_exits.push(exit);
        }
    }

    /// Whether `entry` may start while every running action runs ([`CageRunner`] step 2); with a
    /// condition cell, its condition or its buffer condition.
    fn grid_lets(&self, state: &RunnerState, frame: &CageFrame<'_>, entry: usize) -> bool {
        if self.sprint_stop_holds(state, frame, entry) {
            return false;
        }
        if self.ignored_by_grid(entry) {
            return true;
        }
        let world = RunnerWorld::of_queue(self, state, frame).of_wish(state, entry);
        // The installed actions are those of the controller's scopes (findings 6.2 step 1): an
        // action on no scope does not take part.
        state
            .running
            .iter()
            .filter(|running| !running.scopes.is_empty() && !self.ignored_by_grid(running.entry))
            .all(|running| {
                let rule = self.cell(running.entry, entry);
                cell_lets(rule, &world) || cell_buffers(rule, &world)
            })
    }

    /// Notes the record in which the running sprint stop gives way: our rule, from retail's
    /// timing, not from the client's code. A `Nav_Stop` on a `Sprint` row gives way in the first
    /// record, with a move key or the stick held, whose start is at or past the end of its row's
    /// `PreventNav` marker; no side sprint 180 ([`SIDE_SPRINT_180_ACTIONS`]) starts before the
    /// record after it ([`Self::sprint_stop_holds`]). Measured (retail run `rapid-movement-and-weapons`,
    /// 2026-12-16, 30 Hz records): 100 of 101 side sprint 180s started in the record after it,
    /// at the stop's start + 4 records on the 100 ms rows (no weapon out, one-hand weapons,
    /// gauntlets) and + 5 on the 133 ms rows (two-hand weapons, bow, guns, staffs, spear). What
    /// holds the client's 180 off in the stop is Unknown: the 180's activation has no
    /// `PreventNav` test, and `Nav_Stop` keeps Tag `Sprint` to its exit (client sweep note
    /// 2026-12-10, `FUN_142b9ff30`).
    fn note_sprint_stop(&self, state: &mut RunnerState, frame: &CageFrame<'_>) {
        let Some((fragment_us, prevent_end_ms)) = self.sprint_stop(state, frame) else {
            state.sprint_stop_gave_way = None;
            return;
        };
        if state
            .sprint_stop_gave_way
            .is_some_and(|(stop_us, _)| stop_us == fragment_us)
        {
            return;
        }
        state.sprint_stop_gave_way = None;
        if holds_a_move(state, frame)
            && span_ms(fragment_us, state.record_start_us) >= prevent_end_ms
        {
            state.sprint_stop_gave_way = Some((fragment_us, state.record_start_us));
        }
    }

    /// The running `Nav_Stop` on a `Sprint` row: the runner clock its fragment started at,
    /// microseconds, and the end of its row's `PreventNav` marker, ms.
    fn sprint_stop(&self, state: &RunnerState, frame: &CageFrame<'_>) -> Option<(u64, u64)> {
        RunnerWorld::of(self, state, frame)
            .rows()
            .find_map(|(running, row)| {
                let row = row.filter(|row| {
                    running.fragment.eq_ignore_ascii_case(NAV_STOP_FRAGMENT)
                        && row
                            .tags
                            .iter()
                            .any(|tag| tag.eq_ignore_ascii_case(SPRINT_TAG))
                })?;
                let prevent_end_ms = row
                    .markers
                    .iter()
                    .find(|marker| marker.name.eq_ignore_ascii_case(PREVENT_NAV_MARKER))?
                    .end_ms?;
                Some((running.fragment_us, prevent_end_ms))
            })
    }

    /// Whether the running action at `index` is the walk's stop (`Nav_Stop`), installed in this
    /// record while the weapon aims (a tag of [`AIMED_STOP_END_TAGS`] is on): it ends in the
    /// record of its install, after it ended the walk, and the aimed idle follows. Our rule, from
    /// retail's states, not from the client's code. Observed (retail client traces 2026-12-16 a,
    /// b and d and 2026-12-17 a): 44 of 44 stops of an aimed walk (`Strafe_Bow_Aim`,
    /// `Strafe_2H_Ranged_Aim`) went to the aimed idle (`Idle_Bow_Aim`, `Idle_2H_Ranged_Aim`), a
    /// roll or a jump in the record of the stop, and none showed `Nav_Stop_*_Stand_Aim_Walk`.
    /// `Nav` has no deactivation that holds, so only an install ends it. Ours played the stop
    /// for 3 records, held by its `PreventNav` marker (0 to 100 ms), until its deactivation
    /// (`Aim` or `AimDownSights` with no `PreventNav`) ended it: live 2026-12-17, 11
    /// take-overs. Why the client's deactivation does not see the new row's `PreventNav` is
    /// Unknown (findings `2026-12-03-cage-engine.md`: which marker reads of an install record
    /// lag in the client is Unknown).
    fn aimed_stop_ends_at_install(&self, state: &RunnerState, index: usize) -> bool {
        let running = &state.running[index];
        running.installed_us == state.clock_us
            && running.fragment.eq_ignore_ascii_case(NAV_STOP_FRAGMENT)
            && state.tags.iter().any(|tag| {
                AIMED_STOP_END_TAGS
                    .iter()
                    .any(|aimed| tag.eq_ignore_ascii_case(aimed))
            })
    }

    /// Whether `entry`, a side sprint 180, waits on the running sprint stop: it has not given way
    /// in a record before this one ([`Self::note_sprint_stop`]).
    fn sprint_stop_holds(&self, state: &RunnerState, frame: &CageFrame<'_>, entry: usize) -> bool {
        let name = &self.action(entry).name;
        SIDE_SPRINT_180_ACTIONS
            .iter()
            .any(|action| action.eq_ignore_ascii_case(name))
            && self
                .sprint_stop(state, frame)
                .is_some_and(|(fragment_us, _)| {
                    state
                        .sprint_stop_gave_way
                        .is_none_or(|(stop_us, record_us)| {
                            stop_us != fragment_us || record_us == state.record_start_us
                        })
                })
    }

    /// Step 2: the entries that ask to start, in queue order; an entry of `finished` asks no more
    /// in this record (findings, section 6.2 step 3: the walk skips a `Finished` action). In the
    /// record's first walk those are the actions whose deactivation finished them
    /// ([`CageRunner::go_on`]); in a later walk, every action that stopped in this record.
    fn queue(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        asked: &[usize],
        finished: &[usize],
    ) -> Vec<usize> {
        let on = |entry: usize| self.list_on(self.order[entry].list, &frame.weapon_classes);
        let mut queue: Vec<usize> = asked.to_vec();
        for &entry in asked {
            Self::wait(state, entry);
        }
        for entry in 0..self.order.len() {
            if queue.contains(&entry) || finished.contains(&entry) || !on(entry) {
                continue;
            }
            // A running action is only updated ([`CageRunner::reinstall_of`]; findings 6.2 step 3).
            if state.running.iter().any(|running| running.entry == entry)
                || !self.inputs_held(state, entry)
            {
                continue;
            }
            // The actions the queue took before this one wait already
            // (`IfActionStatus Pending`).
            let world = RunnerWorld::of_queue(self, state, frame);
            let activates = state.kept.contains(&entry)
                || self
                    .action(entry)
                    .activation
                    .as_ref()
                    .is_some_and(|condition| condition.holds_in(&world));
            if activates && self.grid_lets(state, frame, entry) {
                queue.push(entry);
                Self::wait(state, entry);
            }
        }
        let priority = |entry: &usize| {
            let ActionRef { list, action } = self.order[*entry];
            self.cage.lists[list]
                .engine
                .get(action)
                .map_or(0, |engine| engine.priority)
        };
        queue.sort_by_key(|entry| std::cmp::Reverse(priority(entry)));
        queue
    }

    /// Step 3 and 4: starts the queue's entries that win their scopes, in passes as the client's
    /// controller resolves its queue (Observed: `FUN_146de08a0` and `FUN_146ddeae0` call the
    /// resolve `FUN_146dcff10` again while a pass installs an action, at most
    /// [`RESOLVE_PASSES`] times). Each pass walks the entries still waiting with no scope taken
    /// yet: an entry that lost a scope to an earlier entry of one pass tries again in the next,
    /// against the actions the earlier passes started (a move key's first record starts `Nav_Start`
    /// and then `Sprint_Start` over it, as the client plays `Sprint_Start` in that record). The
    /// activities of the actions a pass started come on before the next pass. The actions that
    /// a running action's clip asks for start in a pass of their own before the others, which
    /// then test their activation again: Observed (live 2026-12-08, record 3628): the hatchet's
    /// aim clip `Throw_Aim_UpperBody` asked for `Hatchet_AimThrow_FullBody` on the attack key,
    /// and the client played the throw (layer 1 state 32) with no swing (layer 0 stayed idle);
    /// the throw sets `Aim` and clears `attack_primary_virtual`, which `Attack_Start_Charge`
    /// needs off and on. Ours started the swing beside the throw. Whether an entry started.
    fn start(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        queue: &[usize],
        asked: &[usize],
    ) -> bool {
        let mut any_started = false;
        let mut first_asked: Vec<usize> = queue
            .iter()
            .copied()
            .filter(|entry| asked.contains(entry))
            .collect();
        let asked_started = first_asked.len() < queue.len()
            && self.resolve_pass(state, frame, &mut first_asked, asked, false);
        if asked_started {
            any_started = true;
            self.activities(state, frame);
        }
        let mut waiting: Vec<usize> = queue
            .iter()
            .copied()
            .filter(|entry| !asked_started || !asked.contains(entry) || first_asked.contains(entry))
            .collect();
        for pass in 0..RESOLVE_PASSES {
            let started =
                self.resolve_pass(state, frame, &mut waiting, asked, asked_started || pass > 0);
            if !started {
                break;
            }
            any_started = true;
            self.activities(state, frame);
        }
        any_started
    }

    /// One pass of [`CageRunner::start`]: starts the entries of `waiting` that win their scopes
    /// and takes them out of it; whether one started.
    fn resolve_pass(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        waiting: &mut Vec<usize>,
        asked: &[usize],
        recheck_activation: bool,
    ) -> bool {
        let mut taken: Vec<String> = Vec::new();
        let mut started = Vec::new();
        for &entry in waiting.iter() {
            let action = self.action(entry);
            if recheck_activation
                && !asked.contains(&entry)
                && !state.kept.contains(&entry)
                && !action.activation.as_ref().is_some_and(|condition| {
                    condition.holds_in(&RunnerWorld::of_queue(self, state, frame))
                })
            {
                continue;
            }
            let tags = self.tag_state(&state.tags, &state.frame_tags_out, frame);
            let fragment = self.start_fragment(entry, &RunnerWorld::of(self, state, frame));
            let scopes = self
                .row(entry, &fragment.played, &tags, None)
                .map(|row| row.scopes.clone())
                .unwrap_or_default();
            let shares = |held: &[String]| held.iter().any(|scope| scopes.contains(scope));
            if shares(&taken) || (state.body_held.is_some() && Self::takes_full_body(&scopes)) {
                continue;
            }
            let world = RunnerWorld::of(self, state, frame).of_wish(state, entry);
            let mut stops = Vec::new();
            let mut blocked = false;
            let mut aggressive = false;
            for (index, running) in state.running.iter().enumerate() {
                let share = running.entry == entry || shares(&running.scopes);
                let mut taken_over = share;
                // The grid takes no part when either action is ignored by it: the hook answers
                // "higher" (findings 6.4, `FUN_144848ef0`). Across different scopes the queue's
                // gate is checked again (for example `Block -> Sprint` asks for
                // `Input("sprint")`): `queue()` checked before the earlier passes of this tick
                // installed new actions.
                if !self.ignored_by_grid(entry)
                    && !running.scopes.is_empty()
                    && !self.ignored_by_grid(running.entry)
                {
                    let rule = self.cell(running.entry, entry);
                    if !cell_lets(rule, &world) {
                        if cell_buffers(rule, &world) && !state.wishes.contains(&entry) {
                            state.wishes.push(entry);
                        }
                        blocked = true;
                        break;
                    }
                    let scope = rule.map(|rule| rule.scope);
                    if share && scope == Some(ScopeBehavior::Passive) {
                        blocked = true;
                        break;
                    }
                    aggressive |= share && scope == Some(ScopeBehavior::Aggressive);
                    // An `Aggressive` cell stops the running action on scopes outside the new
                    // one's too: the install `FUN_146daad40` (findings 6.4) stops it when the
                    // cell's comparison is 3. Observed (VM 2026-12-10 12:47:18, record 5474):
                    // the hatchet's Q (`Attack_Special3`, FullBody) from the throw aim
                    // (`Hatchet_AimThrow_SubState`, UpperBody, alias `Aim`; cell Aim -> Attack
                    // `Always`/`Aggressive`) ended the aim on the client (layer 2 off); ours kept
                    // the aim and `AimPose` four records, the client took the aim back and its
                    // body went to `Idle` (also records 4435 and 4932).
                    taken_over |= scope == Some(ScopeBehavior::Aggressive);
                }
                if taken_over {
                    stops.push(index);
                }
            }
            if blocked {
                continue;
            }
            // An action that loses a scope to the new one stops on all its scopes; with an
            // `Aggressive` cell the actions on no scope stop too (findings, section 6.4: the
            // install `FUN_146daad40`). `Nav` ends only so: its own deactivation never holds.
            if aggressive {
                stops.extend(
                    state
                        .running
                        .iter()
                        .enumerate()
                        .filter(|(_, running)| running.scopes.is_empty())
                        .map(|(index, _)| index),
                );
                stops.sort_unstable();
                stops.dedup();
            }
            let stopped_body = stops
                .iter()
                .filter(|&&index| self.has_alias(state.running[index].entry, SPRINT_ALIAS))
                .find_map(|&index| self.body_play(&state.running[index]));
            let tags_before_exits = Self::tags_before_resets(state, &stops);
            let mut exit_tag_changes = Vec::new();
            for index in stops.into_iter().rev() {
                exit_tag_changes.extend(self.stop(state, frame, index));
            }
            if !exit_tag_changes.is_empty() {
                state.exit_tag_changes.push((entry, exit_tag_changes));
            }
            if let Some(exit) = InterruptedExit::of(entry, &tags_before_exits, &state.tags) {
                state.interrupted_exits.push(exit);
            }
            taken.extend(scopes.iter().cloned());
            started.push(entry);
            self.install(state, frame, entry, fragment, scopes);
            self.hold_stopped_body(state, stopped_body);
        }
        waiting.retain(|entry| !started.contains(entry));
        !started.is_empty()
    }

    /// The layer fragment of `running` has no row for its tags and was shown for
    /// [`ROWLESS_FRAGMENT_RECORDS`] records: the action ends, as its fragment is done.
    /// Observed (patched client trace, live 2026-12-17 12:51:11 UTC, records 9769 to 9771):
    /// `Bow_Shoot` from the bow's reload took its `Bow_Charge` case (`aim_shoot_hold`), which
    /// has no standing row; the client showed state 35 with no sequence for a record and rested
    /// in the next. Ours kept `Bow_Shoot` with no clip for 2,500 records: its `IfFragmentDone`
    /// never held, the weapon scope stayed taken (no weapon swap), `AimPose` stayed on, and the
    /// client was taken over 177 times a minute. Inferred: a fragment the client finds no clip
    /// for is done at once.
    fn rowless_fragment_ended(
        &self,
        running: &Running,
        state: &RunnerState,
        frame: &CageFrame<'_>,
    ) -> bool {
        let shown_us = state.record_start_us.saturating_sub(running.fragment_us);
        !running.fragment.is_empty()
            && self.slayer_state(running).is_some()
            && shown_us >= frame.frame_us.saturating_mul(ROWLESS_FRAGMENT_RECORDS)
    }

    /// Scopes `scopes` take the full body ([`FULL_BODY_SCOPE`]).
    fn takes_full_body(scopes: &[String]) -> bool {
        scopes
            .iter()
            .any(|scope| scope.eq_ignore_ascii_case(FULL_BODY_SCOPE))
    }

    /// The action at `entry` has the grid alias `alias` (any case).
    fn has_alias(&self, entry: usize, alias: &str) -> bool {
        self.alias_of[entry].is_some_and(|own| self.cage.aliases[own].eq_ignore_ascii_case(alias))
    }

    /// The body play of `running`, as the record before showed it: none when it plays on no
    /// body layer.
    fn body_play(&self, running: &Running) -> Option<LayerPlay> {
        let (layer, slayer_state) = self.slayer_state(running)?;
        (layer == BODY_LAYER).then(|| LayerPlay {
            layer,
            state: slayer_state,
            sequence: running.sequence,
            fragment: running.fragment.clone(),
            started_ms: clock_ms(running.layer_start_us),
        })
    }

    /// An install that stopped `stopped_body`, the body play of a sprint action (alias
    /// [`SPRINT_ALIAS`]), and plays on no body layer itself leaves the body showing that play to
    /// the record's end ([`RunnerState::body_held`]): the full-body action that follows starts
    /// in the next record. Observed (retail client traces 2026-12-16 b and d, records 7015 and
    /// 4420): a bow hip shot over `Sprint_Start_Bow` or `Sprint_Bow` kept the sprint on layer 0
    /// in the shot's record and played `Strafe_Bow_HipAim` in the next, 2 of 2; the shot takes
    /// the `Weapon` scope of `Sprint_Start`. A roll is not held: retail traces 2026-12-16 a, b
    /// and d showed the strafe in the record the aim took over a roll, 22 of 22. Live 2026-12-17 12:10:28 UTC (patched client trace, record 40139): ours
    /// played `Strafe` in the shot's record, the client took the server's state, lost its own
    /// shot and fought the server's for 150 records (the rapid-fire look). Inferred: the
    /// client's body layer keeps its last clip until a later frame's walk installs a body
    /// action.
    fn hold_stopped_body(&self, state: &mut RunnerState, stopped_body: Option<LayerPlay>) {
        let body_taken = state
            .running
            .iter()
            .any(|running| self.body_play(running).is_some());
        if !body_taken && let Some(play) = stopped_body {
            state.body_held = Some(play);
        }
    }

    /// Step 4: each activity of each running action comes on as the conditions of its branches
    /// come to hold, makes its start change when due, and goes off as they stop holding; its
    /// ability parts read the same state, from the fragment entry of the tags after the pass's
    /// tag changes ([`CageRunner::ability_clips`]). The tag group clears that come on or go off
    /// in the pass clear their group before the pass's tag changes: Observed (live 2026-12-08,
    /// records 1555 and 1587): the dodge clears `NavDirection` and sets its roll direction on the
    /// same `ApplyRotation` marker (`playeractions_dodge.actionlist`), and the client rolled with
    /// the direction (`Dodge_Roll_Fast_BackNav`, `4821`); ours cleared after the set and rolled
    /// with none (`Dodge_Roll_Fast`, `4844`).
    fn activities(&self, state: &mut RunnerState, frame: &CageFrame<'_>) {
        for index in 0..state.running.len() {
            self.activities_of(state, frame, index);
        }
    }

    /// The activities pass ([`CageRunner::activities`]) of the running action at `index`.
    ///
    /// The tag activities' conditions see the hands the pass's state activities leave: a slot
    /// that a `Sheathe` of the pass puts away reads sheathed to `IfItemSheathed`
    /// ([`RunnerWorld::sheathing`]). The lists' sheathe rule (`CommittedInteraction`,
    /// `InteractionAnimation`, `Inventory` and the other interactions) sets `AutoUnsheathe` as the
    /// action starts only while the weapon is not sheathed, by the same condition as its
    /// `Sheathe`; read after the `Sheathe`, it sets `KeepWeaponSheathed` instead. Observed (retail
    /// captures): a lore read (`MOUNT-cap4` 60.846 s, `MSQ11-lv45` 525.050 s) and a talk
    /// (`12-6_pillageship` 165.850 s, `12a_msq_07` 302.153 s) with the weapon drawn left it put
    /// away; the inventory (`9401_tutorialfood` 36.336 s, `12a_msq_03_vaulttutorial` 56.562 s)
    /// drew it again (its own `AutoUnsheathe` on exit), and a change to prone draws it again
    /// (client trace 2026-12-03; its rule also holds for a drawn weapon that is not a rifle).
    /// Observed (live 2026-12-09, a lore read, records 3487 and 4456): the client did not draw,
    /// the server drew from the `AutoUnsheathe` of the start and took the client over. The order
    /// in the client is Inferred: the activities tick is `FUN_142a689f0` (vtable slot 0x70),
    /// whose order cannot be read (findings `2026-12-03-cage-engine.md`). Unknown: the live
    /// client drew after a camp's `CraftingStationInteraction` (2026-12-07, own state of record
    /// 4003), whose rule is the same; no retail capture shows a camp.
    fn activities_of(&self, state: &mut RunnerState, frame: &CageFrame<'_>, index: usize) {
        let action = self.action(state.running[index].entry);
        let (mut states_now, clears_now) = {
            let world = RunnerWorld::of(self, state, frame).of_running(index);
            let running = &state.running[index];
            let states = |world: &RunnerWorld<'_>, from: usize| {
                On::next(
                    &action.state_activities[from..],
                    &running.states_on[from..],
                    state.record_start_us,
                    |activity| activity.condition.holds_in(world),
                    |activity| activity.case_in(world).cloned(),
                    |_| 0,
                )
            };
            let mut states_now = states(&world, 0);
            if let Some((at, hand)) =
                Self::hand_put_in_use(&running.states_on, &states_now, &world.hand)
            {
                let after = states(&world.clone().with_hand(hand), at + 1);
                states_now.truncate(at + 1);
                states_now.extend(after);
            }
            (
                states_now,
                action
                    .group_clears
                    .iter()
                    .map(|clear| clear.condition.holds_in(&world))
                    .collect::<Vec<bool>>(),
            )
        };
        let state_changes = On::changes(
            &state.running[index].states_on,
            &mut states_now,
            state.clock_us,
        );
        let mut hand = ActiveHand::of(state);
        let mut sheathing: Vec<String> = Vec::new();
        for (case, enter) in &state_changes {
            if let Some(moved) = hand.after(case, *enter) {
                hand = moved;
            }
            if let StateCase::Sheathe {
                slot,
                sheathe,
                on_enter,
                on_exit,
            } = case
            {
                let sheathes = match if *enter { on_enter } else { on_exit } {
                    TagChange::Set => *sheathe,
                    TagChange::Unset => !*sheathe,
                    TagChange::Keep => false,
                };
                if sheathes {
                    sheathing.push(hand.resolve(slot).to_owned());
                }
            }
        }
        let mut tags_now = {
            let world = RunnerWorld::of(self, state, frame)
                .of_running(index)
                .with_sheathing(&sheathing)
                .with_hand(hand)
                .with_clips_now();
            On::next(
                &action.tag_activities,
                &state.running[index].tags_on,
                state.record_start_us,
                |activity| activity.condition.holds_in(&world),
                |activity| activity.case_in(&world).cloned(),
                |case| tag_delay_ms(case.delay_ms),
            )
        };
        let clears_before =
            std::mem::replace(&mut state.running[index].clears_on, clears_now.clone());
        for ((clear, was), now) in action
            .group_clears
            .iter()
            .zip(&clears_before)
            .zip(&clears_now)
        {
            match (was, now) {
                (false, true) if clear.on_enter => self.clear_group(state, &clear.group),
                (true, false) if clear.on_exit => self.clear_group(state, &clear.group),
                _ => {}
            }
        }
        let tag_changes = On::changes(&state.running[index].tags_on, &mut tags_now, state.clock_us);
        let mut tags_after = state.tags.clone();
        let mut entered_tags: Vec<String> = Vec::new();
        for (case, enter) in tag_changes {
            let change = if enter { case.on_enter } else { case.on_exit };
            self.change_tag(&mut tags_after, &case.tag, change);
            if change != TagChange::Keep {
                entered_tags.push(case.tag.clone());
            }
        }
        self.exits_after_enter(state, index, &entered_tags, &mut tags_after);
        let clips = {
            let world = RunnerWorld::of(self, state, frame)
                .of_running(index)
                .with_clips_now();
            let running = &state.running[index];
            let row = self.row(
                running.entry,
                &running.fragment,
                &self.tag_state(&tags_after, &state.frame_tags_out, frame),
                running.row,
            );
            self.ability_clips(&world, running, row)
        };
        let running = &mut state.running[index];
        running.casts_on = clips.casts_on;
        running.clips_ms = Some(clips.clips_ms);
        running.charge_taken = clips.charge_taken;
        running.tags_on = tags_now;
        running.states_on = states_now;
        state.cooldowns_started.extend(
            clips
                .cooldowns
                .into_iter()
                .map(|ability| (ability, CooldownLength::Table)),
        );
        state.ability_effects.extend(clips.effects);
        state.tags = tags_after;
        for (case, enter) in state_changes {
            self.change_state(state, frame, (&case, Some(index)), enter);
        }
        self.cooldown_activities(state, frame, index);
    }

    /// The exit tag changes of the actions that the install of the running action at `index`
    /// stopped in this record ([`RunnerState::exit_tag_changes`]) run again on `tags` after its
    /// own first tag changes, once, on the tags its own changes did not set or unset, also when
    /// the exit's change did nothing at the stop (an unset of a tag that was not on). Observed
    /// (retail move guard, 2026-12-18): with the exits also on the tags the install changed,
    /// 19 retail stretches played less like retail (2,730 to 3,901 differing records).
    /// Observed (sweep C
    /// text): the install `FUN_146daad40` calls the new action's Enter (vtable `+0x38`, CAGE
    /// action `FUN_142a63b90`) at its top, whose activity set enters each activity at once (the
    /// IfThenElse `FUN_142b161d0` tests its condition and enters its branch), and only lists the
    /// actions that lose their scopes (`FUN_146daac60`); `FUN_146dd04a0` calls their Exit later
    /// (`FUN_146d959a0`, vtable `+0x48`, CAGE action `FUN_142a60900`). Observed (PC test
    /// 2026-12-14 13:12:24 UTC, client trace): the client played a pad's `Sprint_180_Turn` for
    /// 1.1 s with no `Nav`; ours let `Nav_Stop`'s enter set `Sprint` after the 180's exit unset
    /// it, and played the 180 (which needs `Sprint`) and `Nav_Stop` in turn, record by record.
    /// The installing action still picks its row and sequence from the tags before these exit
    /// changes while the fragment of its install plays ([`Running::late_exit`]). Observed
    /// (retail own ledgers, a jump out of `Sprint_Start`): the client played
    /// `JumpV2_ForwardNav` (`1208`) for the whole jump, whose `ForwardNav` the exit of
    /// `Sprint_Start` unsets after the jump's enter set it; of 7,225 retail jumps (1,183 key
    /// ledgers) one changed its sequence inside the jump. A row picked after the exit played the
    /// plain `JumpV2` (`775`), with no forward motion and no sprint landing. A tag the exits
    /// took out that another tag of its group already replaced in the install record does not
    /// come back ([`InterruptedExit::without_replaced`]). Observed (retail client traces
    /// 2026-12-16 a, b and d and 2026-12-17 a): 279 stops, and no `Nav_Stop` clip went to
    /// another `Nav_Stop` clip inside one stop but at a weapon swap. Live 2026-12-17 23:26:37
    /// UTC (patched client trace, records 4583 to 4594): a bow hip shot over `Sprint_Start`,
    /// 2 records of `Nav_Start` with `Sprint`, then `Nav_Stop` with `Run` (`1267`, as the
    /// client); when `Nav_Stop` cleared `Run` (267 ms), ours brought back `Sprint` and played
    /// `Nav_Stop_Bow_Stand_Sprint` (`1385`), and the take-over cost the client its own hip
    /// shot: it flipped between the shot and the rest in each record while the clicks went on.
    fn exits_after_enter(
        &self,
        state: &mut RunnerState,
        index: usize,
        entered_tags: &[String],
        tags: &mut Vec<String>,
    ) {
        let entry = state.running[index].entry;
        let before = tags.clone();
        let (own, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.exit_tag_changes)
            .into_iter()
            .partition(|(installer, _)| *installer == entry);
        state.exit_tag_changes = kept;
        if own.is_empty() {
            return;
        }
        for (tag, change) in own.iter().flat_map(|(_, changes)| changes) {
            if !entered_tags.iter().any(|own| own.eq_ignore_ascii_case(tag)) {
                self.change_tag(tags, tag, *change);
            }
        }
        let late = InterruptedExit::of(entry, &before, tags);
        state.running[index].late_exit = InterruptedExit::joined(
            entry,
            state
                .interrupted_exits
                .iter()
                .filter(|exit| exit.installer == entry)
                .chain(&late),
        )
        .and_then(|exit| exit.without_replaced(|tag| self.group_mate_held(tag, tags)));
    }

    /// Another tag of the tag group of `tag` is in the tag state `tags`.
    fn group_mate_held(&self, tag: &str, tags: &[impl AsRef<str>]) -> bool {
        self.tag_group_mates(tag).iter().any(|mate| {
            !mate.eq_ignore_ascii_case(tag)
                && tags
                    .iter()
                    .any(|own| own.as_ref().eq_ignore_ascii_case(mate))
        })
    }

    /// The tags of the tag group of `tag`, `tag` among them; empty for a tag of no group.
    fn tag_group_mates(&self, tag: &str) -> &[String] {
        self.cage
            .tag_groups
            .iter()
            .find(|group| group.tags.iter().any(|mate| mate.eq_ignore_ascii_case(tag)))
            .map_or(&[][..], |group| group.tags.as_slice())
    }

    /// The first state activity of a running action that comes on in this pass and puts another
    /// main-hand option in use than `hand` (`SetActiveWeapon`), with that hand: the activities
    /// after it in the action read its slot ([`CageRunner::activities_of`]). Observed (live
    /// 2026-12-11, VM, a flail and shield in the first weapon slot, a life staff in the second;
    /// client trace `ownaction-body-20261211a`, 18:26:13 UTC): from the drawn staff the first
    /// weapon key started `Unsheathe_MainHand_1_UB`, and the client's own draw played `3099`
    /// (`Unsheathe_UpperBody` with `Shield_OH` and `From_Unarmed_OH`). The two tags come from the
    /// action's activities that test `TagInSlot Flail ACTIVE_MAIN_HAND_WEAPON`, after its
    /// `SetActiveWeapon main-hand-option-1`; the client read the flail there, so it reads them in
    /// their order. Its `SheatheWeapon` and `SetMannequinTagFromSource` of
    /// `ACTIVE_MAIN_HAND_WEAPON` before the `SetActiveWeapon` put the staff away. Ours read every
    /// activity with the staff in use, set neither tag, and played the plain draw (`1928`) and
    /// every block after it without the shield.
    fn hand_put_in_use(
        before: &[Option<On<StateCase>>],
        now: &[Option<On<StateCase>>],
        hand: &ActiveHand,
    ) -> Option<(usize, ActiveHand)> {
        before
            .iter()
            .zip(now)
            .enumerate()
            .find_map(|(at, (was, now))| match (was, now) {
                (None, Some(on)) => on
                    .case
                    .as_ref()
                    .and_then(|case| hand.after(case, true))
                    .filter(|moved| moved != hand)
                    .map(|moved| (at, moved)),
                _ => None,
            })
    }

    /// The ability parts of `running` in one activities pass, its fragment entry `row`, read in
    /// `world` before the pass's changes: a cast and the tag that guards it share one condition
    /// (Observed in the lists: `IceMagic_IceStorm_Cast` casts on `SpellCastIceStorm` and `Not Tag
    /// Shoot`, and sets `Shoot` on the same marker, so with the tag first the storm never casts).
    /// The entry is the one of the tags after the pass's tag changes, so a new action plays the
    /// entry of the tags it sets as it starts (Inferred from the lists: `Bow_Penetrating_Shoot`
    /// sets `PenetratingAim` as it starts, the ready action unsets it as it stops, and the
    /// `[Bow, PenetratingAim]` entry of its `Bow_Shoot_UpperBody` hits `Bow_Penetrating_Attack`
    /// where the `[Bow]` entry hits `BowAttack1`). They are the cooldowns of a fragment that
    /// started since the pass before ([`AbilityEffect::Cooldown`]), its strike
    /// ([`AbilityEffect::Strike`]; in no ability step a shot, [`AbilityEffect::Shot`], or a
    /// swing, [`AbilityEffect::Swing`]),
    /// the action casts
    /// whose condition came to hold (a targeting cast is the client's aim view and casts nothing:
    /// Observed in the table, every targeting cast's spell has another cast in its list), the cast
    /// and mana clips whose start passed since the pass before, and the heart rune charge once.
    fn ability_clips(
        &self,
        world: &RunnerWorld<'_>,
        running: &Running,
        row: Option<&FragmentRow>,
    ) -> Clips {
        let action = self.action(running.entry);
        let at = self.order[running.entry];
        let elapsed = running.fragment_elapsed_ms(world.state.clock_us);
        let cooldowns: Vec<String> = if running.clips_ms.is_none() {
            Self::fragment_cooldowns(action, &running.fragment)
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        let mut effects: Vec<AbilityEffect> = cooldowns
            .iter()
            .map(|ability| AbilityEffect::Cooldown {
                action: at,
                ability: ability.clone(),
                length: CooldownLength::Table,
            })
            .collect();
        if running.clips_ms.is_none()
            && let Some((hit, steer_until_ms)) =
                row.and_then(|row| Self::strike_of(action, row, world))
        {
            if running.is_step() {
                effects.push(AbilityEffect::Strike {
                    action: at,
                    hit: Box::new(hit),
                    steer_until_ms,
                    fragment_elapsed_ms: elapsed,
                });
            } else if is_shot(&hit) {
                effects.push(AbilityEffect::Shot {
                    action: at,
                    hit: Box::new(hit),
                    fragment_elapsed_ms: elapsed,
                });
            } else {
                effects.push(AbilityEffect::Swing {
                    action: at,
                    hit: Box::new(hit),
                    fragment_elapsed_ms: elapsed,
                });
            }
        }
        let casts_on: Vec<bool> = action
            .casts
            .iter()
            .map(|cast| cast.kind != CastKind::Targeting && cast.condition.holds_in(world))
            .collect();
        for ((cast, now), was) in action.casts.iter().zip(&casts_on).zip(&running.casts_on) {
            if *now && !*was {
                effects.push(AbilityEffect::Cast {
                    action: at,
                    spell: Box::new(cast.spell.clone()),
                    kind: cast.kind,
                    from_clip: false,
                });
            }
        }
        let started = |start_ms: u64| {
            start_ms <= elapsed && running.clips_ms.is_none_or(|done| start_ms > done)
        };
        if let Some(row) = row {
            for clip in row.casts.iter().filter(|clip| {
                started(clip.start_ms)
                    && clip
                        .condition
                        .as_ref()
                        .is_none_or(|condition| condition.holds_in(world))
            }) {
                effects.push(AbilityEffect::Cast {
                    action: at,
                    spell: Box::new(clip.spell.clone()),
                    kind: CastKind::Plain,
                    from_clip: true,
                });
            }
            effects.extend(
                row.mana_pays
                    .iter()
                    .filter(|pay| started(pay.start_ms))
                    .map(|pay| AbilityEffect::ManaPay {
                        action: at,
                        cost: pay.cost,
                    }),
            );
        }
        let charge = action
            .charge_take
            .as_ref()
            .filter(|take| !running.charge_taken && take.condition.holds_in(world));
        if let Some(take) = charge {
            effects.push(AbilityEffect::ChargeTake {
                action: at,
                amount: take.amount,
            });
        }
        Clips {
            casts_on,
            clips_ms: elapsed,
            charge_taken: running.charge_taken || charge.is_some(),
            cooldowns,
            effects,
        }
    }

    /// The strike of fragment row `row` as `action` starts to play it, in `world`: its hit with
    /// its held parts kept ([`BasicAttack::keep_held`]) and its case picked
    /// ([`BasicAttack::pick_case`]), and how long its root motion steers along the camera (the
    /// end of its [`STEER_MARKERS`] clips). None for a row with no hit, a hit whose case holds
    /// for no state (the flail slam's spheres need its upgrade or the kite shield), or a shot
    /// that the action's spell is ([`shot_is_spell`]).
    fn strike_of(
        action: &ListAction,
        row: &FragmentRow,
        world: &RunnerWorld<'_>,
    ) -> Option<(BasicAttack, f32)> {
        let hit = row.hit.as_ref()?;
        if shot_is_spell(action, hit) {
            return None;
        }
        let mut hit = hit.clone();
        hit.keep_held(|condition| condition.holds_in(world));
        if !hit.pick_case(|condition| condition.holds_in(world)) {
            return None;
        }
        // Marker ends of a few seconds at most.
        #[allow(
            clippy::cast_precision_loss,
            reason = "marker times are under a few seconds"
        )]
        let steer_until_ms = row
            .markers
            .iter()
            .filter(|marker| {
                STEER_MARKERS
                    .iter()
                    .any(|name| marker.name.eq_ignore_ascii_case(name))
            })
            .filter_map(|marker| marker.end_ms)
            .max()
            .unwrap_or(0) as f32;
        Some((hit, steer_until_ms))
    }

    /// The tag state before the reset activities of this record of the running actions at
    /// `stops` ([`RunnerState::reset_exits`]).
    fn tags_before_resets(state: &RunnerState, stops: &[usize]) -> Vec<String> {
        let mut tags = state.tags.clone();
        for exit in state.reset_exits.iter().filter(|exit| {
            stops
                .iter()
                .any(|index| state.running[*index].entry == exit.installer)
        }) {
            tags.retain(|tag| {
                !exit
                    .added
                    .iter()
                    .any(|added| added.eq_ignore_ascii_case(tag))
            });
            for tag in &exit.removed {
                if !tags.iter().any(|own| own.eq_ignore_ascii_case(tag)) {
                    tags.push(tag.clone());
                }
            }
        }
        tags
    }

    /// The tags the row and sequence choice of the running action `entry` reads from the tag
    /// state `tags`: in the record of its install, the state before the exit changes of the
    /// actions it stopped (`exits`, [`InterruptedExit`]), and while the fragment of its install
    /// plays, the state before the exit changes that came after its enter (`late_exit`,
    /// [`Running::late_exit`]); a tag the exits took out comes back only while no tag of its
    /// group is in the state.
    fn row_tags<'t>(
        &self,
        (exits, late_exit): (&'t [InterruptedExit], Option<&'t InterruptedExit>),
        entry: usize,
        tags: &[&'t str],
    ) -> Vec<&'t str> {
        let mut own = tags.to_vec();
        for exit in exits
            .iter()
            .filter(|exit| exit.installer == entry)
            .chain(late_exit)
        {
            own.retain(|tag| {
                !exit
                    .added
                    .iter()
                    .any(|added| added.eq_ignore_ascii_case(tag))
            });
            for tag in &exit.removed {
                let mates = self.tag_group_mates(tag);
                let held = |name: &str| own.iter().any(|own| own.eq_ignore_ascii_case(name));
                if !held(tag) && !mates.iter().any(|mate| held(mate)) {
                    own.push(tag.as_str());
                }
            }
        }
        own
    }

    /// The activities of `running`, which ends, that are on go off. Gives the tag changes they
    /// made, in their order.
    fn end_activities(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        running: &Running,
    ) -> Vec<(String, TagChange)> {
        self.cooldowns_off(
            state,
            running.entry,
            &mut running.cooldowns_on.clone(),
            false,
        );
        let mut tag_changes = Vec::new();
        for case in running
            .tags_on
            .iter()
            .flatten()
            .filter_map(|on| on.case.as_ref())
        {
            self.change_tag(&mut state.tags, &case.tag, case.on_exit);
            tag_changes.push((case.tag.clone(), case.on_exit));
        }
        for case in running
            .states_on
            .iter()
            .flatten()
            .filter_map(|on| on.case.as_ref())
        {
            self.change_state(state, frame, (case, None), false);
        }
        let action = self.action(running.entry);
        for (clear, on) in action.group_clears.iter().zip(&running.clears_on) {
            if *on && clear.on_exit {
                self.clear_group(state, &clear.group);
            }
        }
        tag_changes
    }

    /// The change of the state case `case` of the running action at `own` (`None`: an action
    /// that ended) as its activity comes on (`enter`) or goes off.
    fn change_state(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        (case, own): (&StateCase, Option<usize>),
        enter: bool,
    ) {
        match case {
            StateCase::SourceTags {
                source,
                slot,
                on_enter,
                on_exit,
            } => {
                let slot = resolve_slot(slot, state.active_slot, state.weapon_option.as_deref())
                    .to_owned();
                let change = if enter { *on_enter } else { *on_exit };
                let main_hand = source.eq_ignore_ascii_case(PAPERDOLL_SOURCE)
                    && MAIN_HAND_SLOTS.contains(&slot.as_str());
                for tag in frame.engine.source_tags(source, &slot) {
                    self.change_tag(&mut state.tags, &tag, change);
                    state.frame_tags_out.change(&frame.tags, &tag, change);
                    if main_hand {
                        Self::note_hand_source_tag(state, &tag, change);
                    }
                }
            }
            StateCase::Sheathe {
                slot,
                sheathe,
                on_enter,
                on_exit,
            } => {
                let sheathed = match if enter { on_enter } else { on_exit } {
                    TagChange::Set => *sheathe,
                    TagChange::Unset => !*sheathe,
                    TagChange::Keep => return,
                };
                let target = resolve_slot(slot, state.active_slot, state.weapon_option.as_deref())
                    .to_owned();
                state.sheathed.retain(|own| own != &target);
                if sheathed {
                    state.sheathed.push(target);
                }
                state.hand_moved = true;
            }
            StateCase::ClearInput {
                input,
                on_enter,
                on_exit,
            } => {
                if if enter { *on_enter } else { *on_exit } {
                    Self::clear_input(state, input);
                }
            }
            // Inferred: a toggled input that goes off reads off as a cleared one does.
            StateCase::ToggleOff { input } => {
                if enter {
                    Self::clear_input(state, input);
                }
            }
            // A main-hand option becomes the active slot, which follows the frame's slot as the
            // gear swaps; only another option (`heart-gem-slot`) is held apart. Observed (replay
            // of live 2026-12-08, record 2468): `Unsheathe_MainHand_2_UB` put option 2 (the ice
            // gauntlet) in use with no unset on exit; held as the option in use, it kept
            // `ACTIVE_MAIN_HAND_WEAPON` on option 2 after the gear swapped to the hatchet of
            // option 1, and the hatchet's aim set the gauntlet's `MagicGauntlet` and `Ice`. The
            // live server then took no weapon key (records 4427, 4441, 4729) and no sheathe key
            // (5599 to 5695); with the option following the gear, the replay took each one.
            StateCase::ActiveWeapon { .. } => {
                if let Some(hand) = ActiveHand::of(state).after(case, enter) {
                    state.active_slot = hand.slot;
                    state.weapon_option = hand.option;
                }
                state.hand_moved = true;
            }
            // No entry of the player lists of build 25810808 applies and removes one effect in
            // one step, so the order of the two kinds within a step is not seen.
            StateCase::StatusEffects(change) => {
                let (removes, applies) = if enter {
                    (&change.remove_on_enter, &change.apply_on_enter)
                } else {
                    (&change.remove_on_exit, &change.apply_on_exit)
                };
                state
                    .effect_changes
                    .extend(removes.iter().map(|effect| EffectChange::Remove {
                        effect: effect.clone(),
                        one_stack: change.one_stack,
                        owned_only: change.owned_only,
                    }));
                state
                    .effect_changes
                    .extend(applies.iter().cloned().map(EffectChange::Apply));
            }
            StateCase::ReactionFragment { table } => {
                if let (true, Some(index)) = (enter, own) {
                    self.play_reaction(state, frame, index, table);
                }
            }
            StateCase::ClearDamaged => {
                if enter {
                    state.damage = None;
                }
            }
            StateCase::Interactor { on_enter, on_exit } => {
                if let Some(can_interact) = if enter { on_enter } else { on_exit } {
                    state.interactor_disabled = !can_interact;
                }
            }
            StateCase::LoadedAmmo { on_enter, on_exit } => {
                if let Some(load) = if enter { on_enter } else { on_exit } {
                    state.ammo_loads.push(*load);
                }
            }
            // The fragment is the action's from its start ([`CageRunner::start_fragment`]); its
            // end ends the record's request.
            StateCase::EmoteController => {
                if !enter {
                    state.emote_ended = frame.engine.emote().map(|emote| emote.id);
                }
            }
            // Its enter ends the playing emote too (`FUN_14304e590` with 1).
            StateCase::BlockEmotes => {
                state.emotes_blocked = enter;
                if enter {
                    state.emote_ended = frame.engine.emote().map(|emote| emote.id);
                }
            }
        }
    }

    /// The rows of the reaction table at pak path `table`: the cage's own table when its file
    /// name is the one `table` names (`PlayerReactionTableHarness.sbs` for
    /// `playerreactiontableharness.actionlist`), else none.
    fn reaction_rows(&self, table: &str) -> &[ReactionRow] {
        let stem = |path: &str| {
            let name = path.rsplit('/').next().unwrap_or(path);
            name.split('.').next().unwrap_or(name).to_ascii_lowercase()
        };
        if stem(table) == stem(&self.cage.reaction_table) {
            &self.cage.reactions
        } else {
            &[]
        }
    }

    /// `SetReactionFragment`: the running action at `index` plays the fragment of the first row
    /// of `table` whose power level is the hit's (or every level) and whose tests hold for it; it
    /// plays on with its own when no row holds.
    fn play_reaction(
        &self,
        state: &mut RunnerState,
        frame: &CageFrame<'_>,
        index: usize,
        table: &str,
    ) {
        let power_level = state.damage.as_ref().map(|damage| damage.power_level);
        let fragment = {
            let world = RunnerWorld::of(self, state, frame).of_running(index);
            self.reaction_rows(table)
                .iter()
                .find(|row| {
                    row.power_level
                        .is_none_or(|level| Some(level) == power_level)
                        && row.condition.holds_in(&world)
                })
                .map(|row| row.fragment.clone())
        };
        let Some(fragment) = fragment else {
            return;
        };
        let tags = self.tag_state(&state.tags, &state.frame_tags_out, frame);
        let entry = state.running[index].entry;
        let row = self.row(entry, &fragment, &tags, None);
        let scopes = row.map_or_else(
            || state.running[index].scopes.clone(),
            |row| row.scopes.clone(),
        );
        // A fragment with a `CanTransition` marker holds to it; the others end at the hit's
        // stun ([`FragmentEnd::Stunned`]).
        let holds_to_marker = row.is_some_and(|row| {
            row.markers
                .iter()
                .any(|marker| marker.name.eq_ignore_ascii_case(CAN_TRANSITION_MARKER))
        });
        let stun_ms = state.damage.as_ref().map_or(0, |damage| damage.stun_ms);
        let fragment_end = if stun_ms == 0 || holds_to_marker {
            FragmentEnd::Reached
        } else {
            FragmentEnd::Stunned(stun_ms)
        };
        self.switch_fragment(state, index, fragment, scopes);
        state.running[index].fragment_end = fragment_end;
    }

    /// Sets or unsets tag `tag` in the actions' tags `own` as `change` says: a tag set puts out
    /// the other tags of its group (a group's tags share one value of the tag state).
    fn change_tag(&self, own: &mut Vec<String>, tag: &str, change: TagChange) {
        match change {
            TagChange::Set => {
                if let Some(group) = self
                    .cage
                    .tag_groups
                    .iter()
                    .find(|group| group.tags.iter().any(|own| own.eq_ignore_ascii_case(tag)))
                {
                    own.retain(|held| {
                        held.eq_ignore_ascii_case(tag)
                            || !group
                                .tags
                                .iter()
                                .any(|mate| mate.eq_ignore_ascii_case(held))
                    });
                }
                if !own.iter().any(|held| held.eq_ignore_ascii_case(tag)) {
                    own.push(tag.to_owned());
                }
            }
            TagChange::Unset => own.retain(|held| !held.eq_ignore_ascii_case(tag)),
            TagChange::Keep => {}
        }
    }

    /// Input `input` reads off for the rest of the record and leaves the input history
    /// ([`RunnerState::history`]).
    fn clear_input(state: &mut RunnerState, input: &str) {
        for record in &mut state.history {
            record.retain(|own| !own.eq_ignore_ascii_case(input));
        }
    }

    /// Every tag of the tag group named `group` (any case) goes off.
    fn clear_group(&self, state: &mut RunnerState, group: &str) {
        if let Some(group) = self
            .cage
            .tag_groups
            .iter()
            .find(|own| own.name.eq_ignore_ascii_case(group))
        {
            state
                .tags
                .retain(|own| !group.tags.iter().any(|tag| tag.eq_ignore_ascii_case(own)));
        }
    }

    /// Whether the running action `running` has [`ATTACK_ACTION_TAG`] set by a tag activity
    /// that is on and whose start change is made.
    fn sets_attack_action(running: &Running) -> bool {
        running.tags_on.iter().flatten().any(|on| {
            on.started
                && on.case.as_ref().is_some_and(|case| {
                    case.on_enter == TagChange::Set
                        && case.tag.eq_ignore_ascii_case(ATTACK_ACTION_TAG)
                })
        })
    }

    /// The tags the body layer's row and sequence choice reads from the tag state `tags`: all of
    /// them, but [`ATTACK_ACTION_TAG`] while only running actions of grid alias
    /// [`UPPER_BODY_ATTACK_ALIAS`] set it. Every other reader (the upper-body layer, the
    /// conditions) keeps the tag.
    ///
    /// Observed (retail own records, `seqmine-2026-11-17/attackseq3`): no body row with
    /// `AttackAction` played in 2,928 of 2,928 own records while an `UpperBodyAttack` action
    /// that sets the tag played (the ice gauntlet's `Ability_IceMagic_Primary` 1,267 and
    /// `Ability_IceMagic_Heavy` 79; `Attack_Primary_Upperbody_C1` and `_C2` and the void
    /// gauntlet's `DecayingOrb`, `EssenceRupture` and `DrainingTether` 1,582). Each of the 175
    /// body strafe starts seen while the ice charge (119), light (53) or heavy (3) played was the
    /// plain `Strafe_MagicGauntlet_Ice` (wire `1522`), up to 31 records after the attack's start,
    /// never `Strafe_MagicGauntlet_Ice_AttackAction` (`1108`). Observed
    /// (patched client trace, live play 2026-12-09, records 6567 to 7405): the client's own body
    /// layer played the plain strafe (`1521`) through the ice charge and light, and the
    /// `AttackAction` strafe (`1107`) only after the server's take-over. Observed: retail played
    /// `1108` while `Ability_IceMagic_IceStorm_Cast` (grid alias `Aim`) played under
    /// `IceMagic_IceStorm` (93 own records). Inferred: the mechanism, as the lists set the tag
    /// as each action starts and take it off only at a `CanTransition` marker, which these
    /// fragments do not have; the client code that keeps the tag from the body layer is
    /// Unknown. Open: `Ability_IceMagic_WindChill_Outro` (alias `Aim`) played the plain strafe
    /// in 65 of 65 retail starts, where this rule keeps `1108`.
    fn body_row_tags<'t>(&self, running: &[Running], tags: &[&'t str]) -> Vec<&'t str> {
        let upper_attack = |running: &&Running| {
            self.alias_of[running.entry].is_some_and(|alias| {
                self.cage.aliases[alias].eq_ignore_ascii_case(UPPER_BODY_ATTACK_ALIAS)
            })
        };
        let (upper_setters, other_setters): (Vec<&Running>, Vec<&Running>) = running
            .iter()
            .filter(|running| Self::sets_attack_action(running))
            .partition(upper_attack);
        if upper_setters.is_empty() || !other_setters.is_empty() {
            return tags.to_vec();
        }
        tags.iter()
            .copied()
            .filter(|tag| !tag.eq_ignore_ascii_case(ATTACK_ACTION_TAG))
            .collect()
    }

    /// Step 5: the layers that play. Each running action plays the row and the sequence of the
    /// tag state, or the ones it played in the record before while none holds
    /// ([`Self::row_index`]), and keeps them for the record after ([`Running::row`],
    /// [`Running::sequence`]); the aim layer keeps its sequence where only the fragment's entry
    /// with no tags holds (Observed, retail own records 2026-12-16 b and d: the plain `Aim`, 386,
    /// played in 0 of 5,802 aim records, and a musket hip aim ended on `Aim_2H_Ranged_HipAim`,
    /// 415, in 19 of 19; live 2026-12-17 record 741: the server's 386 as `HipAim` went off made
    /// the take-over that wiped the client's own reload); the body layer reads the tag state of [`Self::body_row_tags`], and
    /// an action in the record of its install the state before the exits it made
    /// ([`Self::row_tags`]).
    fn layers(&self, state: &mut RunnerState, frame: &CageFrame<'_>) -> Vec<LayerPlay> {
        let drawn_frame = Self::drawn_hand_frame(state, frame);
        let frame = drawn_frame.as_ref().unwrap_or(frame);
        let all_tags = self.tag_state(&state.tags, &state.frame_tags_out, frame);
        let body_tags = self.body_row_tags(&state.running, &all_tags);
        let mut plays: Vec<LayerPlay> = Vec::new();
        let mut body_clip = None;
        for running in &mut state.running {
            let on_body = self
                .slayer_state(running)
                .is_some_and(|(layer, _)| layer == BODY_LAYER);
            let late_exit = running.late_exit.clone();
            let tags = self.row_tags(
                (&state.interrupted_exits, late_exit.as_ref()),
                running.entry,
                if on_body { &body_tags } else { &all_tags },
            );
            let tags = tags.as_slice();
            running.row = self.row_index(running.entry, &running.fragment, tags, running.row);
            // An asking action shows the fragment its transition clip asked for ([`TransitionAsk`]).
            let shown = state
                .transition_asks
                .iter()
                .find(|ask| ask.asker == running.entry)
                .map_or(&running.fragment, |ask| &ask.fragment);
            let chosen = self.slayer.sequence_for(
                jumped_fragment(
                    landed_fragment(shown, running.from_jump),
                    running.strafe_jump,
                ),
                &Self::sequence_tags(tags),
            );
            let on_aim = self
                .slayer_state(running)
                .is_some_and(|(layer, _)| layer == AIM_LAYER);
            running.sequence = match (chosen, running.sequence) {
                (Some(chosen), Some(played)) if on_aim && self.slayer.is_tagless(chosen) => {
                    Some(played)
                }
                (chosen, played) => chosen.or(played),
            };
            let Some((layer, slayer_state)) = self.slayer_state(running) else {
                continue;
            };
            if layer == BODY_LAYER
                && let Some(sequence) = running.sequence
            {
                if let Some(before) = state.body_clip
                    && running.installed_us == state.clock_us
                    && before.entry != running.entry
                    && (before.state, before.sequence) == (slayer_state, sequence)
                {
                    running.layer_start_us = before.start_us;
                }
                body_clip = Some(BodyClip {
                    entry: running.entry,
                    state: slayer_state,
                    sequence,
                    start_us: running.layer_start_us,
                });
            }
            let play = LayerPlay {
                layer,
                state: slayer_state,
                sequence: running.sequence,
                fragment: shown.clone(),
                started_ms: clock_ms(running.layer_start_us),
            };
            match plays.iter_mut().find(|own| own.layer == layer) {
                Some(own) => *own = play,
                None => plays.push(play),
            }
        }
        let upper_cleared = plays.iter().any(|play| {
            play.layer == BODY_LAYER
                && (UPPER_CLEARED_BODY_STATES.contains(&play.state)
                    || play
                        .fragment
                        .eq_ignore_ascii_case(UPPER_CLEARED_BODY_FRAGMENT))
        });
        state.tails.retain(|tail| {
            !upper_cleared && !plays.iter().any(|play| play.layer == tail.play.layer)
        });
        plays.extend(
            state
                .tails
                .iter()
                .filter(|tail| !tail.played_out)
                .map(|tail| tail.play.clone()),
        );
        // The held body play ([`RunnerState::body_held`]) shows its fragment in the record's tag
        // state. Observed (live 2026-12-17, client trace record 889): an aim press with the
        // musket sheathed in `Sprint_Start` (`2793`) drew it, and the client's held sprint start
        // played `Sprint_Start_2H_Ranged` (`1854`) under the gun's raise in that record; ours kept
        // `2793`, and the take-over cost the client its aim.
        if !plays.iter().any(|play| play.layer == BODY_LAYER)
            && let Some(held) = &state.body_held
        {
            let sequence = self
                .slayer
                .sequence_for(&held.fragment, &Self::sequence_tags(&body_tags))
                .or(held.sequence);
            plays.push(LayerPlay {
                sequence,
                ..held.clone()
            });
        }
        if !upper_cleared && !plays.iter().any(|play| play.layer == UPPER_LAYER) {
            plays.push(LayerPlay {
                layer: UPPER_LAYER,
                state: UPPER_REST_STATE,
                sequence: None,
                fragment: String::new(),
                started_ms: state.now_ms(),
            });
        }
        plays.sort_by_key(|play| play.layer);
        state.body_clip = body_clip;
        let strafe_jump = state.running.iter().any(|running| running.strafe_jump);
        Self::hold_jump_through_fall(state, &mut plays, strafe_jump);
        plays
    }

    /// A fall right after a jump keeps showing the jump's full-body play until
    /// [`JUMP_FALL_HOLD_MS`] after the jump's start; from then the fall plays from that record.
    /// A landing or any other state ends the hold at once. `strafe_jump`: the jump that plays is
    /// a strafe jump ([`Running::strafe_jump`]), whose landing plays [`STRAFE_JUMP_LANDED_FRAGMENTS`].
    fn hold_jump_through_fall(state: &mut RunnerState, plays: &mut [LayerPlay], strafe_jump: bool) {
        let now_ms = state.now_ms();
        let Some(body) = plays.iter_mut().find(|play| play.layer == BODY_LAYER) else {
            state.jump_hold = JumpHold::None;
            return;
        };
        if body.state == JUMP_STATE {
            state.jump_hold = JumpHold::Jump(body.clone(), strafe_jump);
            return;
        }
        if body.state != FALL_STATE {
            state.jump_hold = JumpHold::None;
            return;
        }
        match &state.jump_hold {
            JumpHold::Jump(jump, _)
                if now_ms.saturating_sub(jump.started_ms) < JUMP_FALL_HOLD_MS =>
            {
                *body = jump.clone();
            }
            JumpHold::Jump(..) => {
                body.started_ms = now_ms;
                state.jump_hold = JumpHold::Fall(now_ms);
            }
            JumpHold::Fall(started_ms) => body.started_ms = *started_ms,
            JumpHold::None => {}
        }
    }
}

/// The smallest parts of `condition` that do not hold in `world`, into `failing`.
fn failing_parts(condition: &Condition, world: &dyn CageWorld, failing: &mut Vec<String>) {
    if condition.holds_in(world) {
        return;
    }
    match condition {
        Condition::All(parts) => {
            for part in parts {
                failing_parts(part, world, failing);
            }
        }
        other => failing.push(format!("{other:?}")),
    }
}

/// The setting of the sprint input mode branches of the grid rules.
const SPRINT_INPUT_MODE_SETTING: &str = "Sprint_InputMode_PressAndHold";

/// `condition` without the `Any` branches that test [`SPRINT_INPUT_MODE_SETTING`]. Only rule 47
/// (Sprint to Nav) has them: branch 8 (the setting off and `sprint_hold` on) and branch 9 (the
/// setting on and `sprint_hold` off). Inferred: neither lets Nav in on retail. Two traced
/// retail runs (2026-12-14, keys and a game pad, mask `0x97c9`, so the setting is on) sprinted
/// 2,214 and more records with `sprint_hold` off and 12 with it on, and every one of the 44
/// forced Sprint to Nav switches came on the first record with the stick below 0.84 and no
/// move key (branch 5). Why the client does not take the two branches is Unknown.
fn without_sprint_input_mode(condition: &Condition) -> Condition {
    match condition {
        Condition::All(parts) => {
            Condition::All(parts.iter().map(without_sprint_input_mode).collect())
        }
        Condition::Any(parts) => Condition::Any(
            parts
                .iter()
                .filter(|part| !tests_sprint_input_mode(part))
                .map(without_sprint_input_mode)
                .collect(),
        ),
        Condition::Not(part) => Condition::Not(Box::new(without_sprint_input_mode(part))),
        other => other.clone(),
    }
}

/// Whether `condition` tests [`SPRINT_INPUT_MODE_SETTING`] anywhere.
fn tests_sprint_input_mode(condition: &Condition) -> bool {
    match condition {
        Condition::All(parts) | Condition::Any(parts) => parts.iter().any(tests_sprint_input_mode),
        Condition::Not(part) => tests_sprint_input_mode(part),
        Condition::Other(test) => {
            test.name == PLAYER_SETTING_TEST
                && test.attribute(SETTING_NAME_ATTRIBUTE) == Some(SPRINT_INPUT_MODE_SETTING)
        }
        _ => false,
    }
}

/// Whether the grid cell `rule` lets a new action start over a running one (findings 6.2 step 4
/// and 6.4, the hook `FUN_144848ef0`): no cell (`Invalid`) and `Never` do not, `Always` does,
/// a condition cell does when its `Condition` holds.
fn cell_lets(rule: Option<&GridRule>, world: &dyn CageWorld) -> bool {
    rule.is_some_and(|rule| match rule.transition {
        RuleTransition::Never => false,
        RuleTransition::Always => true,
        RuleTransition::OnCondition => rule
            .condition
            .as_ref()
            .is_some_and(|condition| condition.holds_in(world)),
    })
}

/// Whether the condition cell `rule` keeps the new action's wish while its `Condition` fails:
/// its `BufferCondition` holds (findings 6.4). A `Never` cell keeps none.
fn cell_buffers(rule: Option<&GridRule>, world: &dyn CageWorld) -> bool {
    rule.is_some_and(|rule| {
        rule.transition == RuleTransition::OnCondition
            && rule
                .buffer
                .as_ref()
                .is_some_and(|buffer| buffer.holds_in(world))
    })
}

/// The world the conditions of a runner read: the runner's own state (tags, inputs, markers,
/// running actions and fragments) and, for every other test, the server's.
#[derive(Clone)]
struct RunnerWorld<'r> {
    runner: &'r CageRunner,
    state: &'r RunnerState,
    frame: &'r CageFrame<'r>,
    /// The running action whose condition is tested (its place in the running list): a test
    /// with `UseHostActionFragment` reads its fragment.
    own: Option<usize>,
    /// The held attack key's `attack_primary_virtual` reads off ([`RunnerState::input_in`]):
    /// for a transition clip with a key lockout, and while an upper layer plays the tail of an
    /// action installed after the newest press ([`LayerTail`]).
    presses_only: bool,
    /// The runner clock whose clips the marker tests see, microseconds. `IfMannequinMarker`
    /// (`FUN_142c36370`, Observed) reads a count per character of the running clips of the
    /// marker's name (ALC vfunc `0x578`), and the clips install in the controller update of each
    /// client frame (`FUN_144849240`), after its action update (`FUN_14484c2d0`: the queue, the
    /// grid rules, and `FUN_14484d5f0` for each installed action: its deactivation and
    /// activities). Observed (`FUN_146dea220`): a clip installs in the update whose summed frame
    /// time reaches its start, with no look-ahead (findings 6.27 of `2026-12-03-cage-engine.md`).
    /// So an activation, a deactivation or a grid rule sees the clips installed by the start of
    /// the record ([`RunnerState::record_start_us`]); a fragment that starts in the record shows
    /// its markers of 0 ms; a transition clip's condition, the activities and casts of the
    /// running actions ([`CageRunner::activities_of`]) and the readers after the record see this
    /// record's clips ([`RunnerWorld::with_clips_now`]). Observed (retail own ledgers,
    /// `seqmine-2026-11-17/attackseq3`): the bow's `AimPose` started 1 record after its hip shot
    /// in 247 of 247 hip shots; it needs `HipAim`, which a tag activity of the hip shot sets on
    /// its `EnableAiming` marker at 2/30 s, so that activity saw the marker in the record that
    /// reached it. Inferred: the activities tick (`FUN_142a689f0`) runs after the clips install.
    /// Observed (retail own rifle ledgers, findings 6.12): the musket's reload starts 8 records
    /// after the shot's start record on the shot's `ForceReload` marker at 8/30 s. Observed
    /// (patched client trace, live play 2026-12-08 19:42 to 21:22 UTC): the client left
    /// `Land_Sprint_Diagonal` on its `CanTransition` marker (100 ms, grid rule `Land` to `Nav`)
    /// one record after the server in 5 of 5 landings, and each of those made a take-over.
    clips_us: u64,
    /// The slots (resolved, as [`RunnerState::sheathed`] holds them) that the state activities
    /// of the activities pass put away: `IfItemSheathed` reads them sheathed for the pass's tag
    /// activities ([`CageRunner::activities_of`]).
    sheathing: &'r [String],
    /// The main-hand option in use that the slot aliases name: the state's, or the one an
    /// earlier activity of the pass put in use ([`CageRunner::activities_of`]).
    hand: ActiveHand,
    /// The actions' tags the tag tests read: the state's, or those of the first queue walk
    /// ([`RunnerState::end_exits`]).
    tags: Cow<'r, [String]>,
    /// Every `IfFragmentDone` reads not done: whether a deactivation holds by its other tests
    /// ([`CageRunner::ends_by_fragment_done`]).
    fragments_undone: bool,
}

impl<'r> RunnerWorld<'r> {
    fn of(runner: &'r CageRunner, state: &'r RunnerState, frame: &'r CageFrame<'r>) -> Self {
        Self {
            runner,
            state,
            frame,
            own: None,
            presses_only: state.tails.iter().any(|tail| {
                state
                    .press_us
                    .is_none_or(|press_us| press_us < tail.running.installed_us)
            }),
            clips_us: state.record_start_us,
            sheathing: &[],
            hand: ActiveHand::of(state),
            tags: Cow::Borrowed(&state.tags),
            fragments_undone: false,
        }
    }

    /// The same world, where no fragment is done ([`RunnerWorld::fragments_undone`]).
    fn with_fragments_undone(self) -> Self {
        Self {
            fragments_undone: true,
            ..self
        }
    }

    /// The world of the record's first queue walk: its tag tests read the tags before the
    /// exits of the actions whose deactivation finished them ([`RunnerState::end_exits`]).
    fn of_queue(runner: &'r CageRunner, state: &'r RunnerState, frame: &'r CageFrame<'r>) -> Self {
        Self {
            tags: state
                .end_exits
                .as_ref()
                .map_or(Cow::Borrowed(&state.tags[..]), |exits| {
                    Cow::Owned(exits.undone(&state.tags))
                }),
            ..Self::of(runner, state, frame)
        }
    }

    /// The same world, where the slot aliases name the main-hand option of `hand`
    /// ([`RunnerWorld::hand`]).
    fn with_hand(self, hand: ActiveHand) -> Self {
        Self { hand, ..self }
    }

    /// The same world, where the slots `sheathing` read sheathed ([`RunnerWorld::sheathing`]).
    fn with_sheathing(self, sheathing: &'r [String]) -> Self {
        Self { sheathing, ..self }
    }

    /// The world of the controller update and of the readers after the record: its marker
    /// tests see the clips installed in this record ([`RunnerWorld::clips_us`]).
    fn with_clips_now(self) -> Self {
        Self {
            clips_us: self.state.clock_us,
            ..self
        }
    }

    /// The world of the grid cells that `entry` asks through: a wish that a cell's buffer
    /// condition kept from the record before ([`RunnerState::kept`]) meets the cell's condition
    /// with this record's clips ([`RunnerWorld::with_clips_now`]); a new ask with the clips
    /// installed by the record's start. Observed (retail client traces 2026-12-16 a, b and d):
    /// a roll with the aim key held handed over to the aim after 6 or 7 records in 22 of 22
    /// (cell `Dodge -> Aim`: `CanAttackCancel` at 267 ms, buffered on `CanBufferAttack`), and
    /// the client took the aim in the record whose end reaches the marker; ours took it a
    /// record later (live 2026-12-17 20:19:26 UTC, records 3505 to 3513, and 20:20:05,
    /// records 4664 to 4672: the client took ours over and went to sprint after each roll).
    /// Live record 3132: the client left `Land_SprintV2` for the aim (cell `Land -> Aim`,
    /// buffered on `CanBuffer`) a record before ours. A cell with no buffer condition
    /// (`Land -> Nav`) keeps the record-start clips. Inferred: the client tests a buffered
    /// wish again after the frame's clip update.
    fn of_wish(self, state: &RunnerState, entry: usize) -> Self {
        if state.kept.contains(&entry) {
            self.with_clips_now()
        } else {
            self
        }
    }

    /// The same world, where only a record's own press of the attack key gives
    /// `attack_primary_virtual` ([`RunnerWorld::presses_only`]).
    fn of_presses(self) -> Self {
        Self {
            presses_only: true,
            ..self
        }
    }

    /// The world of the running action at `index` of the running list.
    fn of_running(self, index: usize) -> Self {
        Self {
            own: Some(index),
            ..self
        }
    }

    /// Bit `bit` of the input record's flags is on.
    const fn record_flag(&self, bit: u32) -> bool {
        self.frame.record_flags >> bit & 1 == 1
    }

    /// `IfPlayerSetting`: the setting's bit of the settings mask, the game pad name's while the
    /// record's game pad flag is on and the test names one; false for a name the list does not
    /// hold (Observed, findings `2026-12-03-player-settings.md`: `FUN_142c46d70`).
    fn player_setting(&self, test: &EngineTest) -> bool {
        let gamepad = self.record_flag(GAMEPAD_FLAG_BIT);
        let name = test
            .attribute(GAMEPAD_SETTING_ATTRIBUTE)
            .filter(|name| gamepad && !name.is_empty())
            .or_else(|| test.attribute(SETTING_NAME_ATTRIBUTE))
            .unwrap_or_default();
        self.runner.setting_on(self.frame.settings, name)
    }

    /// `IfAliasStatus`: an action of that grid alias is in the status, for the time
    /// ([`Self::status_of`]).
    fn alias_status(&self, test: &EngineTest) -> bool {
        let Some(alias) = test.attribute(GRID_ALIAS_ATTRIBUTE) else {
            return false;
        };
        self.alias_in(
            alias,
            ActionPhase::of(test.attribute(STATUS_ATTRIBUTE)),
            TimeTest::parse(
                test.attribute(ACTIVE_TIME_ATTRIBUTE),
                test.attribute(ACTIVE_TIME_COMPARISON_ATTRIBUTE),
            ),
        )
    }

    /// An action of grid alias `alias` is in `status`, for a time `time` passes
    /// ([`Self::status_of`]).
    fn alias_in(&self, alias: &str, status: ActionPhase, time: Option<TimeTest>) -> bool {
        self.status_of(
            |entry| {
                self.runner.alias_of[entry]
                    .is_some_and(|own| self.runner.cage.aliases[own].eq_ignore_ascii_case(alias))
            },
            status,
            time,
        )
    }

    /// An action that `matches` takes is in `status`, for a time `time` passes: since it was
    /// installed, since it began to wait, since it stopped (in no status: since one last
    /// stopped, or since the runner started); an action that stopped in this record is exiting.
    /// The runner keeps no finished action: an action that stops is exiting in its record and in
    /// no status after (Inferred from `playeractions_mount`: `MountIdle` and `MountFidgets` read
    /// `None` once they stopped), so `Finished` never holds (no player list tests it).
    fn status_of(
        &self,
        matches: impl Fn(usize) -> bool,
        status: ActionPhase,
        time: Option<TimeTest>,
    ) -> bool {
        let now = self.state.clock_us;
        let installed = self
            .state
            .running
            .iter()
            .filter(|running| matches(running.entry))
            .map(|running| running.installed_us)
            .min();
        let pending = self
            .state
            .pending
            .iter()
            .filter(|(entry, _)| matches(*entry))
            .map(|(_, since)| *since)
            .min();
        let exiting = self.state.exiting.iter().any(|entry| matches(*entry));
        let since = match status {
            ActionPhase::Installed => installed,
            ActionPhase::Pending => pending,
            ActionPhase::Exiting => exiting.then_some(now),
            ActionPhase::Finished => None,
            ActionPhase::None => {
                (installed.is_none() && pending.is_none() && !exiting).then(|| {
                    self.state
                        .ended_us
                        .iter()
                        .filter(|(entry, _)| matches(**entry))
                        .map(|(_, ended)| *ended)
                        .max()
                        .unwrap_or_default()
                })
            }
        };
        since.is_some_and(|since| time.is_none_or(|time| time.holds(span_ms(since, now))))
    }

    fn rows(&self) -> impl Iterator<Item = (&'r Running, Option<&'r FragmentRow>)> + '_ {
        let tags = self
            .runner
            .tag_state(&self.state.tags, &self.state.frame_tags_out, self.frame);
        self.state.running.iter().map(move |running| {
            (
                running,
                self.runner
                    .row(running.entry, &running.fragment, &tags, running.row),
            )
        })
    }
}

impl CageWorld for RunnerWorld<'_> {
    fn tag(&self, tag: &str) -> bool {
        self.runner
            .tag_state(&self.tags, &self.state.frame_tags_out, self.frame)
            .iter()
            .any(|own| own.eq_ignore_ascii_case(tag))
            || self.frame.engine.tag(tag)
    }

    /// A clip of a running fragment sets the marker by the clock [`RunnerWorld::clips_us`].
    fn marker(&self, marker: &str) -> bool {
        self.rows().any(|(running, row)| {
            let elapsed = running.fragment_elapsed_ms(self.clips_us);
            row.is_some_and(|row| {
                row.markers.iter().any(|own| {
                    own.name.eq_ignore_ascii_case(marker)
                        && own.start_ms <= elapsed
                        && own.end_ms.is_none_or(|end_ms| elapsed < end_ms)
                })
            })
        })
    }

    fn input(&self, input: &str) -> bool {
        self.state.input_in(0, input, self.presses_only) && self.input_may_hold(input)
    }

    /// Whether the condition of virtual input `input` ([`PlayerCage::virtual_inputs`]) can hold
    /// now for some inputs ([`Condition::may_hold_in`]); an input with no virtual input list
    /// can. The record's bit of a virtual input is not its condition: a hatchet's throw aim
    /// (tag `Aim`) had `attack_primary_virtual` in the press record, and the client started no
    /// attack (live 2026-12-08, records 5249 to 5326: the client's lower body stayed `Idle`
    /// while the server ran `Attack_Start_Charge` to `Attack_Primary_Strike3`). The record's bit
    /// still counts where the condition hangs on an input, as the client's own input of a
    /// virtual input is Unknown. The tags are this record's, for a record before it too.
    fn input_may_hold(&self, input: &str) -> bool {
        self.runner
            .virtual_input(input)
            .is_none_or(|condition| condition.may_hold_in(self))
    }

    /// The input is on in this record or in one of the `BackTicks` records before it (the input
    /// history; a cleared input left it) while its virtual input can hold
    /// ([`CageWorld::input_may_hold`]), and its cancel input is on in no newer record
    /// (Inferred from the 8 uses of `BackTickCancelInput`: the newer of two weapon slot keys
    /// wins).
    fn input_test(&self, test: &InputTest) -> bool {
        let on = |back: usize, input: &str| self.state.input_in(back, input, self.presses_only);
        let records = usize::try_from(test.back_ticks)
            .unwrap_or(usize::MAX)
            .saturating_add(1)
            .min(self.state.history.len());
        let Some(found) = (0..records).find(|back| on(*back, &test.name)) else {
            return false;
        };
        self.input_may_hold(&test.name)
            && test.cancel.as_ref().is_none_or(|cancel| {
                !self.input_may_hold(cancel) || !(0..found).any(|back| on(back, cancel))
            })
    }

    /// An action of that name (in any list) is in `status`, for the time ([`Self::status_of`]).
    fn action_status(&self, action: &str, status: ActionPhase, time: Option<TimeTest>) -> bool {
        self.status_of(
            |entry| self.runner.action(entry).name.eq_ignore_ascii_case(action),
            status,
            time,
        )
    }

    /// A running action plays the fragment (`None`: the testing action's own), for a time `time`
    /// passes since the fragment started.
    fn fragment_playing(&self, fragment: Option<&str>, time: Option<TimeTest>) -> bool {
        let own = self.own.and_then(|index| self.state.running.get(index));
        fragment
            .or(own.map(|running| running.fragment.as_str()))
            .is_some_and(|fragment| {
                self.state.running.iter().any(|running| {
                    running.fragment.eq_ignore_ascii_case(fragment)
                        && time.is_none_or(|time| {
                            time.holds(running.fragment_elapsed_ms(self.state.clock_us))
                        })
                })
            })
    }

    fn fragment_done(&self, fragment: Option<&str>, exit_offset_ms: u32) -> bool {
        if self.fragments_undone {
            return false;
        }
        let own = self.own.and_then(|index| self.state.running.get(index));
        if fragment.is_none()
            && !holds_a_move(self.state, self.frame)
            && own.is_some_and(|running| {
                let name = &self.runner.action(running.entry).name;
                ROLL_ACTIONS
                    .iter()
                    .any(|roll| name.eq_ignore_ascii_case(roll))
            })
        {
            return true;
        }
        let fragment = fragment.or(own.map(|running| running.fragment.as_str()));
        self.rows().any(|(running, row)| {
            fragment.is_some_and(|fragment| running.fragment.eq_ignore_ascii_case(fragment))
                && row.is_some_and(|row| {
                    row.done_at(
                        running.fragment_time(self.state),
                        exit_offset_ms,
                        running.fragment_end,
                    )
                })
        })
    }

    fn damaged_by_angle(&self, min_deg: i32, max_deg: i32, tolerance_centi_deg: i32) -> bool {
        self.state
            .damage
            .as_ref()
            .is_some_and(|damage| damage.from_side(min_deg, max_deg, tolerance_centi_deg))
    }

    /// `IfActiveAbilityMoveName`: with hold ticks, the active move's key was down in that many
    /// records or more from its press, whatever ability it names (Observed: the client's test
    /// `FUN_142becd50` reads the hold count of the current move slot and not the name when the
    /// hold ticks are 1 or more); else the active move names the ability and was pressed in this
    /// record or in one of the `BackTicks` records before it. A cleared move names nothing.
    fn ability_move(&self, ability: &str, back_ticks: u32, hold_ticks: u32) -> bool {
        self.state.active_move.is_some_and(|active| {
            !active.cleared
                && if hold_ticks > 0 {
                    active.held >= hold_ticks
                } else {
                    active.ability == lowercase_crc32(ability)
                        && self.state.records.saturating_sub(active.record) <= u64::from(back_ticks)
                }
        })
    }

    /// The engine's cooldowns, and those the actions started in this record
    /// ([`RunnerState::cooldowns_started`], the newest of the ability): any of them, or with
    /// `IsInfinite` only an endless one.
    fn cooldown(&self, test: &CooldownTest) -> bool {
        let started = self
            .state
            .cooldowns_started
            .iter()
            .rev()
            .find(|(ability, _)| ability.eq_ignore_ascii_case(&test.ability))
            .map(|&(_, length)| length);
        match started {
            Some(length) => !test.infinite || length == CooldownLength::Endless,
            None => self.frame.engine.cooldown(test),
        }
    }

    fn mana_cost(&self, cost: &str, compare: ManaCompare) -> bool {
        self.frame.engine.mana_cost(cost, compare)
    }

    fn charge_amount(&self, compare: ManaCompare, value: u32) -> bool {
        self.frame.engine.charge_amount(compare, value)
    }

    fn status_effect(&self, test: &StatusTest) -> bool {
        self.frame.engine.status_effect(test)
    }

    fn ability_active(&self, ability: &str) -> bool {
        self.frame.engine.ability_active(ability)
    }

    /// The slot (resolved: [`resolve_slot`]) passes the test ([`SlotTest::holds`]): a main hand
    /// option is active while it is the runner's active slot (Inferred from the uses:
    /// `Not IfItemInSlot MAIN_HAND_OPTION_2 RequireSlotActive` next to the slot's key asks for a
    /// switch to it).
    fn item_in_slot(&self, test: &SlotTest) -> bool {
        let resolved = self.hand.resolve(&test.slot);
        test.holds(
            || self.frame.engine.slot_holds_item(resolved),
            || {
                MAIN_HAND_SLOTS
                    .get(usize::from(self.hand.slot))
                    .is_some_and(|slot| slot.eq_ignore_ascii_case(resolved))
            },
        )
    }

    fn tag_in_slot(&self, tag: &str, slot: &str) -> bool {
        let resolved = self.hand.resolve(slot);
        self.frame.engine.tag_in_slot(tag, resolved)
    }

    fn config_var(&self, variable: &str) -> bool {
        self.frame.engine.config_var(variable)
    }

    fn required_equipment(&self, classes: &[String]) -> bool {
        self.frame.engine.required_equipment(classes)
    }

    /// The record's flags hold the compiled target lock ([`record_target_lock`]).
    fn target_lock(&self) -> bool {
        record_target_lock(self.frame.record_flags)
    }

    fn other(&self, test: &EngineTest) -> bool {
        if test.name == ALIAS_STATUS_TEST {
            return self.alias_status(test);
        }
        if test.name == PLAYER_SETTING_TEST {
            return self.player_setting(test);
        }
        if let Some((_, bit)) = RECORD_FLAG_TESTS
            .iter()
            .find(|(name, _)| test.name == *name)
        {
            return self.record_flag(*bit);
        }
        if test.name == SHEATHED_TEST {
            let slot = self
                .hand
                .resolve(test.attribute(SLOT_ALIAS_ATTRIBUTE).unwrap_or_default());
            return self
                .state
                .sheathed
                .iter()
                .chain(self.sheathing)
                .any(|own| own == slot);
        }
        if test.name == CAN_INTERACT_TEST {
            return !self.state.interactor_disabled;
        }
        if test.name == EMOTE_ENABLED_TEST {
            return !self.state.emotes_blocked
                && self.frame.engine.emote().is_some_and(|emote| {
                    emote.fragment.is_some() && self.state.emote_ended != Some(emote.id)
                });
        }
        if let Some((_, key)) = SLOT_ITEM_TESTS.iter().find(|(name, _)| test.name == *name) {
            return test
                .attribute(key)
                .is_some_and(|slot| self.frame.engine.slot_holds_item(slot));
        }
        if let Some(answer) = Damage::answer_of(self.state.damage.as_ref(), test) {
            return answer;
        }
        // No sprint while the aim layer (`AimPose`, state 45) plays, or an attack, a shot or a
        // cast (upper-body state 32) before its first of [`UPPER_ATTACK_FREE_MARKERS`].
        // Observed (retail client traces 2026-12-16 a, b and d and 2026-12-17 a): of the
        // records in a sprint clip, the aim layer played beside it in 10 and state 32 in 22, each
        // in that action's first record only; the reload (38) in 101 and no upper action in
        // 11,997. `Nav_Stop` at 4.5 m/s or more picked its `Sprint` row in 177 of 178 starts with
        // the aim layer off and in 0 of 1 with it on. The bow, blunderbuss and void gauntlet
        // attacks in a sprint (2026-12-16 a records 25010 and 30265, d record 4420) went to
        // `Strafe` the record after they started; with the forward key held the bow hip shot
        // gave way to `Sprint_Start` before its clip's end (2026-12-16 d record 2841). Not the
        // sprint delay `Sprint_Delay_Timer`: after a dodge the reload started again and
        // `Sprint_Start` waited its 0.85 s (2 of 2, 2026-12-16 a record 21032, 2026-12-17 a
        // record 4803), yet in the same case (2026-12-16 d record 6784) the stop picked its
        // `Sprint` row with the delay on. The sprint lists let a strafe-mode sprint start and run
        // with the forward key in the aim (`playeractions_sprint.actionlist`), so only their
        // `IfCanSprint` stops it. Inferred: the client's `IfCanSprint` (`FUN_142bfb390`, its test
        // body not read) is false while one of these plays; the attack's free markers are the
        // ones the sprint lists read for an `UpperBodyAttack`.
        if test.name == CAN_SPRINT_TEST
            && self.state.running.iter().any(|running| {
                self.runner
                    .slayer_state(running)
                    .is_some_and(|(layer, state)| {
                        layer == AIM_LAYER
                            || (layer == UPPER_LAYER
                                && state == UPPER_ATTACK_STATE
                                && !UPPER_ATTACK_FREE_MARKERS
                                    .iter()
                                    .any(|marker| self.marker(marker)))
                    })
            })
        {
            return false;
        }
        if self.state.new_use
            && let Some(answer) = SpellSpawnState::None.answer(test)
        {
            return answer;
        }
        self.frame.engine.other(test)
    }

    fn external(&self, name: &str) -> bool {
        self.frame.engine.external(name)
    }

    fn move_speed(&self, centi_mps: i32, compare: ValueCompare, output: bool) -> bool {
        self.frame.engine.move_speed(centi_mps, compare, output)
    }

    fn source_tags(&self, source: &str, slot: &str) -> Vec<String> {
        self.frame.engine.source_tags(source, slot)
    }

    fn analog_input(&self, test: &AnalogTest) -> bool {
        test.holds(
            &|input| self.input(input),
            self.frame.stick,
            self.frame.body_turn_deg,
        )
    }
}

#[cfg(test)]
mod tests {
    use nw_content::fragment_states::FragmentState;
    use nw_content::player_abilities::{
        AbilityCast, AbilityList, FragmentMarker, FragmentTransition,
    };
    use nw_content::player_cage::{CageAction, CageList};
    use nw_content::player_slayer::{SlayerFragment, SlayerRecipe, SlayerTable};
    use nw_formats::mannequin::{
        AbilityUse, ActionList, AnalogSource, FragmentCase, FragmentCooldown, GridAction,
        GroupClear, StateActivity, StatusEffectChange, TagActivity, TagCase, TagGroup,
    };
    use nw_formats::mannequin_motion::AnimationMotion;

    /// A cooldown activity of `ability` under `condition` that starts `on_enter` as it comes on
    /// and nothing as it goes off; `indefinite`: with no end.
    fn cooldown_activity(
        ability: &str,
        condition: Condition,
        on_enter: CooldownStart,
        indefinite: bool,
    ) -> CooldownActivity {
        CooldownActivity {
            condition,
            resets: false,
            ability: ability.to_owned(),
            indefinite,
            on_enter,
            on_exit: CooldownStart::NoEffect,
        }
    }

    use super::*;

    const IDLE: &str = "Idle";
    const STRAFE: &str = "Strafe";
    const ATTACK: &str = "Attack_Primary";
    const FORWARD: &str = "ForwardNav";
    const ATTACK_KEY: &str = "attack_primary";
    const FLAIL: &str = "Flail";
    const FULL_BODY: &str = "FullBody";
    const ATTACK_MS: u64 = 500;
    const FRAME_MS: u64 = 33;
    const IDLE_STATE: u8 = 30;
    const MOVE_STATE: u8 = 26;
    const ATTACK_STATE: u8 = 9;
    const CROUCH: &str = "Crouch";
    const CROUCH_KEY: &str = "crouch";

    struct NoEngine;

    impl CageWorld for NoEngine {
        fn tag(&self, _tag: &str) -> bool {
            false
        }
        fn marker(&self, _marker: &str) -> bool {
            false
        }
        fn input(&self, _input: &str) -> bool {
            false
        }
    }

    fn action(name: &str, fragment: &str, activation: Condition) -> ListAction {
        ListAction {
            name: name.to_owned(),
            fragment: fragment.to_owned(),
            activation: Some(activation),
            deactivation: None,
            tag_activities: Vec::new(),
            ability: None,
            casts: Vec::new(),
            charge_take: None,
            move_clears: Vec::new(),
            group_clears: Vec::new(),
            fragment_cases: Vec::new(),
            state_activities: Vec::new(),
            motion_activities: Vec::new(),
        }
    }

    fn row(name: &str, length_ms: u64, loops: bool) -> FragmentRow {
        FragmentRow {
            name: name.to_owned(),
            tags: Vec::new(),
            scopes: vec![FULL_BODY.to_owned()],
            length_ms,
            loops,
            markers: Vec::new(),
            transitions: Vec::new(),
            hit: None,
            casts: Vec::new(),
            mana_pays: Vec::new(),
        }
    }

    fn aliased(name: &str, alias: &str) -> GridAction {
        GridAction {
            name: name.to_owned(),
            alias: Some(alias.to_owned()),
            ..GridAction::default()
        }
    }

    fn rule(from: &str, to: &str, transition: RuleTransition) -> GridRule {
        GridRule {
            from: vec![from.to_owned()],
            to: vec![to.to_owned()],
            transition,
            ..GridRule::default()
        }
    }

    /// A grid of a stand and a move with no weapon and a flail's attack: the stand and the move
    /// let anything start but themselves again; the attack lets nothing start.
    fn cage() -> PlayerCage {
        let names = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect();
        PlayerCage {
            aliases: names(&["Idle", "Nav", "Attack", "Posture"]),
            rules: vec![
                rule(ANY_ALIAS, ANY_ALIAS, RuleTransition::Never),
                rule("Idle", ANY_ALIAS, RuleTransition::Always),
                rule("Nav", ANY_ALIAS, RuleTransition::Always),
                rule("Idle", "Idle", RuleTransition::Never),
                rule("Nav", "Nav", RuleTransition::Never),
            ],
            lists: vec![
                CageList {
                    path: "playeractions_nav.actionlist".to_owned(),
                    aliased: vec![
                        aliased("Idle", "Idle"),
                        aliased("Nav", "Nav"),
                        GridAction {
                            ignored_by_grid: true,
                            ..aliased("Crouch", "Posture")
                        },
                    ],
                    list: AbilityList {
                        actions: vec![
                            action("Idle", IDLE, Condition::True),
                            action("Nav", STRAFE, Condition::Input(InputTest::named(FORWARD))),
                            ListAction {
                                tag_activities: vec![TagActivity {
                                    condition: Condition::True,
                                    resets: false,
                                    cases: Vec::new(),
                                    default: Some(TagCase {
                                        tag: CROUCH.to_owned(),
                                        on_enter: TagChange::Set,
                                        on_exit: TagChange::Keep,
                                        delay_ms: 0,
                                    }),
                                }],
                                ..action(
                                    "Crouch",
                                    "",
                                    Condition::Input(InputTest::named(CROUCH_KEY)),
                                )
                            },
                        ],
                        fragments: vec![row(IDLE, 0, true), row(STRAFE, 0, true)],
                        ..AbilityList::default()
                    },
                    engine: vec![CageAction::default(); 3],
                },
                CageList {
                    path: "playeractions_attack.actionlist".to_owned(),
                    aliased: vec![aliased("Attack", "Attack")],
                    list: AbilityList {
                        weapon_classes: vec![FLAIL.to_owned()],
                        actions: vec![action(
                            "Attack",
                            ATTACK,
                            Condition::Input(InputTest::named(ATTACK_KEY)),
                        )],
                        fragments: vec![row(ATTACK, ATTACK_MS, false)],
                        ..AbilityList::default()
                    },
                    engine: vec![CageAction::default()],
                },
            ],
            tag_groups: vec![TagGroup {
                name: "Posture".to_owned(),
                tags: names(&[STAND_TAG, CROUCH, "Prone"]),
            }],
            player_settings: Vec::new(),
            reactions: Vec::new(),
            reaction_table: String::new(),
            ..PlayerCage::default()
        }
    }

    fn slayer() -> PlayerSlayer {
        slayer_of(&[IDLE, STRAFE, ATTACK])
    }

    /// A slayer of the untagged fragments `names`, whose sequence `n` plays `names[n]`.
    fn slayer_of(names: &[&str]) -> PlayerSlayer {
        PlayerSlayer::new(SlayerTable {
            fragments: names
                .iter()
                .map(|name| SlayerFragment {
                    name: (*name).to_owned(),
                    entries: vec![Vec::new()],
                })
                .collect(),
            sequences: names
                .iter()
                .map(|name| SlayerRecipe {
                    name: Some((*name).to_owned()),
                    ..SlayerRecipe::default()
                })
                .collect(),
            ..SlayerTable::default()
        })
    }

    /// The separator of a sequence's fragment and tags in its name (`Idle_Aim`).
    const SEQUENCE_NAME_SEPARATOR: &str = "_";

    /// A slayer of fragment `fragment` alone whose sequence `number` is for the tags
    /// `rows[number]`.
    fn tagged_slayer(fragment: &str, rows: &[&[&str]]) -> PlayerSlayer {
        let owned =
            |tags: &[&str]| -> Vec<String> { tags.iter().map(|tag| (*tag).to_owned()).collect() };
        PlayerSlayer::new(SlayerTable {
            fragments: vec![SlayerFragment {
                name: fragment.to_owned(),
                entries: rows.iter().map(|tags| owned(tags)).collect(),
            }],
            sequences: rows
                .iter()
                .map(|tags| SlayerRecipe {
                    name: Some(
                        [&[fragment][..], *tags]
                            .concat()
                            .join(SEQUENCE_NAME_SEPARATOR),
                    ),
                    tags: owned(tags),
                    ..SlayerRecipe::default()
                })
                .collect(),
            ..SlayerTable::default()
        })
    }

    /// Fragment `fragment` plays in state `state` of the body layer.
    fn body_state(fragment: &str, state: u8) -> FragmentState {
        FragmentState {
            fragment: fragment.to_owned(),
            layer: 0,
            state,
            starts: 1,
            share: 1.0,
        }
    }

    fn states() -> FragmentStates {
        FragmentStates {
            fragments: vec![
                body_state(IDLE, IDLE_STATE),
                body_state(STRAFE, MOVE_STATE),
                body_state(ATTACK, ATTACK_STATE),
            ],
        }
    }

    fn frame<'a>(inputs: &[&str], weapon: &[&str], engine: &'a NoEngine) -> CageFrame<'a> {
        let owned = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect();
        CageFrame {
            frame_us: FRAME_MS * US_PER_MS,
            inputs: owned(inputs),
            weapon_classes: owned(weapon),
            tags: Vec::new(),
            drawn: true,
            active_slot: 0,
            stick: None,
            body_turn_deg: 0.0,
            settings: UNCHANGED_CLIENT_SETTINGS,
            record_flags: 0,
            key_abilities: Vec::new(),
            engine,
        }
    }

    /// An engine whose weapon in every main hand slot has the tags `tags`.
    struct SlotEngine {
        tags: Vec<String>,
    }

    impl CageWorld for SlotEngine {
        fn tag(&self, _tag: &str) -> bool {
            false
        }
        fn marker(&self, _marker: &str) -> bool {
            false
        }
        fn input(&self, _input: &str) -> bool {
            false
        }
        fn source_tags(&self, _source: &str, slot: &str) -> Vec<String> {
            if slot.contains("MAIN_HAND") {
                self.tags.clone()
            } else {
                Vec::new()
            }
        }
    }

    const NAV_GROUP: &str = "NavigationType";
    const WALK: &str = "Walk";
    const RUN: &str = "Run";
    const RUN_KEY: &str = "run";
    const STOP: &str = "Nav_Stop";
    const STOP_KEY: &str = "stop";
    const EXIT_MARKER: &str = "NavStop_Exit";
    const SETTLE_MARKER: &str = "ResumeNav";
    const EXIT_MS: u64 = 100;
    const SETTLE_MS: u64 = 50;
    const SHEATHE_KEY: &str = "sheathe";
    const WEAPON_TAG: &str = "Flail";
    const SLOT: &str = "MAIN_HAND_OPTION_1";
    const UPGRADE_KEY: &str = "upgraded";
    const UPGRADE: &str = "Ability_Upgrade";
    const SETTING: &str = "LockedStrafeMovement";
    const DELAY_MS: u32 = 100;
    const HELPER: &str = "Helper";
    const GO_KEY: &str = "go";

    /// `Nav_Stop`'s `IfFragmentDone` as `playeractions_nav.actionlist` (build 25810808) writes
    /// it, with no `ExitOffsetSeconds`, read by the list reader.
    fn nav_stop_fragment_done() -> Condition {
        const LIST: &str = r#"<ActionList><Actions><Action Name="Nav_Stop" FragmentName="Nav_Stop">
            <DeactivationCondition><IfFragmentDone UseHostActionFragment="true" FragmentName=""/>
            </DeactivationCondition></Action></Actions></ActionList>"#;
        ActionList::parse(LIST)
            .expect("list")
            .action(STOP)
            .and_then(|action| action.deactivation.clone())
            .expect("a deactivation")
    }

    /// How long before the end of its fragment an `IfFragmentDone` with no `ExitOffsetSeconds`
    /// holds. Observed (client build 25810808): the test's maker `FUN_142c120c0` sets 0.2 s.
    const UNNAMED_EXIT_OFFSET_MS: u64 = 200;

    fn set(tag: &str) -> TagCase {
        TagCase {
            tag: tag.to_owned(),
            on_enter: TagChange::Set,
            on_exit: TagChange::Unset,
            delay_ms: 0,
        }
    }

    fn engine_test(name: &str, attributes: &[(&str, &str)]) -> Condition {
        Condition::Other(EngineTest {
            name: name.to_owned(),
            attributes: attributes
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        })
    }

    /// A grid of one list with no weapon: `actions` with their aliases (`aliases`), their
    /// fragment rows `fragments` and the rules `rules` after a first `* -> *` `Always` rule.
    fn one_list(
        actions: Vec<ListAction>,
        aliases: &[&str],
        fragments: Vec<FragmentRow>,
        rules: Vec<GridRule>,
    ) -> PlayerCage {
        let mut names: Vec<String> = aliases.iter().map(|alias| (*alias).to_owned()).collect();
        names.dedup();
        PlayerCage {
            aliases: names,
            rules: [rule(ANY_ALIAS, ANY_ALIAS, RuleTransition::Always)]
                .into_iter()
                .chain(rules)
                .collect(),
            lists: vec![CageList {
                path: "playeractions_test.actionlist".to_owned(),
                aliased: actions
                    .iter()
                    .zip(aliases)
                    .map(|(action, alias)| aliased(&action.name, alias))
                    .collect(),
                engine: vec![CageAction::default(); actions.len()],
                list: AbilityList {
                    actions,
                    fragments,
                    ..AbilityList::default()
                },
            }],
            tag_groups: vec![TagGroup {
                name: NAV_GROUP.to_owned(),
                tags: vec![WALK.to_owned(), RUN.to_owned()],
            }],
            player_settings: vec![
                "Combat_WIP".to_owned(),
                SETTING.to_owned(),
                GAMEPAD_STRAFE_SETTING.to_owned(),
            ],
            reactions: Vec::new(),
            reaction_table: String::new(),
            ..PlayerCage::default()
        }
    }

    /// A basic attack of `fragment` whose hit is `hit`.
    fn attack_of(fragment: &str, hit: AttackHit) -> BasicAttack {
        BasicAttack {
            action: fragment.to_owned(),
            fragment: fragment.to_owned(),
            damage_row: fragment.to_owned(),
            hit,
            length_ms: ATTACK_MS,
            links: Vec::new(),
            can_transition_ms: None,
            dodge_cancel_ms: None,
            block_disabled_ms: Vec::new(),
            force_walk_ms: Vec::new(),
            motion: None,
            grit: Vec::new(),
            hit_cases: Vec::new(),
            ranged_attack: None,
        }
    }

    /// A runner of one attack action on the attack key whose fragment hits with `hit`, and its
    /// state after the first record with the key down.
    fn attack_started(hit: AttackHit) -> (CageRunner, RunnerState) {
        let attack = action(
            ATTACK,
            ATTACK,
            Condition::Input(InputTest::named(ATTACK_KEY)),
        );
        let fragment = FragmentRow {
            hit: Some(attack_of(ATTACK, hit)),
            ..row(ATTACK, ATTACK_MS, false)
        };
        let runner = runner_of(one_list(
            vec![attack],
            &[ATTACK],
            vec![fragment],
            Vec::new(),
        ));
        let mut state = RunnerState::default();
        let engine = NoEngine;
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        (runner, state)
    }

    /// Another action that starts on the body in place of the one before it, with the same
    /// state and sequence, keeps the layer's start ([`BodyClip`]): the aimed walk's `Nav_Start`
    /// hands on to `Nav` on fragment `Strafe`.
    #[test]
    fn a_new_action_on_the_same_body_clip_keeps_its_start() {
        const WALK_START: &str = "Nav_Start";
        const WALK: &str = "Nav";
        const START_KEY: &str = "start";
        const WALK_KEY: &str = "walk";
        const WALK_RECORD: u32 = 5;
        const STRAFE_MS: u64 = 1_000;
        let walk_start = ListAction {
            deactivation: Some(Condition::Input(InputTest::named(WALK_KEY))),
            ..action(
                WALK_START,
                STRAFE,
                Condition::Input(InputTest::named(START_KEY)),
            )
        };
        let walk = action(WALK, STRAFE, Condition::Input(InputTest::named(WALK_KEY)));
        let runner = runner_of(one_list(
            vec![walk_start, walk],
            &["Nav"],
            vec![row(STRAFE, STRAFE_MS, true)],
            Vec::new(),
        ));
        let engine = NoEngine;
        let mut state = RunnerState::default();
        let body = |plays: &[LayerPlay]| {
            plays
                .iter()
                .find(|play| play.layer == BODY_LAYER)
                .cloned()
                .expect("a body play")
        };
        let first = body(&runner.step(&mut state, &frame(&[START_KEY], &[], &engine)));
        for _ in 1..WALK_RECORD {
            runner.step(&mut state, &frame(&[], &[], &engine));
        }
        let handed = body(&runner.step(&mut state, &frame(&[WALK_KEY], &[], &engine)));
        assert_eq!(running_names(&runner, &state), [WALK]);
        assert_eq!(
            (handed.sequence, handed.started_ms),
            (first.sequence, first.started_ms),
            "the same clip plays on"
        );
    }

    #[test]
    fn a_new_action_shoots_the_entry_of_the_tags_it_sets_as_it_starts() {
        // `Bow_Penetrating_Shoot` (`playeractions_archery`, build 25810808): it sets
        // `PenetratingAim` as it starts; its `Bow_Shoot_UpperBody` entry `[Bow, PenetratingAim]`
        // hits `Bow_Penetrating_Attack`, the `[Bow]` entry `BowAttack1`.
        const SHOOT: &str = "Bow_Penetrating_Shoot";
        const SHOOT_FRAGMENT: &str = "Bow_Shoot_UpperBody";
        const SHOOT_KEY: &str = "attack_primary";
        const BOW: &str = "Bow";
        const PENETRATING_AIM: &str = "PenetratingAim";
        const PLAIN_SHOT: &str = "BowAttack1";
        const PENETRATING_SHOT: &str = "Bow_Penetrating_Attack";
        const FIRE_MS: u64 = 100;
        const RANGE_M: f32 = 50.0;
        let shoot = ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(set(PENETRATING_AIM)),
            }],
            ..action(
                SHOOT,
                SHOOT_FRAGMENT,
                Condition::Input(InputTest::named(SHOOT_KEY)),
            )
        };
        let entry = |tags: &[&str], damage_row: &str| FragmentRow {
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            hit: Some(BasicAttack {
                damage_row: damage_row.to_owned(),
                ..attack_of(
                    SHOOT_FRAGMENT,
                    AttackHit::HitScan {
                        fire_ms: FIRE_MS,
                        range_m: RANGE_M,
                    },
                )
            }),
            ..row(SHOOT_FRAGMENT, ATTACK_MS, false)
        };
        let runner = runner_of(one_list(
            vec![shoot],
            &[SHOOT],
            vec![
                entry(&[BOW], PLAIN_SHOT),
                entry(&[BOW, PENETRATING_AIM], PENETRATING_SHOT),
            ],
            Vec::new(),
        ));
        let mut state = RunnerState::default();
        let engine = NoEngine;
        let with_bow = CageFrame {
            tags: vec![BOW.to_owned()],
            ..frame(&[SHOOT_KEY], &[], &engine)
        };
        runner.step(&mut state, &with_bow);
        let shot: Vec<String> = state
            .take_ability_effects()
            .into_iter()
            .filter_map(|effect| match effect {
                AbilityEffect::Shot { hit, .. } => Some(hit.damage_row),
                _ => None,
            })
            .collect();
        assert_eq!(shot, [PENETRATING_SHOT]);
    }

    fn shots(effects: &[AbilityEffect]) -> usize {
        effects
            .iter()
            .filter(|effect| matches!(effect, AbilityEffect::Shot { .. }))
            .count()
    }

    fn strikes(effects: &[AbilityEffect]) -> usize {
        effects
            .iter()
            .filter(|effect| matches!(effect, AbilityEffect::Strike { .. }))
            .count()
    }

    #[test]
    fn a_basic_attack_shoots_once_per_fragment_start_and_an_ability_step_strikes() {
        const FIRE_MS: u64 = 100;
        const RANGE_M: f32 = 50.0;
        let (runner, mut state) = attack_started(AttackHit::HitScan {
            fire_ms: FIRE_MS,
            range_m: RANGE_M,
        });
        let engine = NoEngine;
        let effects = state.take_ability_effects();
        assert_eq!(shots(&effects), 1, "the start shoots");
        assert_eq!(strikes(&effects), 0, "no ability step");
        assert!(!state.plays_ability_step());
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        assert_eq!(
            shots(&state.take_ability_effects()),
            0,
            "the fragment plays on"
        );
        runner.switch_fragment(&mut state, 0, ATTACK.to_owned(), vec![FULL_BODY.to_owned()]);
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        assert_eq!(
            shots(&state.take_ability_effects()),
            1,
            "a fire again is a new start"
        );
        state.running[0].ability_step = true;
        assert!(state.plays_ability_step());
        runner.switch_fragment(&mut state, 0, ATTACK.to_owned(), vec![FULL_BODY.to_owned()]);
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        let effects = state.take_ability_effects();
        assert_eq!(
            (shots(&effects), strikes(&effects)),
            (0, 1),
            "an ability step strikes its hit"
        );
    }

    /// A cooldown of a fragment ([`AbilityUse::fragment_cooldowns`]) starts as that fragment
    /// starts, and that fragment alone is an ability step: the action's other fragments shoot as
    /// a basic attack's (`Firearm_AimShoot_SubState`, `playeractions_firearms.actionlist`, build
    /// 25810808: its aim's shot is the musket's aimed shot, and only its
    /// `Firearm_Shoot_Primary_Upperbody_StoppingPower` starts Stopping Power's cooldown).
    #[test]
    fn a_fragment_s_cooldown_starts_with_it_and_makes_only_it_an_ability_step() {
        const STOPPING_POWER: &str = "Firearm_Shoot_Primary_Upperbody_StoppingPower";
        const COOLDOWN: &str = "Ability_Musket_StoppingPower";
        const FIRE_MS: u64 = 100;
        const RANGE_M: f32 = 50.0;
        let shoot = ListAction {
            ability: Some(AbilityUse {
                fragment_cooldowns: vec![FragmentCooldown {
                    fragment: STOPPING_POWER.to_owned(),
                    ability: COOLDOWN.to_owned(),
                }],
                ..AbilityUse::default()
            }),
            ..action(
                ATTACK,
                ATTACK,
                Condition::Input(InputTest::named(ATTACK_KEY)),
            )
        };
        let fragment = |name: &str| FragmentRow {
            hit: Some(attack_of(
                name,
                AttackHit::HitScan {
                    fire_ms: FIRE_MS,
                    range_m: RANGE_M,
                },
            )),
            ..row(name, ATTACK_MS, false)
        };
        let runner = runner_of(one_list(
            vec![shoot],
            &[ATTACK],
            vec![fragment(ATTACK), fragment(STOPPING_POWER)],
            Vec::new(),
        ));
        let cooldowns = |effects: &[AbilityEffect]| -> Vec<String> {
            effects
                .iter()
                .filter_map(|effect| match effect {
                    AbilityEffect::Cooldown { ability, .. } => Some(ability.clone()),
                    _ => None,
                })
                .collect()
        };
        let mut state = RunnerState::default();
        let engine = NoEngine;
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        let effects = state.take_ability_effects();
        assert_eq!(
            (shots(&effects), strikes(&effects)),
            (1, 0),
            "the action's own fragment shoots"
        );
        assert!(
            cooldowns(&effects).is_empty(),
            "the action starts no cooldown"
        );
        assert!(!state.plays_ability_step());
        runner.switch_fragment(
            &mut state,
            0,
            STOPPING_POWER.to_owned(),
            vec![FULL_BODY.to_owned()],
        );
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        let effects = state.take_ability_effects();
        assert_eq!(
            cooldowns(&effects),
            [COOLDOWN],
            "its fragment starts the cooldown"
        );
        assert_eq!(
            (shots(&effects), strikes(&effects)),
            (0, 1),
            "and strikes as an ability step"
        );
        assert!(state.plays_ability_step());
        runner.switch_fragment(&mut state, 0, ATTACK.to_owned(), vec![FULL_BODY.to_owned()]);
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        let effects = state.take_ability_effects();
        assert_eq!(
            (shots(&effects), strikes(&effects)),
            (1, 0),
            "the own fragment shoots again"
        );
        assert!(cooldowns(&effects).is_empty());
        assert!(!state.plays_ability_step());
    }

    /// A sprint landing from the jump plays the jump's landing sequences, `Land_SprintV2`; one
    /// from a fall plays its own, and the other fragments play as before (retail own key
    /// ledgers, 2026-12-14: 3,903 of 3,903 after `JumpV2`, 957 of 957 after `Fall`).
    #[test]
    fn a_sprint_landing_from_the_jump_plays_the_jump_s_landing() {
        assert_eq!(
            landed_fragment("Land_Sprint", FromJump::Jump),
            "Land_SprintV2"
        );
        assert_eq!(
            landed_fragment("land_sprint", FromJump::Jump),
            "Land_SprintV2"
        );
        assert_eq!(
            landed_fragment("Land_Sprint", FromJump::None),
            "Land_Sprint"
        );
        assert_eq!(landed_fragment("Land", FromJump::Jump), "Land");
        assert_eq!(landed_fragment("Jump", FromJump::None), "JumpV2");
        assert_eq!(
            landed_fragment("Land_Sprint", FromJump::StrafeJump),
            "Land_Strafe"
        );
        assert_eq!(landed_fragment("Land", FromJump::StrafeJump), "Land");
    }

    /// A fall right after a jump shows the jump until [`JUMP_FALL_HOLD_MS`] after the jump's
    /// start, then plays from that record, with that one start in every record after; a landing
    /// ends the hold, and a fall after it is no jump's. Live 2026-12-09 (records 1888 to 1904):
    /// the jump `JumpV2_2H_Melee_ForwardNav` (807) went to `Fall_2H_Melee_ForwardNav` (4587)
    /// 460 ms in and the client, still in its jump, was taken over.
    #[test]
    fn a_fall_right_after_a_jump_shows_the_jump_until_the_retail_fall_time() {
        const LAND_STATE: u8 = 11;
        const JUMP_SEQUENCE: u32 = 807;
        const FALL_SEQUENCE: u32 = 4587;
        const LAND_SEQUENCE: u32 = 788;
        const FALL_FROM_JUMP_MS: u64 = 500;
        const LANDING_MS: u64 = 700;
        const LATER_MS: u64 = 1_600;
        const US_PER_MS: u64 = 1_000;
        fn play(state: u8, sequence: u32, started_ms: u64) -> LayerPlay {
            LayerPlay {
                layer: BODY_LAYER,
                state,
                sequence: Some(sequence),
                fragment: String::new(),
                started_ms,
            }
        }
        fn shown(state: &mut RunnerState, now_ms: u64, body: &LayerPlay) -> LayerPlay {
            state.clock_us = now_ms * US_PER_MS;
            let mut plays = vec![body.clone()];
            CageRunner::hold_jump_through_fall(state, &mut plays, false);
            plays.remove(0)
        }
        let jump = play(JUMP_STATE, JUMP_SEQUENCE, 0);
        let fall = play(FALL_STATE, FALL_SEQUENCE, FALL_FROM_JUMP_MS);
        let mut state = RunnerState::default();
        assert_eq!(shown(&mut state, 0, &jump), jump);
        assert_eq!(shown(&mut state, FALL_FROM_JUMP_MS, &fall), jump);
        assert_eq!(shown(&mut state, JUMP_FALL_HOLD_MS - 1, &fall), jump);
        let after = shown(&mut state, JUMP_FALL_HOLD_MS, &fall);
        assert_eq!(
            (after.state, after.sequence, after.started_ms),
            (FALL_STATE, Some(FALL_SEQUENCE), JUMP_FALL_HOLD_MS)
        );
        assert_eq!(
            shown(&mut state, LATER_MS, &fall).started_ms,
            JUMP_FALL_HOLD_MS,
            "the fall keeps one start"
        );
        let land = play(LAND_STATE, LAND_SEQUENCE, LANDING_MS);
        let mut state = RunnerState::default();
        shown(&mut state, 0, &jump);
        assert_eq!(shown(&mut state, LANDING_MS, &land), land);
        assert_eq!(shown(&mut state, LATER_MS, &fall), fall);
    }

    /// The hold of a strafe jump keeps that it is one through the fall it holds, so a landing
    /// that starts then plays the strafe jump's landing ([`STRAFE_JUMP_LANDED_FRAGMENTS`]); a
    /// landing ends the hold.
    #[test]
    fn a_strafe_jump_s_hold_lands_as_a_strafe_jump_until_the_landing() {
        const JUMP_SEQUENCE: u32 = 2026;
        const FALL_SEQUENCE: u32 = 4584;
        const LAND_SEQUENCE: u32 = 3785;
        const LAND_STATE: u8 = 11;
        const FALL_MS: u64 = 300;
        const LANDING_MS: u64 = 500;
        const US_PER_MS: u64 = 1_000;
        let play = |state: u8, sequence: u32, started_ms: u64| LayerPlay {
            layer: BODY_LAYER,
            state,
            sequence: Some(sequence),
            fragment: String::new(),
            started_ms,
        };
        let step = |state: &mut RunnerState, now_ms: u64, body: LayerPlay, strafe: bool| {
            state.clock_us = now_ms * US_PER_MS;
            CageRunner::hold_jump_through_fall(state, &mut [body], strafe);
            state.jump_hold.landing_from()
        };
        for (strafe, from) in [(true, FromJump::StrafeJump), (false, FromJump::Jump)] {
            let mut state = RunnerState::default();
            assert_eq!(
                step(&mut state, 0, play(JUMP_STATE, JUMP_SEQUENCE, 0), strafe),
                from
            );
            assert_eq!(
                step(
                    &mut state,
                    FALL_MS,
                    play(FALL_STATE, FALL_SEQUENCE, FALL_MS),
                    false
                ),
                from,
                "the fall keeps the jump's kind"
            );
            assert_eq!(
                step(
                    &mut state,
                    LANDING_MS,
                    play(LAND_STATE, LAND_SEQUENCE, LANDING_MS),
                    false
                ),
                FromJump::None
            );
        }
    }

    /// A fall that stops a sprint picks its row in its first record from the tags before the
    /// sprint's exit: the sprint's `ForwardNav` (`on_exit Unset`) gives `Fall_ForwardNav`, with
    /// the forward key alone, with a side key too, and with a pad's stick straight or to the
    /// side. The sprint reinstalls in place in each record (live grid: `Sprint -> *` `Always`),
    /// so its reset takes `ForwardNav` off before the fall's install stops it: that change is
    /// part of its exit too. The tag state the conditions read has the exit at once, so a
    /// landing after the fall plays its plain row as before. Observed (VM test 2026-12-10, player 3001, records
    /// 1632 and 2338 with `r-1`): the client's own fall after the sprint played `1674`.
    #[test]
    fn a_fall_that_stops_a_sprint_plays_its_forward_row_with_keyboard_and_controller() {
        const SPRINT: &str = "Sprint";
        const FALL: &str = "Fall";
        const LAND: &str = "Land";
        const AIRBORNE: &str = "airborne";
        const LANDED: &str = "landed";
        const FORWARD_KEY: &str = "ForwardNav";
        const LEFT_KEY: &str = "moveleft";
        const SPRINT_STATE: u8 = 25;
        const LAND_STATE: u8 = 11;
        const FALL_FORWARD_SEQUENCE: u32 = 1;
        const LAND_PLAIN_SEQUENCE: u32 = 2;
        const STICK_MIN_HUNDREDTHS: u32 = 20;
        const FULL_STICK_HUNDREDTHS: u32 = 100;
        const STRAIGHT: [f32; 2] = [0.0, 1.0];
        const SIDEWAYS: [f32; 2] = [-0.7, 0.7];
        let key = |name: &str| Condition::Input(InputTest::named(name));
        let moving = Condition::Any(vec![
            key(FORWARD_KEY),
            key(LEFT_KEY),
            Condition::AnalogInput(AnalogTest {
                source: AnalogSource::LeftStick,
                min_hundredths: STICK_MIN_HUNDREDTHS,
                max_hundredths: FULL_STICK_HUNDREDTHS,
                angle: None,
                character_relative: false,
            }),
        ]);
        let sprint = ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: true,
                cases: Vec::new(),
                default: Some(set(FORWARD)),
            }],
            ..action(SPRINT, SPRINT, moving)
        };
        let forward_row = |name: &str| FragmentRow {
            tags: vec![FORWARD.to_owned()],
            ..row(name, 0, true)
        };
        let cage = one_list(
            vec![
                sprint,
                action(FALL, FALL, key(AIRBORNE)),
                action(LAND, LAND, key(LANDED)),
            ],
            &[SPRINT, FALL, LAND],
            vec![
                row(SPRINT, 0, true),
                row(FALL, 0, true),
                forward_row(FALL),
                row(LAND, 0, true),
                forward_row(LAND),
            ],
            vec![
                rule(FALL, ANY_ALIAS, RuleTransition::Never),
                rule(FALL, LAND, RuleTransition::Always),
                rule(LAND, ANY_ALIAS, RuleTransition::Never),
            ],
        );
        let slayer = PlayerSlayer::new(SlayerTable {
            fragments: [FALL, LAND]
                .into_iter()
                .map(|name| SlayerFragment {
                    name: name.to_owned(),
                    entries: vec![Vec::new(), vec![FORWARD.to_owned()]],
                })
                .collect(),
            sequences: [FALL, LAND]
                .into_iter()
                .flat_map(|name| {
                    [
                        SlayerRecipe {
                            name: Some(name.to_owned()),
                            ..SlayerRecipe::default()
                        },
                        SlayerRecipe {
                            name: Some([name, FORWARD].join(SEQUENCE_NAME_SEPARATOR)),
                            tags: vec![FORWARD.to_owned()],
                            ..SlayerRecipe::default()
                        },
                    ]
                })
                .collect(),
            ..SlayerTable::default()
        });
        let runner = CageRunner::new(
            Arc::new(cage),
            Arc::new(slayer),
            Arc::new(FragmentStates {
                fragments: vec![
                    body_state(SPRINT, SPRINT_STATE),
                    body_state(FALL, FALL_STATE),
                    body_state(LAND, LAND_STATE),
                ],
            }),
        );
        /// A device case: its name, the keys it holds and its stick.
        type MoveCase<'a> = (&'a str, &'a [&'a str], Option<[f32; 2]>);
        let engine = NoEngine;
        let cases: [MoveCase<'_>; 4] = [
            ("keyboard forward", &[FORWARD_KEY], None),
            ("keyboard forward and side", &[FORWARD_KEY, LEFT_KEY], None),
            ("pad straight", &[], Some(STRAIGHT)),
            ("pad to the side", &[], Some(SIDEWAYS)),
        ];
        for (name, keys, stick) in cases {
            let step = |state: &mut RunnerState, extra: &[&str]| {
                let inputs: Vec<&str> = keys.iter().chain(extra).copied().collect();
                let record = CageFrame {
                    stick,
                    ..frame(&inputs, &[], &engine)
                };
                runner.step(state, &record)
            };
            let mut state = RunnerState::default();
            let sprinting = step(&mut state, &[]);
            assert_eq!(
                first_layer(&sprinting).map(|(state, _)| state),
                Some(SPRINT_STATE),
                "{name}"
            );
            let falling = step(&mut state, &[AIRBORNE]);
            assert_eq!(
                first_layer(&falling),
                Some((FALL_STATE, Some(FALL_FORWARD_SEQUENCE))),
                "{name}: the fall's first row"
            );
            assert!(
                !state.tags.iter().any(|tag| tag == FORWARD),
                "{name}: the sprint's exit is in the tag state"
            );
            step(&mut state, &[AIRBORNE]);
            let landing = step(&mut state, &[LANDED]);
            assert_eq!(
                first_layer(&landing),
                Some((LAND_STATE, Some(LAND_PLAIN_SEQUENCE))),
                "{name}: the landing's row"
            );
        }
    }

    /// A fragment switch to another fragment in the same layer state keeps the layer start;
    /// one into another state, or one that plays the fragment again, starts it in the switch
    /// record ([`CageRunner::switch_fragment`]). Observed (retail captures, 2026-12-09):
    /// `Firearm_Reload_Start` to `Firearm_Reload_Finish` kept the layer start in 896 of 896
    /// steps. Observed (patched client trace, live 2026-12-10, record 5664): the bow's hip shot
    /// that played itself again started its layer anew.
    #[test]
    fn a_fragment_switch_keeps_the_layer_start_only_for_another_fragment_in_the_same_state() {
        const FINISH: &str = "Attack_Finish";
        const OTHER: &str = "Attack_Other_State";
        const RECORDS_BEFORE_SWITCH: usize = 3;
        let attack = action(
            ATTACK,
            ATTACK,
            Condition::Input(InputTest::named(ATTACK_KEY)),
        );
        let runner = CageRunner::new(
            Arc::new(one_list(
                vec![attack],
                &[ATTACK],
                vec![
                    row(ATTACK, ATTACK_MS, false),
                    row(FINISH, ATTACK_MS, false),
                    row(OTHER, ATTACK_MS, false),
                ],
                Vec::new(),
            )),
            Arc::new(slayer()),
            Arc::new(FragmentStates {
                fragments: vec![
                    body_state(ATTACK, ATTACK_STATE),
                    body_state(FINISH, ATTACK_STATE),
                    body_state(OTHER, IDLE_STATE),
                ],
            }),
        );
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        let installed_us = state.running[0].layer_start_us;
        for _ in 0..RECORDS_BEFORE_SWITCH {
            runner.step(&mut state, &frame(&[], &[], &engine));
        }
        runner.switch_fragment(&mut state, 0, FINISH.to_owned(), vec![FULL_BODY.to_owned()]);
        assert_eq!(
            state.running[0].layer_start_us, installed_us,
            "a switch in the same state keeps the start"
        );
        runner.switch_fragment(&mut state, 0, OTHER.to_owned(), vec![FULL_BODY.to_owned()]);
        assert_eq!(
            state.running[0].layer_start_us, state.record_start_us,
            "a switch into another state starts it in the switch record"
        );
        assert_ne!(state.record_start_us, installed_us);
        let other_start_us = state.record_start_us;
        runner.step(&mut state, &frame(&[], &[], &engine));
        runner.switch_fragment(&mut state, 0, OTHER.to_owned(), vec![FULL_BODY.to_owned()]);
        assert_eq!(
            state.running[0].layer_start_us, state.record_start_us,
            "a switch that plays the fragment again starts it in the switch record"
        );
        assert_ne!(state.record_start_us, other_start_us);
    }

    /// A walk that started an action is followed by one more in the record ([`RECORD_WALKS`]):
    /// `IdlePoseTransition_StandToCrouch` comes before `ToggleCrouch` in the walk and starts on
    /// the `Crouch_Desired` that `ToggleCrouch` sets as it starts, and retail plays the
    /// transition in the toggle record. The second walk starts no running action again: the
    /// toggle starts once.
    #[test]
    fn an_action_that_starts_on_a_tag_set_in_its_record_starts_in_that_record() {
        const TRANSITION: &str = "IdlePoseTransition_StandToCrouch";
        const TOGGLE: &str = "ToggleCrouch";
        const DESIRED: &str = "Crouch_Desired";
        let transition = action(TRANSITION, TRANSITION, Condition::Tag(DESIRED.to_owned()));
        let toggle = ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: true,
                cases: Vec::new(),
                default: Some(TagCase {
                    on_exit: TagChange::Keep,
                    ..set(DESIRED)
                }),
            }],
            ..action(
                TOGGLE,
                TOGGLE,
                Condition::Input(InputTest::named(CROUCH_KEY)),
            )
        };
        let runner = runner_of(one_list(
            vec![transition, toggle],
            &[TRANSITION, TOGGLE],
            vec![row(TRANSITION, ATTACK_MS, false)],
            Vec::new(),
        ));
        let mut state = RunnerState::default();
        let engine = NoEngine;
        runner.step(&mut state, &frame(&[CROUCH_KEY], &[], &engine));
        assert_eq!(running_names(&runner, &state), [TOGGLE, TRANSITION]);
        let started = state
            .take_ability_effects()
            .into_iter()
            .filter(|effect| matches!(effect, AbilityEffect::Started { .. }))
            .count();
        assert_eq!(started, 2, "each action starts once");
    }

    /// A tag that a running action's activity sets in a record starts the action that waits on
    /// it in that record ([`RECORD_WALKS`]): the musket hip shot's `EnableAiming` marker sets
    /// `HipAim` 67 ms in, and retail starts the aim layer two records after the shot (27 of 27).
    #[test]
    fn an_action_waiting_on_a_tag_a_running_action_sets_late_starts_in_that_record() {
        const AIM: &str = "HipAim_Layer";
        const HIP_AIM: &str = "HipAim";
        const MOST_RECORDS: usize = 10;
        let shot = ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(TagCase {
                    delay_ms: DELAY_MS,
                    ..set(HIP_AIM)
                }),
            }],
            ..action(HELPER, "", Condition::True)
        };
        let aim = action(AIM, AIM, Condition::Tag(HIP_AIM.to_owned()));
        let runner = runner_of(one_list(
            vec![shot, aim],
            &[HELPER, AIM],
            vec![row(AIM, ATTACK_MS, false)],
            Vec::new(),
        ));
        let mut state = RunnerState::default();
        let engine = NoEngine;
        for _ in 0..MOST_RECORDS {
            runner.step(&mut state, &frame(&[], &[], &engine));
            if state.tags().iter().any(|tag| tag == HIP_AIM) {
                assert!(
                    running_names(&runner, &state)
                        .iter()
                        .any(|name| name == AIM),
                    "the aim starts in the record its tag came on"
                );
                return;
            }
        }
        panic!("the delayed tag never came on");
    }

    /// A tag case's `DelayTimer` counts from the start of the record its activity came on in:
    /// at the client's 1/30 s records a delay of k/30 s changes its tag k - 1 records after that
    /// record, at any phase of the clock, as a fragment's time does ([`span_ms`]). Live
    /// 2026-12-18 02:29:55 UTC (patched client trace, records 2414 to 2420): the Sticky Bomb
    /// throw's `SmokeAim` (200 ms) changed in the client 5 records after the press record; ours
    /// changed it a record later and took the client over. `ReloadRequired` waits 2000 ms.
    #[test]
    fn a_tag_delay_counts_from_the_start_of_the_record_its_activity_came_on_in() {
        const SMOKE_AIM: &str = "SmokeAim";
        const THROW: &str = "Musket_StickyBomb_Throw_FullBody";
        const CLIENT_FRAME_S: f32 = 1.0 / 30.0;
        const LONG_MS: u64 = 3_000;
        const CLOCK_PHASES: usize = 3;
        /// Each delay, ms, and the records after the press record that its tag changes in.
        const DELAYS: [(u32, usize); 2] = [(200, 5), (2_000, 59)];
        let engine = NoEngine;
        let client_frame = |inputs: &[&str]| CageFrame {
            frame_us: frame_us(CLIENT_FRAME_S),
            ..frame(inputs, &[], &engine)
        };
        for (delay_ms, records_after) in DELAYS {
            let throw = ListAction {
                tag_activities: vec![TagActivity {
                    condition: Condition::True,
                    resets: false,
                    cases: Vec::new(),
                    default: Some(TagCase {
                        delay_ms,
                        ..set(SMOKE_AIM)
                    }),
                }],
                ..action(THROW, THROW, Condition::Input(InputTest::named(GO_KEY)))
            };
            let runner = runner_of(one_list(
                vec![throw],
                &[THROW],
                vec![row(THROW, LONG_MS, false)],
                Vec::new(),
            ));
            for phase in 0..CLOCK_PHASES {
                let mut state = RunnerState::default();
                for _ in 0..phase {
                    runner.step(&mut state, &client_frame(&[]));
                }
                runner.step(&mut state, &client_frame(&[GO_KEY]));
                assert_eq!(running_names(&runner, &state), [THROW]);
                let mut records = 0;
                while !state.tags().iter().any(|tag| tag == SMOKE_AIM) {
                    assert!(
                        records < records_after,
                        "delay {delay_ms} phase {phase}: late"
                    );
                    runner.step(&mut state, &client_frame(&[GO_KEY]));
                    records += 1;
                }
                assert_eq!(records, records_after, "delay {delay_ms} phase {phase}");
            }
        }
    }

    /// `MountActive` sets `OneTimeScriptDone` while `Mount` is off, and `Mount` in the same
    /// pass; `MountMountUp` needs `OneTimeScriptDone` and starts in the record the rider mounts
    /// (`playeractions_mount.actionlist`, build 25810808; the client played `2373` in that
    /// record, VM 2026-12-10 14:48:18).
    #[test]
    fn the_mount_up_starts_in_the_record_the_mount_action_starts() {
        const ACTIVE: &str = "MountActive";
        const MOUNT_UP: &str = "MountMountUp";
        const MOUNT: &str = "Mount";
        const ONE_TIME: &str = "OneTimeScriptDone";
        let active = ListAction {
            tag_activities: vec![
                TagActivity {
                    condition: Condition::Not(Box::new(Condition::Tag(MOUNT.to_owned()))),
                    resets: false,
                    cases: Vec::new(),
                    default: Some(set(ONE_TIME)),
                },
                TagActivity {
                    condition: Condition::True,
                    resets: false,
                    cases: Vec::new(),
                    default: Some(TagCase {
                        on_exit: TagChange::Keep,
                        ..set(MOUNT)
                    }),
                },
            ],
            ..action(ACTIVE, "", Condition::True)
        };
        let mount_up = action(MOUNT_UP, MOUNT_UP, Condition::Tag(ONE_TIME.to_owned()));
        let runner = runner_of(one_list(
            vec![active, mount_up],
            &[ACTIVE, MOUNT_UP],
            vec![row(MOUNT_UP, ATTACK_MS, false)],
            Vec::new(),
        ));
        let mut state = RunnerState::default();
        let engine = NoEngine;
        runner.step(&mut state, &frame(&[], &[], &engine));
        assert!(
            running_names(&runner, &state)
                .iter()
                .any(|name| name == MOUNT_UP),
            "the mount-up starts in the mount's record"
        );
    }

    /// An action that a record's first walk starts starts its cooldown; the second walk reads it
    /// running and starts no action that waits for no cooldown
    /// (`ApplyCooldownIfExitShootersStance` after `Musket_ShootersStance_Shoot`,
    /// `playeractions_ability_musket.actionlist`, build 25810808).
    #[test]
    fn a_cooldown_started_in_a_record_runs_for_the_record_s_second_walk() {
        const SHOOT: &str = "Musket_ShootersStance_Shoot";
        const APPLY: &str = "ApplyCooldownIfExitShootersStance";
        const STANCE: &str = "Ability_Musket_ShootersStance";
        let shoot = ListAction {
            ability: Some(AbilityUse {
                cooldowns: vec![cooldown_activity(
                    STANCE,
                    Condition::True,
                    CooldownStart::Enable,
                    false,
                )],
                ..AbilityUse::default()
            }),
            ..action(SHOOT, SHOOT, Condition::Input(InputTest::named(ATTACK_KEY)))
        };
        let apply = action(
            APPLY,
            APPLY,
            Condition::All(vec![
                Condition::ActionStatus {
                    action: SHOOT.to_owned(),
                    status: ActionPhase::Installed,
                    time: None,
                },
                Condition::Not(Box::new(Condition::Cooldown(CooldownTest {
                    ability: STANCE.to_owned(),
                    infinite: false,
                }))),
            ]),
        );
        let runner = runner_of(one_list(
            vec![apply, shoot],
            &[APPLY, SHOOT],
            vec![row(SHOOT, ATTACK_MS, false)],
            Vec::new(),
        ));
        let mut state = RunnerState::default();
        let engine = NoEngine;
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        assert_eq!(running_names(&runner, &state), [SHOOT]);
    }

    /// A cooldown activity starts its cooldown as its branch comes to hold, not as its action
    /// starts: a Power Shot load (`Musket_PowerShot_Upperbody`) starts the endless cooldown at
    /// once, and the shot's branch (`PowerShotActive`, `IfMannequinMarker DisableChargedShot`;
    /// here a second key) starts the table's only as it comes; an endless cooldown counts for
    /// `IsInfinite` in the record's later walks. Live 2026-12-13 04:40:08 UTC: each load started
    /// the table's Power Shot cooldown twice at once.
    #[test]
    fn a_cooldown_activity_starts_as_its_branch_comes_to_hold() {
        const LOAD: &str = "Musket_PowerShot_Upperbody";
        const LOADED: &str = "PowerLoaded";
        const POWER_SHOT: &str = "Ability_Musket_PowerShot";
        const SHOT_KEY: &str = "attack_secondary";
        const UPPER_BODY: &str = "UpperBody";
        let load = ListAction {
            ability: Some(AbilityUse {
                cooldowns: vec![
                    cooldown_activity(POWER_SHOT, Condition::True, CooldownStart::Enable, true),
                    cooldown_activity(
                        POWER_SHOT,
                        Condition::Input(InputTest::named(SHOT_KEY)),
                        CooldownStart::Enable,
                        false,
                    ),
                ],
                ..AbilityUse::default()
            }),
            ..action(LOAD, LOAD, Condition::Input(InputTest::named(ATTACK_KEY)))
        };
        let loaded = action(
            LOADED,
            LOADED,
            Condition::Cooldown(CooldownTest {
                ability: POWER_SHOT.to_owned(),
                infinite: true,
            }),
        );
        let runner = runner_of(one_list(
            vec![load, loaded],
            &[LOAD, LOADED],
            vec![
                row(LOAD, ATTACK_MS, false),
                FragmentRow {
                    scopes: vec![UPPER_BODY.to_owned()],
                    ..row(LOADED, ATTACK_MS, false)
                },
            ],
            Vec::new(),
        ));
        let lengths = |state: &mut RunnerState| -> Vec<(String, CooldownLength)> {
            state
                .take_ability_effects()
                .into_iter()
                .filter_map(|effect| match effect {
                    AbilityEffect::Cooldown {
                        ability, length, ..
                    } => Some((ability, length)),
                    _ => None,
                })
                .collect()
        };
        let mut state = RunnerState::default();
        let engine = NoEngine;
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        assert_eq!(
            lengths(&mut state),
            [(POWER_SHOT.to_owned(), CooldownLength::Endless)],
            "the load starts the endless cooldown alone"
        );
        assert!(
            running_names(&runner, &state)
                .iter()
                .any(|name| name == LOADED),
            "the record's later walk reads it endless"
        );
        runner.step(&mut state, &frame(&[ATTACK_KEY, SHOT_KEY], &[], &engine));
        assert_eq!(
            lengths(&mut state),
            [(POWER_SHOT.to_owned(), CooldownLength::Table)],
            "the shot's branch starts the table's"
        );
    }

    /// An engine that holds the passive abilities `held`.
    struct HoldingEngine {
        held: &'static [&'static str],
    }

    impl CageWorld for HoldingEngine {
        fn tag(&self, _tag: &str) -> bool {
            false
        }
        fn marker(&self, _marker: &str) -> bool {
            false
        }
        fn input(&self, _input: &str) -> bool {
            false
        }
        fn ability_active(&self, ability: &str) -> bool {
            self.held
                .iter()
                .any(|own| own.eq_ignore_ascii_case(ability))
        }
    }

    /// An action that only performs an ability is a step of it only for a character who holds
    /// that ability ([`AbilityUse::uses_ability`]): the attacks of `playeractions_attack` (build
    /// 25810808) perform `MarauderPass5`, which no table has, and stay basic attacks (their melee
    /// hits stay with the attack keys); a heart rune's action performs the rune's ability, which
    /// the worn rune grants.
    #[test]
    fn a_perform_makes_an_ability_step_only_of_an_ability_the_character_holds() {
        const PERFORMED: &str = "Ability_Rune_FireStorm";
        let performing = ListAction {
            ability: Some(AbilityUse {
                performs: vec![PERFORMED.to_owned()],
                ..AbilityUse::default()
            }),
            ..action(
                ATTACK,
                ATTACK,
                Condition::Input(InputTest::named(ATTACK_KEY)),
            )
        };
        let runner = runner_of(one_list(
            vec![performing],
            &[ATTACK],
            vec![row(ATTACK, ATTACK_MS, false)],
            Vec::new(),
        ));
        let step_of = |held: &'static [&'static str]| {
            let engine = HoldingEngine { held };
            let mut state = RunnerState::default();
            runner.step(
                &mut state,
                &CageFrame {
                    engine: &engine,
                    ..frame(&[ATTACK_KEY], &[], &NoEngine)
                },
            );
            assert_eq!(state.running.len(), 1, "the action starts");
            state.plays_ability_step()
        };
        assert!(
            !step_of(&[]),
            "a perform of an ability not held is a basic attack"
        );
        assert!(
            step_of(&[PERFORMED]),
            "a perform of a held ability is its step"
        );
    }

    /// An ability action that plays no fragment plays no ability step: `Hatchet_Berserk_Cooldown`
    /// sets Berserk's cooldown while the effect lasts, and the hatchet's attacks play in that time
    /// (`playeractions_ability_hatchet.actionlist`, build 25810808). The same action with a
    /// fragment plays one.
    #[test]
    fn an_ability_action_without_a_fragment_plays_no_ability_step() {
        const COOLDOWN_ACTION: &str = "Hatchet_Berserk_Cooldown";
        const BERSERK: &str = "Ability_Hatchet_Berserk";
        const NO_FRAGMENT: &str = "";
        let plays_step = |fragment: &str| {
            let cooldown = ListAction {
                ability: Some(AbilityUse {
                    cooldowns: vec![cooldown_activity(
                        BERSERK,
                        Condition::True,
                        CooldownStart::Enable,
                        true,
                    )],
                    ..AbilityUse::default()
                }),
                ..action(
                    COOLDOWN_ACTION,
                    fragment,
                    Condition::Input(InputTest::named(ATTACK_KEY)),
                )
            };
            let runner = runner_of(one_list(
                vec![cooldown],
                &[COOLDOWN_ACTION],
                vec![row(ATTACK, ATTACK_MS, false)],
                Vec::new(),
            ));
            let mut state = RunnerState::default();
            runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &NoEngine));
            assert_eq!(state.running.len(), 1, "the action starts");
            assert!(state.running[0].is_step(), "it uses an ability");
            state.plays_ability_step()
        };
        assert!(!plays_step(NO_FRAGMENT), "a cooldown action plays no step");
        assert!(plays_step(ATTACK), "an ability fragment plays its step");
    }

    /// A fishing-like action disables the interactor as it starts and enables it as it ends
    /// (`DisableInteractor` `OnEnter="Disable" OnExit="Enable"`).
    #[test]
    fn can_interact_is_off_while_a_disabling_action_runs() {
        let disabling = ListAction {
            state_activities: vec![StateActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(StateCase::Interactor {
                    on_enter: Some(false),
                    on_exit: Some(true),
                }),
            }],
            ..action(
                ATTACK,
                ATTACK,
                Condition::Input(InputTest::named(ATTACK_KEY)),
            )
        };
        let runner = runner_of(one_list(
            vec![disabling],
            &[ATTACK],
            vec![row(ATTACK, ATTACK_MS, false)],
            Vec::new(),
        ));
        let engine = NoEngine;
        let can_interact = EngineTest::named(CAN_INTERACT_TEST);
        let mut state = RunnerState::default();
        let idle = frame(&[], &[], &engine);
        assert!(RunnerWorld::of(&runner, &state, &idle).other(&can_interact));
        let pressed = frame(&[ATTACK_KEY], &[], &engine);
        runner.step(&mut state, &pressed);
        assert_eq!(state.running.len(), 1);
        assert!(
            !RunnerWorld::of(&runner, &state, &pressed).other(&can_interact),
            "the action disabled it"
        );
        while !state.running.is_empty() {
            runner.step(&mut state, &idle);
        }
        assert!(
            RunnerWorld::of(&runner, &state, &idle).other(&can_interact),
            "its end enabled it"
        );
    }

    /// A `SetLoadedAmmo` activity loads the weapon as its action starts and empties it as the
    /// action ends, each load drained once (`Ability_Blunderbuss_MortarShot` loads 3 shots,
    /// its mode sets 0 on exit).
    #[test]
    fn set_loaded_ammo_loads_on_enter_and_on_exit_once() {
        const MORTAR_SHOTS: u8 = 3;
        let loading = ListAction {
            state_activities: vec![StateActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(StateCase::LoadedAmmo {
                    on_enter: Some(AmmoLoad::Count(MORTAR_SHOTS)),
                    on_exit: Some(AmmoLoad::Count(0)),
                }),
            }],
            ..action(
                ATTACK,
                ATTACK,
                Condition::Input(InputTest::named(ATTACK_KEY)),
            )
        };
        let runner = runner_of(one_list(
            vec![loading],
            &[ATTACK],
            vec![row(ATTACK, ATTACK_MS, false)],
            Vec::new(),
        ));
        let engine = NoEngine;
        let mut state = RunnerState::default();
        let idle = frame(&[], &[], &engine);
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        assert_eq!(state.take_ammo_loads(), [AmmoLoad::Count(MORTAR_SHOTS)]);
        assert!(state.take_ammo_loads().is_empty(), "drained once");
        while !state.running.is_empty() {
            runner.step(&mut state, &idle);
        }
        assert_eq!(state.take_ammo_loads(), [AmmoLoad::Count(0)]);
    }

    /// An action runs from the record that starts it to the one that ends it, by its name in
    /// any case.
    #[test]
    fn an_action_runs_by_its_name_while_it_plays() {
        let runner = runner_of(one_list(
            vec![action(
                ATTACK,
                ATTACK,
                Condition::Input(InputTest::named(ATTACK_KEY)),
            )],
            &[ATTACK],
            vec![row(ATTACK, ATTACK_MS, false)],
            Vec::new(),
        ));
        let engine = NoEngine;
        let mut state = RunnerState::default();
        assert!(!runner.runs(&state, ATTACK));
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        assert!(runner.runs(&state, &ATTACK.to_ascii_uppercase()));
        let idle = frame(&[], &[], &engine);
        while !state.running.is_empty() {
            runner.step(&mut state, &idle);
        }
        assert!(!runner.runs(&state, ATTACK), "it ended");
    }

    /// The shot of an action that casts a spell is the spell's: the runner casts the spell and
    /// shoots no shot of the fragment, and a stance's attack of that action is a spell shot
    /// ([`CageRunner::is_spell_shot`], by the action's name in any case). A melee hit of such an
    /// action, and a shot of an action with no cast, are their own.
    #[test]
    fn a_shot_of_an_action_that_casts_a_spell_is_the_spell_s() {
        const FIRE_MS: u64 = 100;
        const RANGE_M: f32 = 50.0;
        const WINDOW_MS: [u64; 2] = [100, 200];
        const SPELL: &str = "Elemental_Fire_Projectile";
        const SHOOT: &str = "Bow_Shoot_HipFire";
        const SHOOT_KEY: &str = "attack_shoot";
        let shot = AttackHit::HitScan {
            fire_ms: FIRE_MS,
            range_m: RANGE_M,
        };
        let casting = ListAction {
            casts: vec![AbilityCast {
                condition: Condition::True,
                kind: CastKind::Plain,
                spell: SpellRow {
                    id: SPELL.to_owned(),
                    types: None,
                    shape: None,
                    radius_m: None,
                    cast_distance_m: None,
                    duration_ms: None,
                    damage_row: Some(ATTACK.to_owned()),
                    status_effects: Vec::new(),
                    target_types: None,
                    mana_cost: None,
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
            ..action(
                ATTACK,
                ATTACK,
                Condition::Input(InputTest::named(ATTACK_KEY)),
            )
        };
        let shooting = action(SHOOT, SHOOT, Condition::Input(InputTest::named(SHOOT_KEY)));
        let fragment = FragmentRow {
            hit: Some(attack_of(ATTACK, shot.clone())),
            ..row(ATTACK, ATTACK_MS, false)
        };
        let runner = runner_of(one_list(
            vec![casting, shooting],
            &[ATTACK, SHOOT],
            vec![fragment],
            Vec::new(),
        ));
        let mut state = RunnerState::default();
        let engine = NoEngine;
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        let effects = state.take_ability_effects();
        let casts = effects
            .iter()
            .filter(|effect| matches!(effect, AbilityEffect::Cast { .. }))
            .count();
        assert_eq!((shots(&effects), casts), (0, 1), "the spell, no shot");
        assert!(runner.is_spell_shot(&attack_of(ATTACK, shot.clone())));
        assert!(
            runner.is_spell_shot(&attack_of(&ATTACK.to_ascii_uppercase(), shot.clone())),
            "by its name in any case"
        );
        let melee = AttackHit::Melee {
            window_ms: WINDOW_MS,
            homing: None,
            shapes: Vec::new(),
        };
        assert!(
            !runner.is_spell_shot(&attack_of(ATTACK, melee)),
            "its melee hit"
        );
        assert!(
            !runner.is_spell_shot(&attack_of(SHOOT, shot)),
            "a shot of an action with no cast"
        );
    }

    #[test]
    fn a_basic_melee_attack_sends_a_swing_and_no_shot() {
        const WINDOW_MS: [u64; 2] = [100, 200];
        let (_, mut state) = attack_started(AttackHit::Melee {
            window_ms: WINDOW_MS,
            homing: None,
            shapes: Vec::new(),
        });
        let effects = state.take_ability_effects();
        assert_eq!((shots(&effects), strikes(&effects)), (0, 0));
        let swings = effects
            .iter()
            .filter(|effect| matches!(effect, AbilityEffect::Swing { .. }))
            .count();
        assert_eq!(swings, 1, "one swing at the fragment's start");
    }

    fn running_names(runner: &CageRunner, state: &RunnerState) -> Vec<String> {
        runner
            .running(state)
            .iter()
            .map(|text| {
                let name = text.split(':').next().unwrap_or_default();
                name.strip_prefix(STEP_MARK).unwrap_or(name).to_owned()
            })
            .collect()
    }

    #[test]
    fn a_moderate_own_cell_reinstalls_in_place_and_starts_its_reset_tags_again() {
        let nav = ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: true,
                cases: vec![(Condition::Input(InputTest::named(RUN_KEY)), set(RUN))],
                default: Some(set(WALK)),
            }],
            ..action("Nav", STRAFE, Condition::Input(InputTest::named(FORWARD)))
        };
        let cage = one_list(vec![nav], &["Nav"], vec![row(STRAFE, 0, true)], Vec::new());
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[FORWARD], &[], &engine));
        assert_eq!(state.tags(), [WALK]);
        let started = state.running[0].fragment_us;
        runner.step(&mut state, &frame(&[FORWARD, RUN_KEY], &[], &engine));
        assert_eq!(state.tags(), [RUN], "the speed tag picks its case again");
        assert_eq!(
            state.running[0].fragment_us, started,
            "the fragment plays on"
        );
    }

    /// A layer fragment with no row for its tags ends its action after
    /// [`ROWLESS_FRAGMENT_RECORDS`] records ([`CageRunner::rowless_fragment_ended`]), as the
    /// client rested from the bow's rowless `Bow_Charge` (live 2026-12-17, records 9769 to 9771);
    /// the same action with a row plays on.
    #[test]
    fn an_action_whose_fragment_has_no_row_ends_after_two_records() {
        const SHOOT_KEY: &str = "attack_shoot";
        const LONG_MS: u64 = 3_000;
        let engine = NoEngine;
        for (rows, plays_on) in [
            (Vec::new(), false),
            (vec![row(ATTACK, LONG_MS, false)], true),
        ] {
            let cage = one_list(
                vec![action(
                    ATTACK,
                    ATTACK,
                    Condition::Input(InputTest::named(SHOOT_KEY)),
                )],
                &[ATTACK],
                rows,
                Vec::new(),
            );
            let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer()), Arc::new(states()));
            let mut state = RunnerState::default();
            runner.step(&mut state, &frame(&[SHOOT_KEY], &[], &engine));
            runner.step(&mut state, &frame(&[], &[], &engine));
            assert_eq!(running_names(&runner, &state), [ATTACK], "shown one record");
            runner.step(&mut state, &frame(&[], &[], &engine));
            assert_eq!(
                running_names(&runner, &state).contains(&ATTACK.to_owned()),
                plays_on,
                "a row: {plays_on}"
            );
        }
    }

    #[test]
    fn an_action_whose_activation_needs_its_fragment_stopped_does_not_reinstall_while_it_plays() {
        const SHOT: &str = "Bow_Shoot_HipFire";
        const SHOOT_KEY: &str = "attack_shoot";
        const SHOT_LENGTH_MS: u64 = 1_573;
        let runner = |needs_stopped: bool| {
            let press = Condition::Input(InputTest::named(SHOOT_KEY));
            let activation = if needs_stopped {
                Condition::All(vec![
                    press,
                    Condition::Not(Box::new(Condition::FragmentPlaying {
                        fragment: None,
                        time: None,
                    })),
                ])
            } else {
                press
            };
            let own_cell = GridRule {
                scope: ScopeBehavior::Aggressive,
                ..rule(SHOT, SHOT, RuleTransition::Always)
            };
            let cage = one_list(
                vec![action(SHOT, SHOT, activation)],
                &[SHOT],
                vec![row(SHOT, SHOT_LENGTH_MS, false)],
                vec![own_cell],
            );
            CageRunner::new(Arc::new(cage), Arc::new(slayer()), Arc::new(states()))
        };
        let engine = NoEngine;
        for (needs_stopped, plays_on) in [(true, true), (false, false)] {
            let runner = runner(needs_stopped);
            let mut state = RunnerState::default();
            runner.step(&mut state, &frame(&[SHOOT_KEY], &[], &engine));
            let started = state.running[0].fragment_us;
            runner.step(&mut state, &frame(&[], &[], &engine));
            runner.step(&mut state, &frame(&[SHOOT_KEY], &[], &engine));
            assert_eq!(
                state.running[0].fragment_us == started,
                plays_on,
                "needs its fragment stopped: {needs_stopped}"
            );
        }
    }

    /// An upper-layer action that its exit marker ends leaves its layer at rest at once; one
    /// that its `IfFragmentDone` ends before the fragment played out leaves a tail
    /// ([`CageRunner::ends_by_fragment_done`]): `Inventory_UpperBody`, whose deactivation is
    /// `IfFragmentDone` (host fragment) or the `Inventory_Exit_Done` marker
    /// (`playeractions_inventory`, build 25810808).
    #[test]
    fn an_upper_action_ended_by_its_exit_marker_leaves_no_tail() {
        const INVENTORY: &str = "Inventory_UpperBody";
        const INVENTORY_EXIT: &str = "Inventory_UpperBody_Exit";
        const INVENTORY_KEY: &str = "inventory";
        const EXIT_DONE: &str = "Inventory_Exit_Done";
        const INVENTORY_STATE: u8 = 34;
        /// The moving `Inventory_UpperBody_Exit` entry: 1,800 ms, its marker at 0 ms.
        const EXIT_LENGTH_MS: u64 = 1_800;
        const EXIT_DONE_MS: u64 = 0;
        /// An `IfFragmentDone` offset that ends the action well before the fragment's end.
        const EXIT_OFFSET_MS: u32 = 1_500;
        let runner = |with_marker: bool| {
            let inventory = ListAction {
                deactivation: Some(Condition::Any(vec![
                    Condition::FragmentDone {
                        fragment: None,
                        exit_offset_ms: EXIT_OFFSET_MS,
                    },
                    Condition::Marker(EXIT_DONE.to_owned()),
                ])),
                ..action(
                    INVENTORY,
                    INVENTORY_EXIT,
                    Condition::Input(InputTest::named(INVENTORY_KEY)),
                )
            };
            let markers = with_marker
                .then(|| FragmentMarker {
                    name: EXIT_DONE.to_owned(),
                    start_ms: EXIT_DONE_MS,
                    end_ms: None,
                })
                .into_iter()
                .collect();
            let exit = FragmentRow {
                scopes: vec![UPPER_BODY_SCOPE.to_owned()],
                markers,
                ..row(INVENTORY_EXIT, EXIT_LENGTH_MS, false)
            };
            let states = FragmentStates {
                fragments: vec![FragmentState {
                    layer: UPPER_LAYER,
                    ..body_state(INVENTORY_EXIT, INVENTORY_STATE)
                }],
            };
            let cage = one_list(vec![inventory], &[INVENTORY], vec![exit], Vec::new());
            CageRunner::new(Arc::new(cage), Arc::new(slayer()), Arc::new(states))
        };
        let engine = NoEngine;
        for (case, with_marker, tail) in
            [("exit marker", true, false), ("fragment done", false, true)]
        {
            let runner = runner(with_marker);
            let mut state = RunnerState::default();
            runner.step(&mut state, &frame(&[INVENTORY_KEY], &[], &engine));
            let mut records: u64 = 0;
            while !state.running.is_empty() {
                assert!(
                    state.tails.is_empty(),
                    "{case}: no tail while the action runs"
                );
                runner.step(&mut state, &frame(&[], &[], &engine));
                records += 1;
                assert!(
                    records * FRAME_MS < EXIT_LENGTH_MS,
                    "{case}: the action ends before its fragment plays out"
                );
            }
            assert_eq!(!state.tails.is_empty(), tail, "{case}: the tail");
        }
    }

    #[test]
    fn an_action_ends_on_its_exit_marker_and_its_branch_clear_waits_for_the_settle() {
        let stop = ListAction {
            deactivation: Some(Condition::Marker(EXIT_MARKER.to_owned())),
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(TagCase {
                    on_exit: TagChange::Keep,
                    ..set(WALK)
                }),
            }],
            group_clears: vec![GroupClear {
                condition: Condition::Not(Box::new(Condition::Marker(SETTLE_MARKER.to_owned()))),
                resets: false,
                group: NAV_GROUP.to_owned(),
                on_enter: true,
                on_exit: false,
            }],
            ..action(STOP, STOP, Condition::Input(InputTest::named(STOP_KEY)))
        };
        let marker = |name: &str, start_ms, end_ms| FragmentMarker {
            name: name.to_owned(),
            start_ms,
            end_ms,
        };
        let fragment = FragmentRow {
            markers: vec![
                marker(SETTLE_MARKER, 0, Some(SETTLE_MS)),
                marker(EXIT_MARKER, EXIT_MS, None),
            ],
            ..row(STOP, 4_000, false)
        };
        let cage = one_list(vec![stop], &["Nav"], vec![fragment], Vec::new());
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[STOP_KEY], &[], &engine));
        assert_eq!(state.tags(), [WALK], "settling: no clear yet");
        let mut records = 1;
        while state.tags() == [WALK] {
            runner.step(&mut state, &frame(&[], &[], &engine));
            records += 1;
        }
        // The fragment's time counts the record that started it
        // ([`RunnerState::record_start_us`]): the settle is over in the record whose time
        // reaches its end, and the clear's marker test reads that record's clips in the record
        // after ([`RunnerWorld::clips_us`]).
        assert_eq!(
            records,
            usize::try_from(SETTLE_MS.div_ceil(FRAME_MS) + 1).expect("records"),
            "the clear comes once the settle marker is over"
        );
        assert_eq!(running_names(&runner, &state), [STOP]);
        while !state.running.is_empty() {
            runner.step(&mut state, &frame(&[], &[], &engine));
        }
        // Its time counts its start record ([`RunnerState::record_start_us`]): it ends in the
        // record after the one whose time reaches the exit marker ([`RunnerWorld::clips_us`]).
        assert!(
            state.now_ms() >= EXIT_MS && state.now_ms() < EXIT_MS + 2 * FRAME_MS,
            "it ends on its exit marker, long before its 4 s fragment: {}",
            state.now_ms()
        );
    }

    #[test]
    fn an_action_that_stops_on_its_fragment_done_stops_two_tenths_before_the_end_of_its_clip() {
        // The run's `Nav_Stop` of build 25810808: 0.733 s of clip, and an `IfFragmentDone` that
        // names no `ExitOffsetSeconds` (retail: the commonest end of the 733 ms rows is 6 records
        // before their length, 3,549 of 5,579).
        const LENGTH_MS: u64 = 733;
        let stop = ListAction {
            deactivation: Some(nav_stop_fragment_done()),
            ..action(STOP, STOP, Condition::Input(InputTest::named(STOP_KEY)))
        };
        let fragment = row(STOP, LENGTH_MS, false);
        let cage = one_list(vec![stop], &["Nav"], vec![fragment], Vec::new());
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[STOP_KEY], &[], &engine));
        assert_eq!(running_names(&runner, &state), [STOP]);
        let started = state.running[0].fragment_us;
        while !state.running.is_empty() {
            runner.step(&mut state, &frame(&[], &[], &engine));
        }
        // It stops in the first record whose end passes 0.533 s ([`FragmentEnd::Passed`] with
        // an exit offset).
        let played = span_ms(started, state.clock_us);
        let stop_ms = LENGTH_MS - UNNAMED_EXIT_OFFSET_MS;
        assert!(
            (stop_ms + 1..=stop_ms + FRAME_MS).contains(&played),
            "it stops in the first record whose end passes 0.533 s: {played}"
        );
    }

    #[test]
    fn a_fragment_whose_tags_lose_every_row_plays_its_row_to_the_end() {
        // Play 20261206c from record 3340: `Nav_Stop` on its sprint row (1.5 s) clears its
        // `NavigationType` once its settle is over (267 ms), no row holds after that, and the
        // client plays the sprint row on; its first row (`Crouch`, `Exhausted`) would end it on
        // its `NavStop_Exit` at 333 ms. Its `IfFragmentDone` names no `ExitOffsetSeconds`.
        const SPRINT_ROW_MS: u64 = 1_500;
        const FIRST_ROW_MS: u64 = 30_000;
        const SETTLE_END_MS: u64 = 267;
        const FIRST_ROW_EXIT_MS: u64 = 333;
        const SPRINT_SEQUENCE: u32 = 0;
        let stop = ListAction {
            deactivation: Some(Condition::Any(vec![
                nav_stop_fragment_done(),
                Condition::Marker(EXIT_MARKER.to_owned()),
            ])),
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(set(RUN)),
            }],
            group_clears: vec![GroupClear {
                condition: Condition::Not(Box::new(Condition::Marker(SETTLE_MARKER.to_owned()))),
                resets: false,
                group: NAV_GROUP.to_owned(),
                on_enter: true,
                on_exit: true,
            }],
            ..action(STOP, STOP, Condition::Input(InputTest::named(STOP_KEY)))
        };
        let marker = |name: &str, start_ms, end_ms| FragmentMarker {
            name: name.to_owned(),
            start_ms,
            end_ms,
        };
        let first = FragmentRow {
            tags: vec![CROUCH.to_owned()],
            markers: vec![
                marker(SETTLE_MARKER, 0, Some(SETTLE_END_MS)),
                marker(EXIT_MARKER, FIRST_ROW_EXIT_MS, None),
            ],
            ..row(STOP, FIRST_ROW_MS, false)
        };
        let sprint = FragmentRow {
            tags: vec![RUN.to_owned()],
            markers: vec![marker(SETTLE_MARKER, 0, Some(SETTLE_END_MS))],
            ..row(STOP, SPRINT_ROW_MS, false)
        };
        let cage = one_list(vec![stop], &["Nav"], vec![first, sprint], Vec::new());
        let runner = CageRunner::new(
            Arc::new(cage),
            Arc::new(tagged_slayer(STOP, &[&[RUN], &[CROUCH]])),
            Arc::new(FragmentStates {
                fragments: vec![body_state(STOP, IDLE_STATE)],
            }),
        );
        let engine = NoEngine;
        let mut state = RunnerState::default();
        let first_play = runner.step(&mut state, &frame(&[STOP_KEY], &[], &engine));
        let played_row = Some((IDLE_STATE, Some(SPRINT_SEQUENCE)));
        assert_eq!(first_layer(&first_play), played_row);
        let started = state.running[0].fragment_us;
        let mut cleared = false;
        while !state.running.is_empty() {
            let plays = runner.step(&mut state, &frame(&[], &[], &engine));
            if !state.running.is_empty() {
                cleared |= !state.tags().iter().any(|tag| tag == RUN);
                assert_eq!(first_layer(&plays), played_row, "the sprint row plays on");
            }
        }
        assert!(
            cleared,
            "the clear put out the navigation tags while it played"
        );
        // It ends in the first record whose end passes 0.2 s before the end of its sprint row
        // ([`FragmentEnd::Passed`] with an exit offset).
        let played = span_ms(started, state.clock_us);
        let stop_ms = SPRINT_ROW_MS - UNNAMED_EXIT_OFFSET_MS;
        assert!(
            (stop_ms + 1..=stop_ms + FRAME_MS).contains(&played),
            "it ends 0.2 s before the end of its sprint row: {played}"
        );
    }

    #[test]
    fn a_looping_fragment_whose_tags_give_another_row_plays_that_row() {
        // Play 20261204: `Idle_Bow_Aim` to `Idle_Bow` and `Strafe_Bow_Aim` to `Strafe_Bow`
        // inside one fragment, with no take-over between.
        const AIM: &str = "Aim";
        const AIM_KEY: &str = "aim";
        const PLAIN_SEQUENCE: u32 = 0;
        const AIM_SEQUENCE: u32 = 1;
        let idle = ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::Input(InputTest::named(AIM_KEY)),
                resets: false,
                cases: Vec::new(),
                default: Some(set(AIM)),
            }],
            ..action(IDLE, IDLE, Condition::True)
        };
        let aimed = FragmentRow {
            tags: vec![AIM.to_owned()],
            ..row(IDLE, 0, true)
        };
        let cage = one_list(
            vec![idle],
            &["Idle"],
            vec![row(IDLE, 0, true), aimed],
            vec![rule("Idle", "Idle", RuleTransition::Never)],
        );
        let runner = CageRunner::new(
            Arc::new(cage),
            Arc::new(tagged_slayer(IDLE, &[&[], &[AIM]])),
            Arc::new(FragmentStates {
                fragments: vec![body_state(IDLE, IDLE_STATE)],
            }),
        );
        let engine = NoEngine;
        let mut state = RunnerState::default();
        let still = runner.step(&mut state, &frame(&[], &[], &engine));
        assert_eq!(
            first_layer(&still),
            Some((IDLE_STATE, Some(PLAIN_SEQUENCE)))
        );
        let started = state.running[0].fragment_us;
        let aiming = runner.step(&mut state, &frame(&[AIM_KEY], &[], &engine));
        assert_eq!(
            first_layer(&aiming),
            Some((IDLE_STATE, Some(AIM_SEQUENCE))),
            "the aim row holds and plays"
        );
        let after = runner.step(&mut state, &frame(&[], &[], &engine));
        assert_eq!(
            first_layer(&after),
            Some((IDLE_STATE, Some(PLAIN_SEQUENCE))),
            "the plain row holds again and plays"
        );
        assert_eq!(
            state.running[0].fragment_us, started,
            "one fragment plays on"
        );
    }

    /// An action a transition clip starts plays in the starting action's layer and state when
    /// retail never started its fragment (the musket's stance: ready, then aim in the same
    /// slot), and in its own fragment's state when the table has it.
    #[test]
    fn a_step_with_no_retail_state_plays_in_the_state_of_the_action_that_started_it() {
        const READY: &str = "Ready";
        const AIM_STEP: &str = "Aim_SubState";
        const READY_KEY: &str = "ready";
        /// After the ready's transition clip.
        const STEP_RECORDS: usize = 3;
        let ready_row = FragmentRow {
            transitions: vec![FragmentTransition {
                to: TransitionTo::Action(AIM_STEP.to_owned()),
                input: None,
                condition: None,
                start_ms: FRAME_MS,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            ..row(IDLE, 0, true)
        };
        let cage = || {
            one_list(
                vec![
                    action(READY, IDLE, Condition::Input(InputTest::named(READY_KEY))),
                    action(AIM_STEP, ATTACK, Condition::Not(Box::new(Condition::True))),
                ],
                &["Idle", "Idle"],
                vec![ready_row.clone(), row(ATTACK, 0, true)],
                Vec::new(),
            )
        };
        let played_after = |states: FragmentStates| {
            let runner = CageRunner::new(Arc::new(cage()), Arc::new(slayer()), Arc::new(states));
            let engine = NoEngine;
            let mut state = RunnerState::default();
            let mut plays = runner.step(&mut state, &frame(&[READY_KEY], &[], &engine));
            for _ in 0..STEP_RECORDS {
                plays = runner.step(&mut state, &frame(&[], &[], &engine));
            }
            assert_eq!(running_names(&runner, &state), [AIM_STEP]);
            first_layer(&plays)
        };
        let aim_sequence = Some(ATTACK_SEQUENCE);
        assert_eq!(
            played_after(FragmentStates {
                fragments: vec![body_state(IDLE, IDLE_STATE)],
            }),
            Some((IDLE_STATE, aim_sequence)),
            "no row: the ready's state"
        );
        assert_eq!(
            played_after(states()),
            Some((ATTACK_STATE, aim_sequence)),
            "a row: its own state"
        );
    }

    #[test]
    fn an_action_changes_the_status_effects_of_its_branches_as_it_starts_and_stops() {
        // The ranged attack's sprint delay under `Not IsMelee` (`playeractions_attack`, build
        // 25810808), and an activity of the four row kinds.
        const SHOOT: &str = "Attack_Shoot";
        const SHOOT_KEY: &str = "attack_shoot";
        const MELEE: &str = "Melee";
        const LENGTH_MS: u64 = 100;
        let effects = |change: StatusEffectChange| StateActivity {
            condition: Condition::True,
            resets: false,
            cases: Vec::new(),
            default: Some(StateCase::StatusEffects(change)),
        };
        let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        let shoot = ListAction {
            deactivation: Some(Condition::FragmentDone {
                fragment: None,
                exit_offset_ms: 0,
            }),
            state_activities: vec![
                StateActivity {
                    condition: Condition::Not(Box::new(Condition::Tag(MELEE.to_owned()))),
                    ..effects(StatusEffectChange {
                        apply_on_enter: owned(&["Sprint_Delay_Timer"]),
                        ..StatusEffectChange::default()
                    })
                },
                effects(StatusEffectChange {
                    remove_on_enter: owned(&["Old"]),
                    apply_on_exit: owned(&["After"]),
                    remove_on_exit: owned(&["During"]),
                    owned_only: true,
                    ..StatusEffectChange::default()
                }),
            ],
            ..action(SHOOT, SHOOT, Condition::Input(InputTest::named(SHOOT_KEY)))
        };
        let cage = one_list(
            vec![shoot],
            &["Attack"],
            vec![row(SHOOT, LENGTH_MS, false)],
            Vec::new(),
        );
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let removed = |effect: &str| EffectChange::Remove {
            effect: effect.to_owned(),
            one_stack: false,
            owned_only: true,
        };
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[SHOOT_KEY], &[], &engine));
        assert_eq!(
            state.take_effects(),
            [
                EffectChange::Apply("Sprint_Delay_Timer".to_owned()),
                removed("Old")
            ]
        );
        while !state.running.is_empty() {
            runner.step(&mut state, &frame(&[], &[], &engine));
        }
        assert_eq!(
            state.take_effects(),
            [removed("During"), EffectChange::Apply("After".to_owned())],
            "the delay has no exit row"
        );
        let melee = CageFrame {
            tags: vec![MELEE.to_owned()],
            ..frame(&[SHOOT_KEY], &[], &engine)
        };
        runner.step(&mut state, &melee);
        assert_eq!(
            state.take_effects(),
            [removed("Old")],
            "a melee attack does not delay the sprint"
        );
    }

    #[test]
    fn a_held_key_that_its_press_start_cleared_reads_held_again_and_gives_the_heavy() {
        const PRESS: &str = "Attack_Start_Charge";
        const LIGHT: &str = "Attack_Primary_C1";
        const HEAVY: &str = "Attack_Heavy";
        const PRESS_KEY: &str = "attack_primary";
        const HOLD_KEY: &str = "attack_primary_hold";
        const RELEASE_KEY: &str = "attack_primary_release";
        const LIGHT_UNTIL_MS: u64 = 333;
        const HEAVY_UNTIL_MS: u64 = 667;
        let cleared = |input: &str| StateActivity {
            condition: Condition::True,
            resets: false,
            cases: Vec::new(),
            default: Some(StateCase::ClearInput {
                input: input.to_owned(),
                on_enter: true,
                on_exit: false,
            }),
        };
        let press = ListAction {
            state_activities: vec![cleared(PRESS_KEY), cleared(HOLD_KEY)],
            ..action(PRESS, PRESS, Condition::Input(InputTest::named(PRESS_KEY)))
        };
        let never = || Condition::Not(Box::new(Condition::True));
        let transition = |to: &str, condition: Condition, start_ms, end_ms| FragmentTransition {
            to: TransitionTo::Action(to.to_owned()),
            input: None,
            condition: Some(condition),
            start_ms,
            end_ms: Some(end_ms),
            buffer_start_ms: None,
            locked_key: None,
        };
        // The great axe's press start (`player_greataxe.adb`, build 25810808), trimmed.
        let press_row = FragmentRow {
            transitions: vec![
                transition(
                    LIGHT,
                    Condition::All(vec![
                        Condition::Not(Box::new(Condition::Input(InputTest::named(PRESS_KEY)))),
                        Condition::Not(Box::new(Condition::Input(InputTest::named(HOLD_KEY)))),
                    ]),
                    0,
                    LIGHT_UNTIL_MS,
                ),
                transition(
                    HEAVY,
                    Condition::Input(InputTest::named(RELEASE_KEY)),
                    LIGHT_UNTIL_MS,
                    HEAVY_UNTIL_MS,
                ),
            ],
            ..row(PRESS, 700, false)
        };
        let cage = one_list(
            vec![
                press,
                action(LIGHT, LIGHT, never()),
                action(HEAVY, HEAVY, never()),
            ],
            &["Attack", "Attack", "Attack"],
            vec![
                press_row,
                row(LIGHT, ATTACK_MS, false),
                row(HEAVY, ATTACK_MS, false),
            ],
            Vec::new(),
        );
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let mut held = RunnerState::default();
        runner.step(&mut held, &frame(&[PRESS_KEY], &[], &engine));
        while held.now_ms() < LIGHT_UNTIL_MS + FRAME_MS {
            runner.step(&mut held, &frame(&[HOLD_KEY], &[], &engine));
            assert_eq!(running_names(&runner, &held), [PRESS], "held: no light");
        }
        runner.step(&mut held, &frame(&[RELEASE_KEY], &[], &engine));
        runner.step(&mut held, &frame(&[], &[], &engine));
        assert_eq!(running_names(&runner, &held), [HEAVY]);
        let mut tapped = RunnerState::default();
        runner.step(&mut tapped, &frame(&[PRESS_KEY], &[], &engine));
        runner.step(&mut tapped, &frame(&[], &[], &engine));
        runner.step(&mut tapped, &frame(&[], &[], &engine));
        assert_eq!(
            running_names(&runner, &tapped),
            [LIGHT],
            "let go at once: the light"
        );
    }

    /// The records of a held attack key by name: a keyboard's hold set
    /// (`nw_messages::client_keys::ATTACK_KEYS`) and a pad's (`PAD_ATTACK_KEYS`).
    const KEYBOARD_ATTACK_HOLD: [&str; 4] = [
        "attack_primary_hold",
        "aim_shoot_hold",
        "aim_shoot_depressed",
        "fishing_primary_hold",
    ];
    const PAD_ATTACK_HOLD: [&str; 8] = [
        "attack_alternate_hold",
        "flycam_moveup",
        "attack_primary_hold",
        "aim_shoot_hold",
        "aim_shoot_depressed",
        "mount_dash_depressed",
        "fishing_primary_hold",
        "aim_shoot_depressed_pad",
    ];
    const ATTACK_PRESS_KEY: &str = "attack_primary";

    /// An action state that clears the attack key's virtual and held inputs as it starts, as
    /// every attack of the player lists does.
    fn clears_attack_inputs() -> Vec<StateActivity> {
        [ATTACK_VIRTUAL_INPUT, ATTACK_HOLD_INPUT]
            .into_iter()
            .map(|input| StateActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(StateCase::ClearInput {
                    input: input.to_owned(),
                    on_enter: true,
                    on_exit: false,
                }),
            })
            .collect()
    }

    /// The greatsword's charged heavy (`player-cage.json` list 2, fragment 189, transition 6):
    /// it goes on to the next charge on `attack_primary_virtual` from [`NEXT_CHARGE_FROM_MS`],
    /// buffered from [`NEXT_CHARGE_BUFFER_MS`].
    const CHARGED_HEAVY: &str = "Attack_Heavy_Charged";
    /// See [`CHARGED_HEAVY`].
    const NEXT_CHARGE: &str = "Attack_Start_Charge_C2";
    /// See [`CHARGED_HEAVY`].
    const CHARGED_HEAVY_MS: u64 = 2_697;
    /// See [`CHARGED_HEAVY`].
    const NEXT_CHARGE_FROM_MS: u64 = 700;
    /// See [`CHARGED_HEAVY`].
    const NEXT_CHARGE_BUFFER_MS: u64 = 100;

    /// A runner of the [`CHARGED_HEAVY`] list.
    fn charged_heavy_runner() -> CageRunner {
        charged_heavy_runner_locked(None)
    }

    /// A runner of the [`CHARGED_HEAVY`] list whose step to [`NEXT_CHARGE`] has the key lockout
    /// `locked_key`.
    fn charged_heavy_runner_locked(locked_key: Option<&str>) -> CageRunner {
        let heavy = ListAction {
            state_activities: clears_attack_inputs(),
            ..action(
                CHARGED_HEAVY,
                CHARGED_HEAVY,
                Condition::Input(InputTest::named(ATTACK_PRESS_KEY)),
            )
        };
        let heavy_row = FragmentRow {
            transitions: vec![FragmentTransition {
                to: TransitionTo::Action(NEXT_CHARGE.to_owned()),
                input: None,
                condition: Some(Condition::Input(InputTest::named(ATTACK_VIRTUAL_INPUT))),
                start_ms: NEXT_CHARGE_FROM_MS,
                end_ms: None,
                buffer_start_ms: Some(NEXT_CHARGE_BUFFER_MS),
                locked_key: locked_key.map(str::to_owned),
            }],
            ..row(CHARGED_HEAVY, CHARGED_HEAVY_MS, false)
        };
        let mut cage = one_list(
            vec![
                heavy,
                action(
                    NEXT_CHARGE,
                    NEXT_CHARGE,
                    Condition::Not(Box::new(Condition::True)),
                ),
            ],
            &["Attack", "Attack"],
            vec![heavy_row, row(NEXT_CHARGE, CHARGED_HEAVY_MS, false)],
            Vec::new(),
        );
        cage.virtual_inputs = vec![attack_virtual_input()];
        runner_of(cage)
    }

    /// The actions `runner` runs three records after the step's time of the [`CHARGED_HEAVY`]
    /// started by a press, with the record inputs `record_at` gives for each runner time.
    fn running_after_charged_heavy(
        runner: &CageRunner,
        record_at: &dyn Fn(u64) -> Vec<&'static str>,
    ) -> Vec<String> {
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[ATTACK_PRESS_KEY], &[], &engine));
        while state.now_ms() < NEXT_CHARGE_FROM_MS + 3 * FRAME_MS {
            let record = record_at(state.now_ms());
            runner.step(&mut state, &frame(&record, &[], &engine));
        }
        running_names(runner, &state)
    }

    /// The charged heavy goes on to the next charge while the key stays held, with a keyboard and
    /// with a pad, [`BUFFERED_EXIT_RECORDS`] records after the first record whose time reaches
    /// the step's time (retail: 22 records after the heavy's start in 2,031 of 2,120 great sword
    /// heavies); a key let go or a held block gives no next charge.
    #[test]
    fn a_held_attack_key_goes_on_to_the_next_charge_at_the_buffered_exit_with_keyboard_and_controller()
     {
        /// The records watched after the buffered exit.
        const WATCH_AFTER: u64 = 5;
        let runner = charged_heavy_runner();
        let engine = NoEngine;
        let blocking: Vec<&str> = KEYBOARD_ATTACK_HOLD
            .into_iter()
            .chain([BLOCK_HOLD_INPUT])
            .collect();
        let cases: [(&[&str], bool); 4] = [
            (&KEYBOARD_ATTACK_HOLD, true),
            (&PAD_ATTACK_HOLD, true),
            (&[], false),
            (&blocking, false),
        ];
        // The press record is record 0, and its frame counts in the fragment's time.
        let instant_record = NEXT_CHARGE_FROM_MS.div_ceil(FRAME_MS) - 1;
        let exit_record = instant_record + u64::from(BUFFERED_EXIT_RECORDS);
        for (held, steps) in cases {
            let mut state = RunnerState::default();
            runner.step(&mut state, &frame(&[ATTACK_PRESS_KEY], &[], &engine));
            let mut started = None;
            for record in 1..=exit_record + WATCH_AFTER {
                runner.step(&mut state, &frame(held, &[], &engine));
                if started.is_none() && running_names(&runner, &state) == [NEXT_CHARGE] {
                    started = Some(record);
                }
            }
            assert_eq!(started, steps.then_some(exit_record), "{held:?}");
        }
    }

    /// A press in the buffer window of a step to a fragment of the running action takes the step
    /// in the first record of its instant clip, with a keyboard and with a pad, not
    /// [`BUFFERED_EXIT_RECORDS`] later: the musket's ready goes on to its shot 8 records after
    /// the record that started it (retail own rifle ledgers, findings 6.12 of
    /// `2026-12-03-cage-engine.md`; `player-cage.json`: `Firearm_ReadyWeapon_UpperBody` to
    /// `Firearm_Shoot_Primary_UpperBody`, buffered from 0, instant from 300 ms).
    #[test]
    fn a_kept_press_takes_a_buffered_step_to_a_fragment_in_its_instant_clip_s_first_record_with_keyboard_and_controller()
     {
        const READY: &str = "Firearm_ReadyWeapon_UpperBody";
        const SHOOT: &str = "Firearm_Shoot_Primary_UpperBody";
        const SHOOT_FROM_MS: u64 = 300;
        const SHOOT_BUFFER_MS: u64 = 0;
        const READY_RECORDS: u32 = 8;
        const LONG_MS: u64 = 2_000;
        const CLIENT_FRAME_S: f32 = 1.0 / 30.0;
        let ready = FragmentRow {
            transitions: vec![FragmentTransition {
                to: TransitionTo::Fragment(SHOOT.to_owned()),
                input: None,
                condition: Some(Condition::Input(InputTest::named(ATTACK_VIRTUAL_INPUT))),
                start_ms: SHOOT_FROM_MS,
                end_ms: None,
                buffer_start_ms: Some(SHOOT_BUFFER_MS),
                locked_key: None,
            }],
            ..row(READY, LONG_MS, false)
        };
        let mut cage = one_list(
            vec![action(
                READY,
                READY,
                Condition::Input(InputTest::named(GO_KEY)),
            )],
            &[READY],
            vec![ready, row(SHOOT, LONG_MS, false)],
            Vec::new(),
        );
        cage.virtual_inputs = vec![attack_virtual_input()];
        let runner = runner_of(cage);
        let engine = NoEngine;
        let client_frame = |inputs: &[&str]| CageFrame {
            frame_us: frame_us(CLIENT_FRAME_S),
            ..frame(inputs, &[], &engine)
        };
        for (device, held) in [
            ("keyboard", KEYBOARD_ATTACK_HOLD.as_slice()),
            ("pad", PAD_ATTACK_HOLD.as_slice()),
        ] {
            let mut state = RunnerState::default();
            runner.step(&mut state, &client_frame(&[GO_KEY]));
            let press: Vec<&str> = held.iter().copied().chain([ATTACK_VIRTUAL_INPUT]).collect();
            runner.step(&mut state, &client_frame(&press));
            let mut records = 1;
            while state
                .running
                .first()
                .is_some_and(|running| running.fragment == READY)
            {
                runner.step(&mut state, &client_frame(&[]));
                records += 1;
            }
            assert_eq!(records, READY_RECORDS, "{device}: the shot's record");
            assert_eq!(
                state
                    .running
                    .first()
                    .map(|running| running.fragment.as_str()),
                Some(SHOOT),
                "{device}: the shot plays"
            );
        }
    }

    /// A step with a key lockout takes no held key, with a keyboard and with a pad: a staff's
    /// cast held through its step to the charge plays on to its end (Observed, patched client
    /// traces 2026-12-07 and 2026-12-08: the client took no such step with the key held; the
    /// server's step made a take-over, the take-over cut the hold for a record, and the next
    /// casts were light). A press in the buffer window or at the step's time takes it.
    #[test]
    fn a_held_attack_key_takes_no_step_with_a_key_lockout_and_a_press_does() {
        /// The staffs' cast steps to the charge lock this key (`player-cage.json`).
        const CANCEL_KEY: &str = "Cancel";
        let runner = charged_heavy_runner_locked(Some(CANCEL_KEY));
        let after = |record_at: &dyn Fn(u64) -> Vec<&'static str>| {
            running_after_charged_heavy(&runner, record_at)
        };
        for (device, held) in [
            ("keyboard", KEYBOARD_ATTACK_HOLD.as_slice()),
            ("pad", PAD_ATTACK_HOLD.as_slice()),
        ] {
            assert_eq!(after(&|_| held.to_vec()), [CHARGED_HEAVY], "{device}: held");
        }
        let press_at = |at_ms: u64| {
            move |now_ms: u64| {
                if (at_ms..at_ms + FRAME_MS).contains(&now_ms) {
                    vec![ATTACK_VIRTUAL_INPUT]
                } else {
                    Vec::new()
                }
            }
        };
        assert_eq!(
            after(&press_at(NEXT_CHARGE_BUFFER_MS * 3)),
            [NEXT_CHARGE],
            "a press in the buffer window"
        );
        assert_eq!(
            after(&press_at(NEXT_CHARGE_FROM_MS)),
            [NEXT_CHARGE],
            "a press at the step's time"
        );
    }

    /// A key held in the buffer window and let go before the step's time gives no step, with a
    /// keyboard and with a pad: only a press is kept (Observed, traced live try 2026-12-08
    /// 00:19 UTC: the great sword and the flail started no light attack after a heavy let go
    /// there; the server did, and the player's next press swung twice). A press in the window
    /// is kept to the step's time.
    #[test]
    fn a_key_let_go_in_the_buffer_window_gives_no_step_and_a_press_there_does() {
        const LET_GO_MS: u64 = 400;
        let runner = charged_heavy_runner();
        // The press's own virtual (input 203); the test list's heavy starts on the key itself.
        let press = [ATTACK_VIRTUAL_INPUT];
        let after = |window: &dyn Fn(u64) -> Vec<&'static str>| {
            running_after_charged_heavy(&runner, window)
        };
        for (device, held) in [
            ("keyboard", KEYBOARD_ATTACK_HOLD.as_slice()),
            ("pad", PAD_ATTACK_HOLD.as_slice()),
        ] {
            let held_then_let_go = after(&|now_ms| {
                if now_ms < LET_GO_MS {
                    held.to_vec()
                } else {
                    Vec::new()
                }
            });
            assert_eq!(held_then_let_go, [CHARGED_HEAVY], "{device}: let go");
        }
        let pressed = after(&|now_ms| {
            if (LET_GO_MS..LET_GO_MS + FRAME_MS).contains(&now_ms) {
                press.to_vec()
            } else {
                Vec::new()
            }
        });
        assert_eq!(pressed, [NEXT_CHARGE], "a press in the window is kept");
    }

    /// The tag of a throw aim (`Hatchet_AimThrow_FullBody` sets it).
    const AIM_TAG: &str = "Aim";
    /// The pad's attack press input.
    const PAD_PRESS_KEY: &str = "attack_primary_pad";
    /// The sequences of [`slayer`], counted from 0.
    const IDLE_SEQUENCE: u32 = 0;
    const STRAFE_SEQUENCE: u32 = 1;
    const ATTACK_SEQUENCE: u32 = 2;
    /// When the attack's transition clip to [`STRAFE`] starts ([`proposal_runner`]).
    const STEP_FROM_MS: u64 = 300;

    /// `attack_primary_virtual` as `playerinput_combat.actionlist` has it, its weapon tags left
    /// out: a press of either device with no [`AIM_TAG`].
    fn attack_virtual_input() -> (String, Condition) {
        let press = |key: &str| {
            Condition::All(vec![
                Condition::Input(InputTest::named(key)),
                Condition::Not(Box::new(Condition::Tag(AIM_TAG.to_owned()))),
            ])
        };
        (
            ATTACK_VIRTUAL_INPUT.to_owned(),
            Condition::Any(vec![press(ATTACK_PRESS_KEY), press(PAD_PRESS_KEY)]),
        )
    }

    /// A record of `inputs`, with the tag [`AIM_TAG`] when `aim`.
    fn aim_frame<'a>(inputs: &[&str], aim: bool, engine: &'a NoEngine) -> CageFrame<'a> {
        CageFrame {
            tags: if aim {
                vec![AIM_TAG.to_owned()]
            } else {
                Vec::new()
            },
            ..frame(inputs, &[], engine)
        }
    }

    /// The attack key's virtual input is off in a throw aim, with a keyboard and with a pad,
    /// pressed or held: its condition rules it out, though the record holds it (live 2026-12-08,
    /// records 5249 to 5326: a hatchet's throw press held `attack_primary_virtual`, the client
    /// started no attack and the server ran its swings, which pulled the client's body).
    #[test]
    fn the_attack_key_s_virtual_input_is_off_in_a_throw_aim_with_keyboard_and_controller() {
        let mut cage = one_list(
            vec![action(
                "Attack",
                ATTACK,
                Condition::Input(InputTest::named(ATTACK_VIRTUAL_INPUT)),
            )],
            &["Attack"],
            vec![row(ATTACK, ATTACK_MS, false)],
            Vec::new(),
        );
        cage.virtual_inputs = vec![attack_virtual_input()];
        let runner = runner_of(cage);
        let engine = NoEngine;
        let keyboard = [ATTACK_PRESS_KEY, ATTACK_VIRTUAL_INPUT];
        let pad = [PAD_PRESS_KEY, ATTACK_VIRTUAL_INPUT];
        let cases: [(&[&str], bool, &[&str]); 8] = [
            (&keyboard, false, &["Attack"]),
            (&keyboard, true, &[]),
            (&pad, false, &["Attack"]),
            (&pad, true, &[]),
            (&KEYBOARD_ATTACK_HOLD, false, &["Attack"]),
            (&KEYBOARD_ATTACK_HOLD, true, &[]),
            (&PAD_ATTACK_HOLD, false, &["Attack"]),
            (&PAD_ATTACK_HOLD, true, &[]),
        ];
        for (inputs, aim, after) in cases {
            let mut state = RunnerState::default();
            runner.step(&mut state, &aim_frame(inputs, aim, &engine));
            assert_eq!(
                running_names(&runner, &state),
                after,
                "{inputs:?} aim {aim}"
            );
        }
    }

    /// A stand, and an attack on the attack key whose transition clip leads to [`STRAFE`] from
    /// [`STEP_FROM_MS`] on the attack key's virtual input ([`attack_virtual_input`]); the attack
    /// lets the stand take over never, and the grid's other rules are `rules`.
    fn proposal_runner(rules: Vec<GridRule>) -> CageRunner {
        let attack_row = FragmentRow {
            transitions: vec![FragmentTransition {
                to: TransitionTo::Fragment(STRAFE.to_owned()),
                input: Some(ATTACK_VIRTUAL_INPUT.to_owned()),
                condition: None,
                start_ms: STEP_FROM_MS,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            ..row(ATTACK, ATTACK_MS, false)
        };
        let mut cage = one_list(
            vec![
                action(IDLE, IDLE, Condition::True),
                action(
                    "Attack",
                    ATTACK,
                    Condition::Input(InputTest::named(ATTACK_KEY)),
                ),
            ],
            &["Idle", "Attack"],
            vec![row(IDLE, 0, true), attack_row, row(STRAFE, 0, true)],
            [rule("Attack", "Idle", RuleTransition::Never)]
                .into_iter()
                .chain(rules)
                .collect(),
        );
        cage.virtual_inputs = vec![attack_virtual_input()];
        runner_of(cage)
    }

    /// The body layer's fragment of `plays`.
    fn body_fragment(plays: &[LayerPlay]) -> Option<&str> {
        plays
            .iter()
            .find(|play| play.layer == 0)
            .map(|play| play.fragment.as_str())
    }

    /// The client's proposal of an attack's next step a record before the server's walk reaches
    /// it is taken, with a keyboard and with a pad (an outside note, 2026-12-07: the server
    /// follows the client's proposal where the rules allow it); a proposal long before the
    /// step's clip, or in a throw aim that rules the step's input out, is not.
    #[test]
    fn a_proposed_step_near_its_clip_is_taken_and_one_the_rules_rule_out_is_not() {
        let runner = proposal_runner(Vec::new());
        let engine = NoEngine;
        for press in [ATTACK_PRESS_KEY, PAD_PRESS_KEY] {
            for aim in [false, true] {
                let mut state = RunnerState::default();
                runner.step(&mut state, &frame(&[ATTACK_KEY, press], &[], &engine));
                let early = runner.follow_proposal(
                    &mut state,
                    &aim_frame(&[], aim, &engine),
                    STRAFE_SEQUENCE,
                );
                assert_eq!(early, None, "{press}: long before the clip");
                while state.now_ms() + FRAME_MS < STEP_FROM_MS {
                    runner.step(&mut state, &aim_frame(&[], aim, &engine));
                }
                let near = runner.follow_proposal(
                    &mut state,
                    &aim_frame(&[], aim, &engine),
                    STRAFE_SEQUENCE,
                );
                let taken = near.as_deref().and_then(body_fragment);
                assert_eq!(taken, (!aim).then_some(STRAFE), "{press} aim {aim}");
            }
        }
    }

    /// A proposed new action starts where the grid lets it and its activation can hold, without
    /// its key in the record; a grid rule that never lets it, or a fragment that plays already,
    /// takes nothing.
    #[test]
    fn a_proposed_action_starts_only_where_the_grid_lets_it() {
        let engine = NoEngine;
        let stand = frame(&[], &[], &engine);
        let open = proposal_runner(Vec::new());
        let mut state = RunnerState::default();
        open.step(&mut state, &stand);
        assert_eq!(
            open.follow_proposal(&mut state, &stand, IDLE_SEQUENCE),
            None,
            "the stand plays already"
        );
        let taken = open.follow_proposal(&mut state, &stand, ATTACK_SEQUENCE);
        assert_eq!(taken.as_deref().and_then(body_fragment), Some(ATTACK));
        assert_eq!(running_names(&open, &state), ["Attack"]);
        let closed = proposal_runner(vec![rule("Idle", "Attack", RuleTransition::Never)]);
        let mut state = RunnerState::default();
        closed.step(&mut state, &stand);
        assert_eq!(
            closed.follow_proposal(&mut state, &stand, ATTACK_SEQUENCE),
            None
        );
        assert_eq!(running_names(&closed, &state), [IDLE]);
    }

    /// The charge start and the next light of [`light_chain_runner`].
    const CHARGE_START: &str = "Attack_Start_Charge_C2";
    const NEXT_LIGHT: &str = "Attack_Primary_Strike2";
    /// The fragments of [`light_chain_runner`]'s slayer: sequence `n` plays the `n`th.
    const LIGHT_CHAIN_FRAGMENTS: [&str; 4] = [IDLE, ATTACK, CHARGE_START, NEXT_LIGHT];
    /// The sequence of [`NEXT_LIGHT`] in [`LIGHT_CHAIN_FRAGMENTS`].
    const NEXT_LIGHT_SEQUENCE: u32 = 3;
    /// When the charge start's clip to the next light ends, ms (the sword's
    /// `Attack_Start_Charge_C2` to `Attack_Primary_C2`: from 0 to 333 ms).
    const CHARGE_TO_LIGHT_END_MS: u64 = 333;

    /// The sword's light chain (`playeractions_attack.actionlist`), cut down: a light on the
    /// attack key's virtual input ([`attack_virtual_input`]) whose clip from [`STEP_FROM_MS`] on
    /// that input leads to a charge start, whose clip from `charge_clip_from_ms` to
    /// [`CHARGE_TO_LIGHT_END_MS`] leads to the next light while the key is neither pressed nor
    /// held.
    fn light_chain_runner(charge_clip_from_ms: u64) -> CageRunner {
        let to_action = |name: &str, condition: Condition, start_ms, end_ms| FragmentTransition {
            to: TransitionTo::Action(name.to_owned()),
            input: None,
            condition: Some(condition),
            start_ms,
            end_ms,
            buffer_start_ms: None,
            locked_key: None,
        };
        let off = |input: &str| Condition::Not(Box::new(Condition::Input(InputTest::named(input))));
        let never = || Condition::Not(Box::new(Condition::True));
        let light_row = FragmentRow {
            transitions: vec![to_action(
                "Charge",
                Condition::Input(InputTest::named(ATTACK_VIRTUAL_INPUT)),
                STEP_FROM_MS,
                None,
            )],
            ..row(ATTACK, ATTACK_MS, false)
        };
        let charge_row = FragmentRow {
            transitions: vec![to_action(
                "Next",
                Condition::All(vec![off(ATTACK_PRESS_KEY), off(ATTACK_HOLD_INPUT)]),
                charge_clip_from_ms,
                Some(CHARGE_TO_LIGHT_END_MS),
            )],
            ..row(CHARGE_START, ATTACK_MS, false)
        };
        let mut cage = one_list(
            vec![
                action(IDLE, IDLE, Condition::True),
                action(
                    "Attack",
                    ATTACK,
                    Condition::Input(InputTest::named(ATTACK_VIRTUAL_INPUT)),
                ),
                action("Charge", CHARGE_START, never()),
                action("Next", NEXT_LIGHT, never()),
            ],
            &["Idle", "Attack", "Attack", "Attack"],
            vec![
                row(IDLE, 0, true),
                light_row,
                charge_row,
                row(NEXT_LIGHT, ATTACK_MS, false),
            ],
            vec![rule("Attack", "Idle", RuleTransition::Never)],
        );
        cage.virtual_inputs = vec![attack_virtual_input()];
        let states = FragmentStates {
            fragments: vec![
                body_state(IDLE, IDLE_STATE),
                body_state(ATTACK, ATTACK_STATE),
                body_state(CHARGE_START, ATTACK_STATE),
                body_state(NEXT_LIGHT, ATTACK_STATE),
            ],
        };
        CageRunner::new(
            Arc::new(cage),
            Arc::new(slayer_of(&LIGHT_CHAIN_FRAGMENTS)),
            Arc::new(states),
        )
    }

    /// The client's proposal of the next light, its press kept from before and the key let go,
    /// is taken in its own record through the charge start whose clip to the light is on from
    /// its start, with a keyboard and with a pad (retail newchar 2026-09-18: the server started
    /// the proposed light in the proposal's record, [`CageRunner::steps_on_at_start_to`]); with
    /// a clip that comes on later it is not.
    #[test]
    fn a_proposed_light_after_a_charge_start_is_taken_in_its_record_with_keyboard_and_controller() {
        /// A clip of the charge start that is not on at its start.
        const LATE_CLIP_FROM_MS: u64 = 100;
        let engine = NoEngine;
        let rest = frame(&[], &[], &engine);
        for press in [ATTACK_PRESS_KEY, PAD_PRESS_KEY] {
            for (from_ms, taken) in [(0, Some(NEXT_LIGHT)), (LATE_CLIP_FROM_MS, None)] {
                let runner = light_chain_runner(from_ms);
                let mut state = RunnerState::default();
                runner.step(
                    &mut state,
                    &frame(&[press, ATTACK_VIRTUAL_INPUT], &[], &engine),
                );
                while state.now_ms() + FRAME_MS < STEP_FROM_MS {
                    runner.step(&mut state, &rest);
                }
                let plays = runner.follow_proposal(&mut state, &rest, NEXT_LIGHT_SEQUENCE);
                assert_eq!(
                    plays.as_deref().and_then(body_fragment),
                    taken,
                    "{press}: clip from {from_ms} ms"
                );
                let running = if taken.is_some() { "Next" } else { "Attack" };
                assert_eq!(running_names(&runner, &state), [running], "{press}");
            }
        }
    }

    /// A proposed action whose start needs an engine test the server answers off is not taken:
    /// live 2026-12-08 record 4282, the client's idle started the `Cutscene` action
    /// (`HasTimelineFragment`), which never ended and held the body, so the weapon keys and the
    /// sheathe key did nothing after it.
    #[test]
    fn a_proposed_action_whose_engine_test_is_off_does_not_start() {
        const CUTSCENE: &str = "Cutscene";
        let cage = one_list(
            vec![
                action(IDLE, IDLE, Condition::True),
                action(
                    CUTSCENE,
                    STRAFE,
                    Condition::Other(EngineTest::named("HasTimelineFragment")),
                ),
            ],
            &["Idle", CUTSCENE],
            vec![row(IDLE, 0, true), row(STRAFE, 0, true)],
            Vec::new(),
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let stand = frame(&[], &[], &engine);
        let mut state = RunnerState::default();
        runner.step(&mut state, &stand);
        assert_eq!(
            runner.follow_proposal(&mut state, &stand, STRAFE_SEQUENCE),
            None
        );
        assert_eq!(running_names(&runner, &state), [IDLE]);
    }

    /// A proposed sequence is taken only when the server then plays it with its own tags: the
    /// client's greatsword stand while the server holds another weapon takes nothing and
    /// changes nothing (live 2026-12-08 record 4282: `Idle_2H_Melee_Greatsword` with the
    /// hatchet in the server's hand); with the greatsword's tag it is taken.
    #[test]
    fn a_proposed_sequence_of_another_weapon_is_not_taken() {
        const GREATSWORD: &str = "Greatsword";
        const STAND_KEY: &str = "stand_key";
        const PLAIN_IDLE: u32 = 0;
        const GREATSWORD_IDLE: u32 = 1;
        let slayer = PlayerSlayer::new(SlayerTable {
            fragments: vec![
                SlayerFragment {
                    name: IDLE.to_owned(),
                    entries: vec![Vec::new(), vec![GREATSWORD.to_owned()]],
                },
                SlayerFragment {
                    name: ATTACK.to_owned(),
                    entries: vec![Vec::new()],
                },
            ],
            sequences: vec![
                SlayerRecipe {
                    name: Some(IDLE.to_owned()),
                    ..SlayerRecipe::default()
                },
                SlayerRecipe {
                    name: Some(format!("{IDLE}_{GREATSWORD}")),
                    tags: vec![GREATSWORD.to_owned()],
                    ..SlayerRecipe::default()
                },
                SlayerRecipe {
                    name: Some(ATTACK.to_owned()),
                    ..SlayerRecipe::default()
                },
            ],
            ..SlayerTable::default()
        });
        let cage = one_list(
            vec![
                action(IDLE, IDLE, Condition::Input(InputTest::named(STAND_KEY))),
                action(
                    "Attack",
                    ATTACK,
                    Condition::Input(InputTest::named(ATTACK_KEY)),
                ),
            ],
            &["Idle", "Attack"],
            vec![row(IDLE, 0, true), row(ATTACK, ATTACK_MS, false)],
            Vec::new(),
        );
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states()));
        let engine = NoEngine;
        let with_tags = |tags: &[&str]| CageFrame {
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            ..frame(&[], &[], &engine)
        };
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        let before = state.clone();
        assert_eq!(
            runner.follow_proposal(&mut state, &with_tags(&[]), GREATSWORD_IDLE),
            None,
            "the server would play {PLAIN_IDLE}"
        );
        assert_eq!(state, before, "a refused proposal changes nothing");
        let taken = runner.follow_proposal(&mut state, &with_tags(&[GREATSWORD]), GREATSWORD_IDLE);
        let body = taken
            .as_deref()
            .and_then(|plays| plays.iter().find(|play| play.layer == 0))
            .and_then(|play| play.sequence);
        assert_eq!(body, Some(GREATSWORD_IDLE));
    }

    /// An attack whose start reads `attack_primary_virtual` starts again by the held key once
    /// it ended, as the fire staff's charge did live after its cast (2026-12-07 22:58 UTC), with
    /// a keyboard and with a pad; a key let go starts nothing.
    #[test]
    fn a_held_attack_key_starts_the_attack_again_after_it_ends_with_keyboard_and_controller() {
        const CHARGE: &str = "Attack_Start_Charge_UpperBody";
        const CHARGE_MS: u64 = 300;
        const HELD_MS: u64 = 1_000;
        let charge = ListAction {
            state_activities: clears_attack_inputs(),
            ..action(
                CHARGE,
                CHARGE,
                Condition::Input(InputTest::named(ATTACK_VIRTUAL_INPUT)),
            )
        };
        let cage = one_list(
            vec![charge],
            &["Attack"],
            vec![row(CHARGE, CHARGE_MS, false)],
            Vec::new(),
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        // The press record holds the virtual (input 203) as the client sends it.
        let press = [ATTACK_PRESS_KEY, ATTACK_VIRTUAL_INPUT];
        let starts_of = |held: &[&str]| {
            let mut state = RunnerState::default();
            let mut starts: Vec<u64> = Vec::new();
            let mut record: &[&str] = &press;
            while state.now_ms() < HELD_MS {
                runner.step(&mut state, &frame(record, &[], &engine));
                for running in &state.running {
                    if running.fragment == CHARGE && !starts.contains(&running.installed_us) {
                        starts.push(running.installed_us);
                    }
                }
                record = held;
            }
            starts.len()
        };
        let charges_held = usize::try_from(HELD_MS / CHARGE_MS).unwrap_or(usize::MAX);
        for (device, held) in [
            ("keyboard", KEYBOARD_ATTACK_HOLD.as_slice()),
            ("pad", PAD_ATTACK_HOLD.as_slice()),
        ] {
            let starts = starts_of(held);
            assert!(
                starts >= charges_held,
                "{device}: the held key starts the charge again ({starts} starts)"
            );
        }
        assert_eq!(starts_of(&[]), 1, "let go: only the press starts it");
    }

    #[test]
    fn a_draw_unsheathes_the_hand_and_sets_the_weapon_tags_of_the_slot() {
        let sheathed = engine_test(SHEATHED_TEST, &[(SLOT_ALIAS_ATTRIBUTE, SLOT)]);
        let case = |case: StateCase| StateActivity {
            condition: Condition::True,
            resets: false,
            cases: Vec::new(),
            default: Some(case),
        };
        let draw = ListAction {
            state_activities: vec![
                case(StateCase::Sheathe {
                    slot: SLOT.to_owned(),
                    sheathe: false,
                    on_enter: TagChange::Set,
                    on_exit: TagChange::Keep,
                }),
                case(StateCase::SourceTags {
                    source: "PaperdollSlot".to_owned(),
                    slot: ACTIVE_MAIN_HAND.to_owned(),
                    on_enter: TagChange::Set,
                    on_exit: TagChange::Keep,
                }),
            ],
            ..action(
                "Unsheathe",
                "",
                Condition::All(vec![
                    Condition::Input(InputTest::named(SHEATHE_KEY)),
                    sheathed,
                ]),
            )
        };
        let cage = one_list(vec![draw], &["Sheathe"], Vec::new(), Vec::new());
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = SlotEngine {
            tags: vec![WEAPON_TAG.to_owned()],
        };
        let mut state = RunnerState::standing();
        // The key's record: the server's gear still has the weapon away.
        let key_record = CageFrame {
            inputs: vec![SHEATHE_KEY.to_owned()],
            drawn: false,
            engine: &engine,
            ..frame(&[], &[], &NoEngine)
        };
        runner.step(&mut state, &key_record);
        assert_eq!(state.tags(), [STAND_TAG, WEAPON_TAG]);
        assert_eq!(
            state.sheathed,
            [MAIN_HAND_SLOTS[1], MAIN_HAND_SLOTS[2], OFF_HAND],
            "main-hand option 1 is drawn while options 2, 3 and off-hand stay sheathed"
        );
        assert_eq!(
            state.take_hand_change(),
            Some(MainHand {
                active_slot: 0,
                drawn: true
            }),
            "the server's gear takes the draw"
        );
        let drawn = CageFrame {
            drawn: true,
            engine: &engine,
            ..frame(&[], &[], &NoEngine)
        };
        runner.step(&mut state, &drawn);
        assert_eq!(
            state.sheathed,
            [MAIN_HAND_SLOTS[1], MAIN_HAND_SLOTS[2], OFF_HAND],
            "the gear that took the draw sets no slot again: the off hand is the lists'"
        );
        assert_eq!(state.take_hand_change(), None, "taken once");
    }

    #[test]
    fn a_main_hand_option_put_in_use_follows_the_gear_as_it_swaps_and_the_heart_gem_does_not() {
        const HEART_GEM_KEY: &str = "heart_gem";
        const HEART_GEM_OPTION: &str = "heart-gem-slot";
        let put_in_use = |name: &str, key: &str, option: &str, unset_on_exit: bool| ListAction {
            state_activities: vec![StateActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(StateCase::ActiveWeapon {
                    option: option.to_owned(),
                    unset_on_exit,
                }),
            }],
            ..action(name, "", Condition::Input(InputTest::named(key)))
        };
        let cage = one_list(
            vec![
                put_in_use(
                    "Unsheathe_MainHand_2",
                    SHEATHE_KEY,
                    "main-hand-option-2",
                    false,
                ),
                put_in_use("Rune", HEART_GEM_KEY, HEART_GEM_OPTION, true),
            ],
            &["Sheathe", "Rune"],
            Vec::new(),
            Vec::new(),
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let active_hand = |state: &RunnerState| {
            resolve_slot(
                ACTIVE_MAIN_HAND,
                state.active_slot,
                state.weapon_option.as_deref(),
            )
            .to_owned()
        };
        let record = |inputs: &[&str], active_slot: u8| CageFrame {
            active_slot,
            drawn: true,
            ..frame(inputs, &[], &engine)
        };
        let mut state = RunnerState::standing();
        runner.step(&mut state, &record(&[SHEATHE_KEY], 0));
        assert_eq!(
            active_hand(&state),
            MAIN_HAND_SLOTS[1],
            "the key puts option 2 in use"
        );
        runner.step(&mut state, &record(&[], 1));
        runner.step(&mut state, &record(&[], 0));
        assert_eq!(
            active_hand(&state),
            MAIN_HAND_SLOTS[0],
            "the gear swapped back to option 1: its item is the active one"
        );
        runner.step(&mut state, &record(&[HEART_GEM_KEY], 0));
        assert_eq!(
            active_hand(&state),
            HEART_GEM_OPTION,
            "the rune is in use apart from the slots"
        );
    }

    #[test]
    fn the_weapon_tags_of_a_draw_leave_as_the_gear_draws_another_weapon() {
        const OTHER_WEAPON_TAG: &str = "Spear";
        let draw = ListAction {
            state_activities: vec![StateActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(StateCase::SourceTags {
                    source: PAPERDOLL_SOURCE.to_owned(),
                    slot: ACTIVE_MAIN_HAND.to_owned(),
                    on_enter: TagChange::Set,
                    on_exit: TagChange::Keep,
                }),
            }],
            ..action(
                "Unsheathe",
                "",
                Condition::Input(InputTest::named(SHEATHE_KEY)),
            )
        };
        let cage = one_list(vec![draw], &["Sheathe"], Vec::new(), Vec::new());
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = SlotEngine {
            tags: vec![WEAPON_TAG.to_owned()],
        };
        let holding = |tags: &[&str], inputs: Vec<String>, drawn: bool| CageFrame {
            inputs,
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            drawn,
            engine: &engine,
            ..frame(&[], &[], &NoEngine)
        };
        let mut state = RunnerState::standing();
        runner.step(
            &mut state,
            &holding(&[WEAPON_TAG], vec![SHEATHE_KEY.to_owned()], true),
        );
        assert_eq!(
            state.tags(),
            [STAND_TAG, WEAPON_TAG],
            "the draw sets the slot's tags"
        );
        runner.step(&mut state, &holding(&[], Vec::new(), false));
        assert_eq!(
            state.tags(),
            [STAND_TAG, WEAPON_TAG],
            "no weapon drawn: the tags stay, as the client's bag shows"
        );
        runner.step(&mut state, &holding(&[OTHER_WEAPON_TAG], Vec::new(), true));
        assert_eq!(
            state.tags(),
            [STAND_TAG],
            "the gear drew another weapon with no draw of the lists: the old weapon's tag leaves"
        );
    }

    /// The four retail results of the lists' sheathe rule with the weapon drawn: a lore read
    /// and a talk (`CommittedInteraction`) leave it put away, the inventory and a change to
    /// prone draw it again ([`CageRunner::activities_of`]). The start's `AutoUnsheathe` needs
    /// the weapon not sheathed, as its `Sheathe` does; prone's also holds for a drawn weapon that
    /// is not unarmed; the inventory sets it again on exit.
    #[test]
    fn a_start_s_sheathe_comes_before_its_tag_conditions_as_the_retail_draws_show() {
        const AUTO_UNSHEATHE: &str = "AutoUnsheathe";
        const KEEP_SHEATHED: &str = "KeepWeaponSheathed";
        const UNARMED: &str = "Unarmed";
        const READ_KEY: &str = "read";
        const PRONE_KEY: &str = "prone";
        const INVENTORY_KEY: &str = "inventory";
        let sheathed = || engine_test(SHEATHED_TEST, &[(SLOT_ALIAS_ATTRIBUTE, SLOT)]);
        let drawn = || Condition::Not(Box::new(sheathed()));
        let sheathe = StateActivity {
            condition: drawn(),
            resets: false,
            cases: Vec::new(),
            default: Some(StateCase::Sheathe {
                slot: SLOT.to_owned(),
                sheathe: true,
                on_enter: TagChange::Set,
                on_exit: TagChange::Keep,
            }),
        };
        let keep = |tag: &str, on_enter: TagChange, on_exit: TagChange| TagCase {
            tag: tag.to_owned(),
            on_enter,
            on_exit,
            delay_ms: 0,
        };
        let tag_when = |condition: Condition, case: TagCase| TagActivity {
            condition,
            resets: false,
            cases: Vec::new(),
            default: Some(case),
        };
        let start_rule = || {
            vec![
                tag_when(
                    sheathed(),
                    keep(KEEP_SHEATHED, TagChange::Set, TagChange::Keep),
                ),
                tag_when(
                    drawn(),
                    keep(AUTO_UNSHEATHE, TagChange::Set, TagChange::Keep),
                ),
            ]
        };
        let read = ListAction {
            tag_activities: start_rule(),
            state_activities: vec![sheathe.clone()],
            ..action("Read", "", Condition::Input(InputTest::named(READ_KEY)))
        };
        let inventory = ListAction {
            tag_activities: [
                start_rule(),
                vec![tag_when(
                    Condition::True,
                    keep(AUTO_UNSHEATHE, TagChange::Keep, TagChange::Set),
                )],
            ]
            .concat(),
            state_activities: vec![sheathe.clone()],
            deactivation: Some(Condition::Not(Box::new(Condition::Input(
                InputTest::named(INVENTORY_KEY),
            )))),
            ..action(
                "Inventory",
                "",
                Condition::Input(InputTest::named(INVENTORY_KEY)),
            )
        };
        let prone = ListAction {
            tag_activities: vec![tag_when(
                Condition::Any(vec![
                    drawn(),
                    Condition::Not(Box::new(Condition::Tag(UNARMED.to_owned()))),
                ]),
                keep(AUTO_UNSHEATHE, TagChange::Set, TagChange::Keep),
            )],
            state_activities: vec![sheathe],
            ..action("Prone", "", Condition::Input(InputTest::named(PRONE_KEY)))
        };
        let cage = one_list(
            vec![read, inventory, prone],
            &["Read", "Inventory", "Prone"],
            Vec::new(),
            Vec::new(),
        );
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let pressed = |key: &str| CageFrame {
            drawn: true,
            ..frame(&[key], &[], &engine)
        };
        let has = |state: &RunnerState, tag: &str| state.tags().iter().any(|own| own == tag);
        for key in [READ_KEY, INVENTORY_KEY] {
            let mut state = RunnerState::standing();
            runner.step(&mut state, &pressed(key));
            assert!(
                !has(&state, AUTO_UNSHEATHE),
                "{key}: the start's sheathe comes first, no draw is asked"
            );
            assert!(
                has(&state, KEEP_SHEATHED),
                "{key}: the weapon stays put away"
            );
        }
        let mut state = RunnerState::standing();
        runner.step(&mut state, &pressed(PRONE_KEY));
        assert!(
            has(&state, AUTO_UNSHEATHE),
            "prone: a drawn weapon that is not unarmed is drawn again"
        );
        let mut state = RunnerState::standing();
        runner.step(&mut state, &pressed(INVENTORY_KEY));
        runner.step(
            &mut state,
            &CageFrame {
                drawn: false,
                ..frame(&[], &[], &engine)
            },
        );
        assert!(
            has(&state, AUTO_UNSHEATHE),
            "the inventory asks for the draw as it ends"
        );
    }

    #[test]
    fn a_sheathe_step_goes_to_the_gear_and_the_gear_s_own_changes_set_the_slots() {
        const INTERACT_KEY: &str = "interact";
        let interact = ListAction {
            state_activities: vec![StateActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(StateCase::Sheathe {
                    slot: SLOT.to_owned(),
                    sheathe: true,
                    on_enter: TagChange::Set,
                    on_exit: TagChange::Keep,
                }),
            }],
            ..action(
                "Interact",
                "",
                Condition::Input(InputTest::named(INTERACT_KEY)),
            )
        };
        let cage = one_list(vec![interact], &["Interact"], Vec::new(), Vec::new());
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let record = |inputs: &[&str], drawn: bool| CageFrame {
            drawn,
            ..frame(inputs, &[], &engine)
        };
        let sheathed_hand = Some(MainHand {
            active_slot: 0,
            drawn: false,
        });
        let mut refused = RunnerState::standing();
        runner.step(&mut refused, &record(&[INTERACT_KEY], true));
        assert_eq!(refused.take_hand_change(), sheathed_hand);
        runner.step(&mut refused, &record(&[], true));
        assert_eq!(
            refused.sheathed,
            [MAIN_HAND_SLOTS[1], MAIN_HAND_SLOTS[2]],
            "a gear that kept the weapon drawn gives the slots its hand again"
        );
        let mut state = RunnerState::standing();
        runner.step(&mut state, &record(&[INTERACT_KEY], true));
        assert_eq!(
            state.sheathed,
            [MAIN_HAND_SLOTS[1], MAIN_HAND_SLOTS[2], MAIN_HAND_SLOTS[0]],
            "the interaction sheathes the active main-hand slot"
        );
        assert_eq!(state.take_hand_change(), sheathed_hand);
        runner.step(&mut state, &record(&[], false));
        assert_eq!(
            state.sheathed,
            [MAIN_HAND_SLOTS[1], MAIN_HAND_SLOTS[2], MAIN_HAND_SLOTS[0]],
            "the gear that took the sheathe sets no slot again"
        );
        runner.step(&mut state, &record(&[], true));
        assert_eq!(
            state.sheathed,
            [MAIN_HAND_SLOTS[1], MAIN_HAND_SLOTS[2]],
            "a draw of the gear draws the active slot"
        );
        runner.step(&mut state, &record(&[], false));
        assert_eq!(
            state.sheathed,
            [
                MAIN_HAND_SLOTS[0],
                MAIN_HAND_SLOTS[1],
                MAIN_HAND_SLOTS[2],
                OFF_HAND
            ],
            "a sheathe of the gear"
        );
        runner.step(&mut state, &record(&[], true));
        assert_eq!(
            state.sheathed,
            [MAIN_HAND_SLOTS[1], MAIN_HAND_SLOTS[2]],
            "a draw of the gear draws the active slot"
        );
    }

    #[test]
    fn a_fragment_case_that_holds_plays_in_place_of_the_own_fragment() {
        let whirl = ListAction {
            fragment_cases: vec![FragmentCase {
                condition: Condition::Input(InputTest::named(UPGRADE_KEY)),
                fragment: UPGRADE.to_owned(),
            }],
            ..action(
                "Whirl",
                ATTACK,
                Condition::Input(InputTest::named(ATTACK_KEY)),
            )
        };
        let cage = one_list(
            vec![whirl],
            &["Attack"],
            vec![
                row(ATTACK, ATTACK_MS, false),
                row(UPGRADE, ATTACK_MS, false),
            ],
            Vec::new(),
        );
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let mut plain = RunnerState::default();
        runner.step(&mut plain, &frame(&[ATTACK_KEY], &[], &engine));
        assert_eq!(plain.running[0].fragment, ATTACK);
        let mut upgraded = RunnerState::default();
        runner.step(
            &mut upgraded,
            &frame(&[ATTACK_KEY, UPGRADE_KEY], &[], &engine),
        );
        assert_eq!(upgraded.running[0].fragment, UPGRADE);
    }

    #[test]
    fn a_fragment_case_reads_the_markers_of_the_own_fragment_as_it_starts() {
        // `Dodge` of `playeractions_dodge.actionlist`, trimmed: the light load's roll needs
        // `ApplyAlignRotation`, a marker of the own roll from 0 to 67 ms.
        const ALIGN: &str = "ApplyAlignRotation";
        const ALIGN_END_MS: u64 = 67;
        const LIGHT_ROLL: &str = "Dodge_Roll_Fast";
        const LIGHT_ROLL_MS: u64 = 967;
        let dodge = ListAction {
            fragment_cases: vec![FragmentCase {
                condition: Condition::Marker(ALIGN.to_owned()),
                fragment: LIGHT_ROLL.to_owned(),
            }],
            ..action(
                "Dodge",
                ATTACK,
                Condition::Input(InputTest::named(ATTACK_KEY)),
            )
        };
        let own = FragmentRow {
            markers: vec![FragmentMarker {
                name: ALIGN.to_owned(),
                start_ms: 0,
                end_ms: Some(ALIGN_END_MS),
            }],
            ..row(ATTACK, ATTACK_MS, false)
        };
        let cage = one_list(
            vec![dodge],
            &["Dodge"],
            vec![own, row(LIGHT_ROLL, LIGHT_ROLL_MS, false)],
            Vec::new(),
        );
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &NoEngine));
        assert_eq!(state.running[0].fragment, LIGHT_ROLL);
        assert_eq!(state.running[0].state_fragment, LIGHT_ROLL);
    }

    #[test]
    fn a_player_setting_reads_its_bit_and_the_gamepad_name_with_the_gamepad_flag() {
        let setting = engine_test(
            PLAYER_SETTING_TEST,
            &[
                (SETTING_NAME_ATTRIBUTE, SETTING),
                (GAMEPAD_SETTING_ATTRIBUTE, GAMEPAD_STRAFE_SETTING),
            ],
        );
        let cage = one_list(
            vec![action(HELPER, "", setting)],
            &[HELPER],
            Vec::new(),
            Vec::new(),
        );
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let starts = |settings: u32, record_flags: u64| {
            let mut state = RunnerState::default();
            let frame = CageFrame {
                settings,
                record_flags,
                ..frame(&[], &[], &engine)
            };
            runner.step(&mut state, &frame);
            !state.running.is_empty()
        };
        let keyboard_bit = 1 << 1;
        let gamepad_bit = 1 << 2;
        let gamepad_flag = 1 << GAMEPAD_FLAG_BIT;
        assert!(starts(keyboard_bit, 0));
        assert!(!starts(gamepad_bit, 0), "a keyboard reads the main name");
        assert!(starts(gamepad_bit, gamepad_flag));
        assert!(
            !starts(keyboard_bit, gamepad_flag),
            "a game pad reads its own name"
        );
    }

    #[test]
    fn the_target_lock_needs_the_camera_lock_and_the_target_bit_without_the_component_bit() {
        let cage = one_list(
            vec![action(HELPER, "", Condition::TargetLock)],
            &[HELPER],
            Vec::new(),
            Vec::new(),
        );
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let starts = |record_flags: u64| {
            let mut state = RunnerState::default();
            let frame = CageFrame {
                record_flags,
                ..frame(&[], &[], &engine)
            };
            runner.step(&mut state, &frame);
            !state.running.is_empty()
        };
        let camera = 1 << CAMERA_LOCK_FLAG_BIT;
        let target = 1 << LOCK_TARGET_FLAG_BIT;
        let component = 1 << LOCK_COMPONENT_FLAG_BIT;
        assert!(starts(camera | target));
        assert!(!starts(0));
        assert!(!starts(camera), "a camera lock with no target");
        assert!(!starts(target), "a target bit with no camera lock");
        assert!(
            !starts(camera | target | component),
            "the component bit takes the lock away"
        );
    }

    #[test]
    fn an_action_on_no_scope_takes_no_part_in_the_grid_and_a_tag_waits_its_delay() {
        let helper = ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(TagCase {
                    delay_ms: DELAY_MS,
                    ..set(WALK)
                }),
            }],
            ..action(HELPER, "", Condition::True)
        };
        let idle = action(IDLE, IDLE, Condition::Input(InputTest::named(GO_KEY)));
        let cage = one_list(
            vec![helper, idle],
            &[HELPER, IDLE],
            vec![row(IDLE, 0, true)],
            vec![rule(HELPER, IDLE, RuleTransition::Never)],
        );
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[], &[], &engine));
        assert!(state.tags().is_empty(), "the tag waits its delay");
        runner.step(&mut state, &frame(&[GO_KEY], &[], &engine));
        assert_eq!(
            running_names(&runner, &state),
            [HELPER, IDLE],
            "the helper holds no scope: its `Never` cell does not block"
        );
        while state.tags().is_empty() {
            runner.step(&mut state, &frame(&[], &[], &engine));
        }
        // The helper came on in the first record, at clock 0: its tag comes on in the first
        // record whose end is its delay or more after that record's start.
        assert!(
            (u64::from(DELAY_MS)..u64::from(DELAY_MS) + FRAME_MS).contains(&state.now_ms()),
            "{}",
            state.now_ms()
        );
    }

    #[test]
    fn an_entry_that_lost_its_scope_starts_in_the_next_pass_over_the_winner() {
        // A move key's first record: the client plays `Sprint_Start` in that record, over the
        // `Nav_Start` that took the body first (live try 2026-12-03, record 869).
        const NAV_START: &str = "Nav_Start";
        const SPRINT_START: &str = "Sprint_Start";
        let nav_start = ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(TagCase {
                    on_exit: TagChange::Keep,
                    ..set(WALK)
                }),
            }],
            ..action(
                NAV_START,
                STRAFE,
                Condition::Input(InputTest::named(FORWARD)),
            )
        };
        let sprint_start = action(
            SPRINT_START,
            ATTACK,
            Condition::Input(InputTest::named(FORWARD)),
        );
        let cage = one_list(
            vec![nav_start, sprint_start],
            &[NAV_START, SPRINT_START],
            vec![row(STRAFE, 0, true), row(ATTACK, ATTACK_MS, false)],
            Vec::new(),
        );
        let (slayer, states) = (slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[FORWARD], &[], &engine));
        assert_eq!(
            running_names(&runner, &state),
            [SPRINT_START],
            "the second pass starts the sprint over the move start"
        );
        assert_eq!(
            state.tags(),
            [WALK],
            "the move start's tags came on before it lost the body"
        );
    }

    fn first_layer(plays: &[LayerPlay]) -> Option<(u8, Option<u32>)> {
        plays
            .iter()
            .find(|play| play.layer == 0)
            .map(|play| (play.state, play.sequence))
    }

    #[test]
    fn a_still_body_stands_and_a_move_key_takes_its_scope() {
        let (cage, slayer, states) = (cage(), slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let mut state = RunnerState::default();
        let engine = NoEngine;
        let still = runner.step(&mut state, &frame(&[], &[], &engine));
        assert_eq!(first_layer(&still), Some((IDLE_STATE, Some(0))));
        assert!(
            still.contains(&LayerPlay {
                layer: UPPER_LAYER,
                state: UPPER_REST_STATE,
                sequence: None,
                fragment: String::new(),
                started_ms: FRAME_MS,
            }),
            "the upper layer rests"
        );
        let moving = runner.step(&mut state, &frame(&[FORWARD], &[], &engine));
        assert_eq!(first_layer(&moving), Some((MOVE_STATE, Some(1))));
        assert_eq!(
            state.running.len(),
            1,
            "the stand gave its only scope away and ended"
        );
    }

    #[test]
    fn a_tag_puts_out_the_other_tags_of_its_group() {
        let (cage, slayer, states) = (cage(), slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let mut state = RunnerState::standing();
        assert_eq!(state.tags(), [STAND_TAG]);
        runner.step(&mut state, &frame(&[CROUCH_KEY], &[], &engine));
        assert_eq!(state.tags(), [CROUCH], "the posture group holds one tag");
    }

    #[test]
    fn an_attack_holds_the_body_until_its_fragment_ends_and_only_with_its_weapon() {
        let (cage, slayer, states) = (cage(), slayer(), states());
        let runner = CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states));
        let engine = NoEngine;
        let mut bare = RunnerState::default();
        let no_weapon = runner.step(&mut bare, &frame(&[ATTACK_KEY], &[], &engine));
        assert_eq!(
            first_layer(&no_weapon),
            Some((IDLE_STATE, Some(0))),
            "the list is off"
        );
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[], &[FLAIL], &engine));
        let attack = runner.step(&mut state, &frame(&[ATTACK_KEY], &[FLAIL], &engine));
        assert_eq!(first_layer(&attack), Some((ATTACK_STATE, Some(2))));
        // The fragment plays out in the record after the one whose time reaches its length
        // ([`FragmentRow::played_out`]): record `ATTACK_MS.div_ceil(FRAME_MS)` after the start
        // record. The records between the two hold the body.
        let records = usize::try_from(ATTACK_MS.div_ceil(FRAME_MS) - 1).expect("records");
        for _ in 0..records {
            let held = runner.step(&mut state, &frame(&[FORWARD], &[FLAIL], &engine));
            assert_eq!(
                first_layer(&held).map(|(state, _)| state),
                Some(ATTACK_STATE),
                "the attack's cell lets no move start"
            );
        }
        let after = runner.step(&mut state, &frame(&[], &[FLAIL], &engine));
        assert_eq!(
            first_layer(&after),
            Some((IDLE_STATE, Some(0))),
            "its fragment ended"
        );
    }

    const SLOT_ONE_KEY: &str = "Use_MainHandSlot_1";
    const SLOT_TWO_KEY: &str = "Use_MainHandSlot_2";
    const BACK_TICKS: u32 = 2;
    const NEVER_MARKER: &str = "Never";
    const REACTION: &str = "Reaction";
    const REACTION_BASE: &str = "Reaction_Base";
    const REACTION_BLOCKED: &str = "r_R2_F";
    const REACTION_ANY: &str = "r_R0";
    const BLOCKED_POWER_LEVEL: u32 = 2;
    const OTHER_POWER_LEVEL: u32 = 1;
    const DAMAGED_TEST: &str = "IfDamaged";
    const REQUIRE_BLOCKED: &str = "RequireDamageWasBlocked";
    const TABLE_FILE: &str =
        "sharedassets/springboardentitites/playerdata/cage/playerreactiontableharness.actionlist";
    const TABLE_PATH: &str = "Slayer/Player/PlayerReactionTableHarness.sbs";

    fn runner_of(cage: PlayerCage) -> CageRunner {
        CageRunner::new(Arc::new(cage), Arc::new(slayer()), Arc::new(states()))
    }

    /// Reads the record of `inputs`; whether `test` holds in it.
    fn input_test_after(
        runner: &CageRunner,
        state: &mut RunnerState,
        inputs: &[&str],
        test: &InputTest,
    ) -> bool {
        let engine = NoEngine;
        let record = frame(inputs, &[], &engine);
        runner.step(state, &record);
        RunnerWorld::of(runner, state, &record).input_test(test)
    }

    #[test]
    fn an_input_test_reads_its_back_ticks_and_a_newer_cancel_key_puts_it_out() {
        let cage = one_list(
            vec![action(IDLE, IDLE, Condition::True)],
            &["Idle"],
            vec![row(IDLE, 0, true)],
            Vec::new(),
        );
        let runner = runner_of(cage);
        let test = InputTest {
            back_ticks: BACK_TICKS,
            cancel: Some(SLOT_ONE_KEY.to_owned()),
            ..InputTest::named(SLOT_TWO_KEY)
        };
        let mut state = RunnerState::default();
        let mut reads = |inputs: &[&str]| input_test_after(&runner, &mut state, inputs, &test);
        assert!(reads(&[SLOT_TWO_KEY]), "the key is on in this record");
        assert!(reads(&[]), "one record back");
        assert!(reads(&[]), "two records back");
        assert!(!reads(&[]), "three records back is past its back ticks");
        assert!(
            reads(&[SLOT_ONE_KEY, SLOT_TWO_KEY]),
            "a cancel key of the same record is no newer"
        );
        assert!(!reads(&[SLOT_ONE_KEY]), "a newer cancel key puts it out");
        assert!(
            reads(&[SLOT_TWO_KEY]),
            "the key again is newer than the cancel"
        );
    }

    #[test]
    fn an_action_reads_installed_pending_exiting_and_no_status_each_with_its_time() {
        let attack = action(
            ATTACK,
            ATTACK,
            Condition::Input(InputTest::named(ATTACK_KEY)),
        );
        let wait_rule = GridRule {
            condition: Some(Condition::Marker(NEVER_MARKER.to_owned())),
            buffer: Some(Condition::True),
            ..rule("Attack", "Idle", RuleTransition::OnCondition)
        };
        let cage = one_list(
            vec![action(IDLE, IDLE, Condition::True), attack],
            &["Idle", "Attack"],
            vec![row(IDLE, 0, true), row(ATTACK, ATTACK_MS, false)],
            vec![wait_rule],
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let mut state = RunnerState::default();
        let at_least = |ms| {
            Some(TimeTest {
                compare: ValueCompare::AtLeast,
                ms,
            })
        };
        let frame_ms = i32::try_from(FRAME_MS).expect("frame");
        let status = |state: &RunnerState, inputs: &[&str], name, phase, time| {
            let record = frame(inputs, &[], &engine);
            RunnerWorld::of(&runner, state, &record).action_status(name, phase, time)
        };
        runner.step(&mut state, &frame(&[], &[], &engine));
        assert!(status(&state, &[], IDLE, ActionPhase::Installed, None));
        assert!(
            status(&state, &[], ATTACK, ActionPhase::None, at_least(frame_ms)),
            "an action that never ran is in no status since the runner started"
        );
        runner.step(&mut state, &frame(&[ATTACK_KEY], &[], &engine));
        assert!(status(&state, &[], ATTACK, ActionPhase::Installed, None));
        assert!(
            status(&state, &[], IDLE, ActionPhase::Exiting, None),
            "the attack stopped it in this record"
        );
        runner.step(&mut state, &frame(&[], &[], &engine));
        assert!(
            status(&state, &[], IDLE, ActionPhase::Pending, None),
            "its grid cell keeps its wish"
        );
        assert!(!status(
            &state,
            &[],
            IDLE,
            ActionPhase::Pending,
            at_least(frame_ms)
        ));
        assert!(!status(&state, &[], IDLE, ActionPhase::None, None));
        assert!(status(
            &state,
            &[],
            ATTACK,
            ActionPhase::Installed,
            at_least(frame_ms)
        ));
        assert!(!status(
            &state,
            &[],
            ATTACK,
            ActionPhase::Installed,
            at_least(2 * frame_ms)
        ));
        runner.step(&mut state, &frame(&[], &[], &engine));
        assert!(
            status(&state, &[], IDLE, ActionPhase::Pending, at_least(frame_ms)),
            "it waits since the record before"
        );
        let records = usize::try_from(ATTACK_MS / FRAME_MS + 1).expect("records");
        let mut ended = false;
        for _ in 0..records {
            runner.step(&mut state, &frame(&[], &[], &engine));
            if status(&state, &[], ATTACK, ActionPhase::Exiting, None) {
                ended = true;
                break;
            }
        }
        assert!(ended, "the attack's fragment ended");
        assert!(
            status(&state, &[], IDLE, ActionPhase::Installed, None),
            "its wish starts it"
        );
        runner.step(&mut state, &frame(&[], &[], &engine));
        assert!(status(
            &state,
            &[],
            ATTACK,
            ActionPhase::None,
            at_least(frame_ms)
        ));
        assert!(!status(
            &state,
            &[],
            ATTACK,
            ActionPhase::None,
            at_least(2 * frame_ms)
        ));
        assert!(
            !status(&state, &[], ATTACK, ActionPhase::Finished, None),
            "the runner keeps no finished action"
        );
    }

    #[test]
    fn a_slot_test_asks_for_the_active_slot_and_for_an_item() {
        let cage = one_list(
            vec![action(IDLE, IDLE, Condition::True)],
            &["Idle"],
            vec![row(IDLE, 0, true)],
            Vec::new(),
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let active = SlotTest {
            slot: MAIN_HAND_SLOTS[1].to_owned(),
            valid: false,
            active: true,
        };
        let held = SlotTest {
            active: false,
            valid: true,
            ..active.clone()
        };
        let mut state = RunnerState::default();
        let first = frame(&[], &[], &engine);
        runner.step(&mut state, &first);
        assert!(!RunnerWorld::of(&runner, &state, &first).item_in_slot(&active));
        let second = CageFrame {
            active_slot: 1,
            ..frame(&[], &[], &engine)
        };
        runner.step(&mut state, &second);
        assert!(RunnerWorld::of(&runner, &state, &second).item_in_slot(&active));
        assert!(
            !RunnerWorld::of(&runner, &state, &second).item_in_slot(&held),
            "the engine holds no item in it"
        );
    }

    #[test]
    fn a_hit_picks_its_reaction_row_and_the_action_clears_it() {
        let damaged = || engine_test(DAMAGED_TEST, &[]);
        let state_activity = |case| StateActivity {
            condition: Condition::True,
            resets: false,
            cases: Vec::new(),
            default: Some(case),
        };
        let reaction = ListAction {
            state_activities: vec![
                state_activity(StateCase::ReactionFragment {
                    table: TABLE_PATH.to_owned(),
                }),
                state_activity(StateCase::ClearDamaged),
            ],
            ..action(REACTION, REACTION_BASE, damaged())
        };
        let mut cage = one_list(
            vec![reaction],
            &["Reaction"],
            vec![
                row(REACTION_BASE, ATTACK_MS, false),
                row(REACTION_BLOCKED, ATTACK_MS, false),
                row(REACTION_ANY, ATTACK_MS, false),
            ],
            Vec::new(),
        );
        cage.reaction_table = TABLE_FILE.to_owned();
        cage.reactions = vec![
            ReactionRow {
                power_level: Some(BLOCKED_POWER_LEVEL),
                fragment: REACTION_BLOCKED.to_owned(),
                condition: engine_test(DAMAGED_TEST, &[(REQUIRE_BLOCKED, "true")]),
            },
            ReactionRow {
                power_level: None,
                fragment: REACTION_ANY.to_owned(),
                condition: Condition::True,
            },
        ];
        let runner = runner_of(cage);
        let engine = NoEngine;
        let record = frame(&[], &[], &engine);
        let mut state = RunnerState::default();
        runner.step(&mut state, &record);
        assert!(state.running.is_empty(), "no hit, no reaction");
        state.hit(Damage {
            power_level: BLOCKED_POWER_LEVEL,
            blocked: true,
            ..Damage::default()
        });
        runner.step(&mut state, &record);
        assert_eq!(
            state
                .running
                .iter()
                .map(|running| running.fragment.as_str())
                .collect::<Vec<_>>(),
            [REACTION_BLOCKED],
            "the blocked hit's row"
        );
        assert_eq!(state.damage(), None, "the action cleared the hit");
        let mut other = RunnerState::default();
        other.hit(Damage {
            power_level: OTHER_POWER_LEVEL,
            ..Damage::default()
        });
        runner.step(&mut other, &record);
        assert_eq!(
            other
                .running
                .iter()
                .map(|running| running.fragment.as_str())
                .collect::<Vec<_>>(),
            [REACTION_ANY],
            "a row of every power level"
        );
    }

    /// A hit reaction's fragment with no `CanTransition` marker ends at its hit's stun when that
    /// comes before its own end ([`FragmentEnd::Stunned`]; retail: the great sword's `2960`,
    /// `r_R2_F` of 800 ms, of a `HitStun` 18 hit ended 17 records after its start record); a
    /// fragment with the marker holds to its own end, and so does a hit with no stun.
    #[test]
    fn a_hit_reaction_ends_at_its_stun_unless_it_holds_to_its_marker() {
        const LENGTH_MS: u64 = 800;
        const STUN_MS: u64 = 600;
        const MARKER_MS: u64 = 633;
        let state_activity = |case| StateActivity {
            condition: Condition::True,
            resets: false,
            cases: Vec::new(),
            default: Some(case),
        };
        // The records the reaction plays, its start record included.
        let played = |markers: Vec<FragmentMarker>, stun_ms: u64| {
            let reaction = ListAction {
                deactivation: Some(Condition::FragmentDone {
                    fragment: None,
                    exit_offset_ms: 0,
                }),
                state_activities: vec![
                    state_activity(StateCase::ReactionFragment {
                        table: TABLE_PATH.to_owned(),
                    }),
                    state_activity(StateCase::ClearDamaged),
                ],
                ..action(REACTION, REACTION_BASE, engine_test(DAMAGED_TEST, &[]))
            };
            let mut cage = one_list(
                vec![reaction],
                &["Reaction"],
                vec![
                    row(REACTION_BASE, LENGTH_MS, false),
                    FragmentRow {
                        markers,
                        ..row(REACTION_ANY, LENGTH_MS, false)
                    },
                ],
                Vec::new(),
            );
            cage.reaction_table = TABLE_FILE.to_owned();
            cage.reactions = vec![ReactionRow {
                power_level: None,
                fragment: REACTION_ANY.to_owned(),
                condition: Condition::True,
            }];
            let runner = runner_of(cage);
            let engine = NoEngine;
            let record = frame(&[], &[], &engine);
            let mut state = RunnerState::default();
            state.hit(Damage {
                power_level: OTHER_POWER_LEVEL,
                stun_ms,
                ..Damage::default()
            });
            (0..)
                .take_while(|_| {
                    runner.step(&mut state, &record);
                    state
                        .running
                        .iter()
                        .any(|running| running.fragment == REACTION_ANY)
                })
                .count()
        };
        let can_transition = || {
            vec![FragmentMarker {
                name: CAN_TRANSITION_MARKER.to_owned(),
                start_ms: MARKER_MS,
                end_ms: None,
            }]
        };
        let records_to = |ms: u64| usize::try_from(ms.div_ceil(FRAME_MS)).expect("records");
        let to_end = played(Vec::new(), 0);
        assert_eq!(
            played(Vec::new(), STUN_MS),
            to_end - (records_to(LENGTH_MS) - records_to(STUN_MS)),
            "it ends at the stun"
        );
        assert_eq!(
            played(can_transition(), STUN_MS),
            to_end,
            "it holds to its end with a CanTransition marker"
        );
        assert_eq!(
            played(Vec::new(), LENGTH_MS + STUN_MS),
            to_end,
            "a stun past its end ends it at its end"
        );
    }

    /// `Sheathe_MainHand_1_UB` (`playeractions_sheathe.actionlist`) unsets the paper doll tags
    /// of the drawn weapon while the server's gear still holds it drawn (until the
    /// `sheathe_weapon` marker): they stay out of the tag state until an action sets them again
    /// or the frame's tags change ([`FrameTagsOut`]).
    #[test]
    fn a_frame_tag_the_lists_unset_stays_out_until_set_again_or_the_frame_changes() {
        const STANCE: &str = "1H_Melee";
        const SWORD: &str = "Sword";
        const OTHER: &str = "Bow";
        let drawn = vec![STANCE.to_owned(), SWORD.to_owned()];
        let mut out = FrameTagsOut::default();
        out.change(&drawn, SWORD, TagChange::Unset);
        out.change(&drawn, OTHER, TagChange::Unset);
        assert!(
            out.holds(&drawn, &SWORD.to_lowercase()),
            "out while the frame is the same"
        );
        assert!(!out.holds(&drawn, STANCE), "only the tag the action unset");
        assert!(!out.holds(&drawn, OTHER), "only the frame's own tags");
        out.change(&drawn, SWORD, TagChange::Set);
        assert!(!out.holds(&drawn, SWORD), "a set brings it back");
        out.change(&drawn, SWORD, TagChange::Unset);
        out.follow(&[]);
        out.follow(&drawn);
        assert!(
            !out.holds(&drawn, SWORD),
            "a change of the frame's tags brings it back"
        );
    }

    /// Client program (findings 6.15): the end of each Mannequin update takes the hit, whether
    /// an action read it or not, and no player action clears it (`ClearDamaged`) itself. So a
    /// reaction that starts on `IfDamaged` plays once for one hit (retail newchar 94.211 s: one
    /// level 0 shake `3317`, no second).
    #[test]
    fn a_hit_counts_in_its_own_record_only() {
        let reaction = action(REACTION, REACTION_BASE, engine_test(DAMAGED_TEST, &[]));
        let cage = one_list(
            vec![reaction],
            &["Reaction"],
            vec![row(REACTION_BASE, ATTACK_MS, false)],
            Vec::new(),
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let record = frame(&[], &[], &engine);
        let mut state = RunnerState::default();
        state.hit(Damage::default());
        runner.step(&mut state, &record);
        assert_eq!(state.running.len(), 1, "the hit starts the reaction");
        assert_eq!(state.damage(), None, "the record's end took the hit");
        let _ = state.take_ability_effects();
        let records = 2 * ATTACK_MS.div_ceil(FRAME_MS);
        for _ in 0..records {
            runner.step(&mut state, &record);
        }
        let started_again = state
            .take_ability_effects()
            .iter()
            .filter(|effect| matches!(effect, AbilityEffect::Started { .. }))
            .count();
        assert_eq!(started_again, 0, "one hit, one reaction");
        assert!(state.running.is_empty(), "the reaction played to its end");
    }

    /// A press of the block key while the block lowers (`Block_UpperBody_Lower`, whose transition
    /// goes on to `Idle` on `FullBody`) raises the block again in the record of the press, as in
    /// 41 retail presses ([`CageRunner::go_on`]).
    #[test]
    fn a_transition_to_a_fragment_on_none_of_its_scopes_ends_the_action_and_it_may_start_again() {
        const BLOCK: &str = "Block";
        const RAISE: &str = "Raise";
        const LOWER: &str = "Lower";
        const BLOCK_KEY: &str = "block";
        const UPPER_BODY: &str = "UpperBody";
        const STAND_ALIAS: &str = "Idle";
        let held = Condition::Input(InputTest::named(BLOCK_KEY));
        let upper = |name: &str, to: &str, condition: Condition| FragmentRow {
            scopes: vec![UPPER_BODY.to_owned()],
            transitions: vec![FragmentTransition {
                to: TransitionTo::Fragment(to.to_owned()),
                input: None,
                condition: Some(condition),
                start_ms: 0,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            ..row(name, 0, true)
        };
        let cage = one_list(
            vec![
                action(IDLE, IDLE, Condition::True),
                action(BLOCK, RAISE, held.clone()),
            ],
            &[STAND_ALIAS, BLOCK],
            vec![
                row(IDLE, 0, true),
                upper(RAISE, LOWER, Condition::Not(Box::new(held.clone()))),
                upper(LOWER, IDLE, held),
            ],
            vec![
                rule(STAND_ALIAS, STAND_ALIAS, RuleTransition::Never),
                GridRule {
                    scope: ScopeBehavior::Passive,
                    ..rule(BLOCK, BLOCK, RuleTransition::Always)
                },
            ],
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let mut state = RunnerState::default();
        let block_fragment = |state: &RunnerState| {
            state
                .running
                .iter()
                .find(|running| runner.action(running.entry).name == BLOCK)
                .map(|running| running.fragment.clone())
        };
        runner.step(&mut state, &frame(&[BLOCK_KEY], &[], &engine));
        runner.step(&mut state, &frame(&[], &[], &engine));
        assert_eq!(block_fragment(&state).as_deref(), Some(LOWER));
        runner.step(&mut state, &frame(&[BLOCK_KEY], &[], &engine));
        assert_eq!(
            block_fragment(&state).as_deref(),
            Some(RAISE),
            "the press raises the block again"
        );
    }

    /// An action whose deactivation holds stops, and the walk of the same record does not start
    /// it again though its activation holds ([`CageRunner::go_on`]; findings 6.2 steps 2 and 3:
    /// the action update sets status 4 `Finished`, the walk that follows skips it). `Exhausted`
    /// (global list) stops on full stamina while the `ExhaustedState` that its start applied is
    /// still on in that record: without this rule it starts again on that status effect and
    /// never ends. Inferred: it may start again from the record after.
    #[test]
    fn an_action_its_deactivation_finished_does_not_start_again_in_that_record() {
        const SPENT: &str = "Spent";
        const SPENT_KEY: &str = "spent";
        const FULL_KEY: &str = "full";
        let spent = ListAction {
            deactivation: Some(Condition::Input(InputTest::named(FULL_KEY))),
            ..action(SPENT, "", Condition::Input(InputTest::named(SPENT_KEY)))
        };
        let runner = runner_of(one_list(vec![spent], &[SPENT], Vec::new(), Vec::new()));
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[SPENT_KEY], &[], &engine));
        assert_eq!(running_names(&runner, &state), [SPENT]);
        runner.step(&mut state, &frame(&[SPENT_KEY, FULL_KEY], &[], &engine));
        assert!(
            running_names(&runner, &state).is_empty(),
            "its deactivation finished it: no start in the same record"
        );
        runner.step(&mut state, &frame(&[SPENT_KEY], &[], &engine));
        assert_eq!(
            running_names(&runner, &state),
            [SPENT],
            "it starts again in the record after"
        );
    }

    /// `playermaletags.xml` (build 25810808): the tags of the `Aiming` group share one value of
    /// the tag state, so a tag of it that goes on takes the other's place, and a tag of no group
    /// stays; the bow's aims clear the group as they stop (`ClearMannequinTagGroup Aiming
    /// OnExit="Clear"`, `playeractions_ability_bow.actionlist`), not as they start.
    #[test]
    fn an_aiming_tag_takes_its_mates_place_and_the_aim_clears_the_group_as_it_stops() {
        const AIMING: &str = "Aiming";
        const AIM: &str = "Aim";
        const PENETRATING_AIM: &str = "PenetratingAim";
        const DOWN_SIGHTS: &str = "AimDownSights";
        const READY: &str = "Ready";
        const READY_KEY: &str = "ready";
        const AIM_KEY: &str = "aim";
        let kept = |tag: &str| TagActivity {
            condition: Condition::True,
            resets: false,
            cases: Vec::new(),
            default: Some(TagCase {
                on_exit: TagChange::Keep,
                ..set(tag)
            }),
        };
        let ready = ListAction {
            tag_activities: vec![kept(PENETRATING_AIM), kept(DOWN_SIGHTS)],
            ..action(READY, "", Condition::Input(InputTest::named(READY_KEY)))
        };
        let aim = ListAction {
            deactivation: Some(Condition::Not(Box::new(Condition::Input(
                InputTest::named(AIM_KEY),
            )))),
            tag_activities: vec![kept(AIM)],
            group_clears: vec![GroupClear {
                condition: Condition::True,
                resets: false,
                group: AIMING.to_owned(),
                on_enter: false,
                on_exit: true,
            }],
            ..action(AIM, "", Condition::Input(InputTest::named(AIM_KEY)))
        };
        let cage = PlayerCage {
            tag_groups: vec![TagGroup {
                name: AIMING.to_owned(),
                tags: vec![AIM.to_owned(), PENETRATING_AIM.to_owned()],
            }],
            ..one_list(vec![ready, aim], &[READY, AIM], Vec::new(), Vec::new())
        };
        let runner = runner_of(cage);
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[READY_KEY], &[], &engine));
        assert_eq!(state.tags(), [PENETRATING_AIM, DOWN_SIGHTS]);
        runner.step(&mut state, &frame(&[AIM_KEY], &[], &engine));
        assert_eq!(
            state.tags(),
            [DOWN_SIGHTS, AIM],
            "the aim takes the place of its group mate; no clear as it starts"
        );
        runner.step(&mut state, &frame(&[], &[], &engine));
        assert_eq!(running_names(&runner, &state), [READY], "the aim stopped");
        assert_eq!(
            state.tags(),
            [DOWN_SIGHTS],
            "its stop clears the group only"
        );
    }

    /// A clear of a tag group and a set of a tag of that group that come on in one step leave
    /// the set tag: the clear goes first. Observed (live 2026-12-08, records 1555 and 1587):
    /// the client's backward dodge cleared `NavDirection` and set its back direction on one
    /// marker, and its tag state kept the direction.
    #[test]
    fn a_group_clear_and_a_set_of_its_tag_in_one_step_keep_the_set_tag() {
        const NAV_DIRECTION: &str = "NavDirection";
        const FORWARD: &str = "Forward";
        const BACKWARD: &str = "Backward";
        const MOVE_KEY: &str = "move";
        const DODGE: &str = "Dodge";
        const DODGE_KEY: &str = "dodge";
        let kept = |tag: &str| TagActivity {
            condition: Condition::True,
            resets: false,
            cases: Vec::new(),
            default: Some(TagCase {
                on_exit: TagChange::Keep,
                ..set(tag)
            }),
        };
        let walk = ListAction {
            tag_activities: vec![kept(FORWARD)],
            ..action(WALK, "", Condition::Input(InputTest::named(MOVE_KEY)))
        };
        let dodge = ListAction {
            tag_activities: vec![kept(BACKWARD)],
            group_clears: vec![GroupClear {
                condition: Condition::True,
                resets: false,
                group: NAV_DIRECTION.to_owned(),
                on_enter: true,
                on_exit: false,
            }],
            ..action(DODGE, "", Condition::Input(InputTest::named(DODGE_KEY)))
        };
        let cage = PlayerCage {
            tag_groups: vec![TagGroup {
                name: NAV_DIRECTION.to_owned(),
                tags: vec![FORWARD.to_owned(), BACKWARD.to_owned()],
            }],
            ..one_list(vec![walk, dodge], &[WALK, DODGE], Vec::new(), Vec::new())
        };
        let runner = runner_of(cage);
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[MOVE_KEY], &[], &engine));
        assert_eq!(state.tags(), [FORWARD]);
        runner.step(&mut state, &frame(&[DODGE_KEY], &[], &engine));
        assert_eq!(
            state.tags(),
            [BACKWARD],
            "the clear removes the old direction, then the dodge sets its own"
        );
    }

    /// A key clip of an upper-body action: its record shows the asked action's fragment in the
    /// asking action's state and start, and the asked action starts in its own state in the
    /// record after ([`TransitionAsk`]). Retail (own ledgers, layer 1): the hatchet's ready pose
    /// to its throw changed the sequence first and the state and start later in 753 of 757
    /// throws. A key clip of a full-body action starts the asked action in its own record:
    /// retail started 164 of 165 heavy attacks on the key's release in the release record.
    #[test]
    fn a_key_clip_starts_its_action_after_its_record_on_the_upper_body_and_in_it_on_the_body() {
        const READY: &str = "Throw_ReadyWeapon_UpperBody";
        const THROW: &str = "Throw_Primary_Upperbody";
        const READY_KEY: &str = "aim_draw_active_virtual";
        const THROW_KEY: &str = "attack_primary";
        const READY_STATE: u8 = 35;
        const THROW_STATE: u8 = 32;
        const READY_SEQUENCE: u32 = 0;
        const THROW_SEQUENCE: u32 = 1;
        const READY_RECORDS: usize = 5;
        let ready = action(READY, READY, Condition::Input(InputTest::named(READY_KEY)));
        let throw = action(THROW, THROW, Condition::Not(Box::new(Condition::True)));
        let ready_row = FragmentRow {
            transitions: vec![FragmentTransition {
                to: TransitionTo::Action(THROW.to_owned()),
                input: None,
                condition: Some(Condition::Input(InputTest::named(THROW_KEY))),
                start_ms: 0,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            ..row(READY, 0, true)
        };
        let cage = one_list(
            vec![ready, throw],
            &["Throw", "Throw"],
            vec![ready_row, row(THROW, ATTACK_MS, false)],
            Vec::new(),
        );
        let fragment = |name: &str| SlayerFragment {
            name: name.to_owned(),
            entries: vec![Vec::new()],
        };
        let recipe = |name: &str| SlayerRecipe {
            name: Some(name.to_owned()),
            ..SlayerRecipe::default()
        };
        let slayer = PlayerSlayer::new(SlayerTable {
            fragments: vec![fragment(READY), fragment(THROW)],
            sequences: vec![recipe(READY), recipe(THROW)],
            ..SlayerTable::default()
        });
        for layer in [UPPER_LAYER, BODY_LAYER] {
            let on_layer = |fragment: &str, state: u8| FragmentState {
                layer,
                ..body_state(fragment, state)
            };
            let states = FragmentStates {
                fragments: vec![on_layer(READY, READY_STATE), on_layer(THROW, THROW_STATE)],
            };
            let runner = CageRunner::new(
                Arc::new(cage.clone()),
                Arc::new(slayer.clone()),
                Arc::new(states),
            );
            let engine = NoEngine;
            let mut state = RunnerState::default();
            let mut ready_plays = Vec::new();
            for _ in 0..READY_RECORDS {
                ready_plays = runner.step(&mut state, &frame(&[READY_KEY], &[], &engine));
            }
            let play_of = |plays: &[LayerPlay]| {
                plays
                    .iter()
                    .find(|play| play.layer == layer)
                    .cloned()
                    .expect("the layer plays")
            };
            let ready_play = play_of(&ready_plays);
            assert_eq!(
                (ready_play.state, ready_play.sequence),
                (READY_STATE, Some(READY_SEQUENCE)),
                "layer {layer}"
            );
            // The upper ready is held on through the click (the hatchet's aim); the body's ready
            // key is let go in it, as the sword's charge start leaves its press at the release.
            let click_keys: &[&str] = if layer == BODY_LAYER {
                &[THROW_KEY]
            } else {
                &[READY_KEY, THROW_KEY]
            };
            let click_start_ms = state.now_ms();
            let click_play = play_of(&runner.step(&mut state, &frame(click_keys, &[], &engine)));
            if layer == BODY_LAYER {
                assert_eq!(
                    (click_play.state, click_play.sequence, click_play.started_ms),
                    (THROW_STATE, Some(THROW_SEQUENCE), click_start_ms),
                    "the body's throw starts in its own state in the click record"
                );
                assert_eq!(running_names(&runner, &state), [THROW]);
                continue;
            }
            assert_eq!(
                (click_play.state, click_play.sequence, click_play.started_ms),
                (READY_STATE, Some(THROW_SEQUENCE), ready_play.started_ms),
                "the click record shows the throw in the ready's state and start"
            );
            assert_eq!(running_names(&runner, &state), [READY]);
            let after_start_ms = state.now_ms();
            let after_play = play_of(&runner.step(&mut state, &frame(&[], &[], &engine)));
            assert_eq!(
                (after_play.state, after_play.sequence, after_play.started_ms),
                (THROW_STATE, Some(THROW_SEQUENCE), after_start_ms),
                "the throw starts in its own state in the record after"
            );
            assert_eq!(running_names(&runner, &state), [THROW]);
        }
    }

    /// The hatchet's aim and throw ([`CageRunner::start`]): the attack key on the aim clip asks
    /// for the throw, which starts in the record after the click ([`TransitionAsk`]) and sets
    /// `Aim` and clears the key; the swing, which needs the key and no `Aim`, starts neither in
    /// the click record (the aim still runs) nor beside the throw. Both devices press the
    /// attack key.
    #[test]
    fn an_action_a_clip_asks_for_starts_first_and_its_changes_stop_the_others() {
        const UPPER_BODY: &str = "UpperBody";
        const AIM_TAG: &str = "Aim";
        const AIMING: &str = "Hatchet_AimThrow_SubState";
        const THROW: &str = "Hatchet_AimThrow_FullBody";
        const SWING: &str = "Attack_Start_Charge";
        const AIM_KEY: &str = "aim_draw_active_virtual";
        const DEVICE_KEYS: [(&str, &str); 2] = [
            ("keyboard", "attack_primary"),
            ("pad", "attack_primary_pad"),
        ];
        for (device, attack_key) in DEVICE_KEYS {
            let pressed = || Condition::Input(InputTest::named(attack_key));
            let aim_tag = || TagActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(set(AIM_TAG)),
            };
            let not_aiming = || Condition::Not(Box::new(Condition::Tag(AIM_TAG.to_owned())));
            let aiming = ListAction {
                tag_activities: vec![aim_tag()],
                ..action(
                    AIMING,
                    AIMING,
                    Condition::All(vec![
                        Condition::Input(InputTest::named(AIM_KEY)),
                        not_aiming(),
                    ]),
                )
            };
            let throw = ListAction {
                tag_activities: vec![aim_tag()],
                state_activities: vec![StateActivity {
                    condition: Condition::True,
                    resets: false,
                    cases: Vec::new(),
                    default: Some(StateCase::ClearInput {
                        input: attack_key.to_owned(),
                        on_enter: true,
                        on_exit: false,
                    }),
                }],
                ..action(THROW, THROW, Condition::Not(Box::new(Condition::True)))
            };
            let swing = action(SWING, SWING, Condition::All(vec![pressed(), not_aiming()]));
            let upper = |name: &str| FragmentRow {
                scopes: vec![UPPER_BODY.to_owned()],
                ..row(name, 0, true)
            };
            let aim_row = FragmentRow {
                transitions: vec![FragmentTransition {
                    to: TransitionTo::Action(THROW.to_owned()),
                    input: None,
                    condition: Some(pressed()),
                    start_ms: 0,
                    end_ms: None,
                    buffer_start_ms: None,
                    locked_key: None,
                }],
                ..upper(AIMING)
            };
            let cage = one_list(
                vec![aiming, throw, swing],
                &["Throw", "Throw", "Attack"],
                vec![aim_row, upper(THROW), row(SWING, ATTACK_MS, false)],
                Vec::new(),
            );
            let runner = runner_of(cage);
            let engine = NoEngine;
            let mut state = RunnerState::default();
            runner.step(&mut state, &frame(&[AIM_KEY], &[], &engine));
            assert_eq!(running_names(&runner, &state), [AIMING], "{device}: aiming");
            runner.step(&mut state, &frame(&[AIM_KEY, attack_key], &[], &engine));
            assert_eq!(
                running_names(&runner, &state),
                [AIMING],
                "{device}: the aim plays on in the click record and the key does not swing"
            );
            runner.step(&mut state, &frame(&[AIM_KEY], &[], &engine));
            assert_eq!(
                running_names(&runner, &state),
                [THROW],
                "{device}: the throw starts in the record after the click"
            );
            assert_eq!(state.tags(), [AIM_TAG], "{device}: the throw keeps the aim");
        }
    }

    /// The ability of [`keyed_runner`], and the back ticks of the move tests below.
    const KEYED: &str = "Ability_Life_Staff_Smite";
    const KEYED_BACK_TICKS: u32 = 2;

    /// A grid of one action that uses [`KEYED`] on a press of its key.
    fn keyed_runner() -> CageRunner {
        let keyed = ListAction {
            ability: Some(AbilityUse {
                move_name: Some(KEYED.to_owned()),
                ..AbilityUse::default()
            }),
            ..action(
                KEYED,
                "",
                Condition::AbilityMove {
                    ability: KEYED.to_owned(),
                    back_ticks: 0,
                    hold_ticks: 0,
                },
            )
        };
        runner_of(one_list(vec![keyed], &[KEYED], Vec::new(), Vec::new()))
    }

    /// Reads the record of `inputs` with `mapped` on the first ability key; whether the test
    /// `IfActiveAbilityMoveName` of `ability` with `back_ticks` and `hold_ticks` holds in it.
    fn move_after(
        (runner, state): (&CageRunner, &mut RunnerState),
        (inputs, mapped): (&[&str], &[u32]),
        (ability, back_ticks, hold_ticks): (&str, u32, u32),
    ) -> bool {
        let engine = NoEngine;
        let record = CageFrame {
            key_abilities: vec![mapped.to_vec()],
            ..frame(inputs, &[], &engine)
        };
        runner.step(state, &record);
        RunnerWorld::of(runner, state, &record).ability_move(ability, back_ticks, hold_ticks)
    }

    /// The press of a key holds `ability1` only; each record after it while the key stays down
    /// `ability1_hold`, and the let-go record neither (Observed in the live replays of 2026-12-04
    /// and 2026-12-06). A hold test (`IfActiveAbilityMoveName HoldTicks`) counts the press record
    /// and each hold record up to the let-go; a hold is no new press, and a new press counts from
    /// one again.
    #[test]
    fn a_hold_counts_the_press_and_the_hold_records_up_to_the_let_go() {
        let runner = keyed_runner();
        let mapped = [lowercase_crc32(KEYED)];
        let mut state = RunnerState::default();
        let mut held_after = |inputs: &[&str], hold_ticks: u32| {
            move_after(
                (&runner, &mut state),
                (inputs, &mapped),
                (KEYED, 0, hold_ticks),
            )
        };
        let [press, hold] = [ABILITY_PRESS_INPUTS[0], ABILITY_HOLD_INPUTS[0]];
        assert!(held_after(&[press], 1), "the press record counts once");
        assert!(!held_after(&[hold], 3), "two records so far");
        assert!(held_after(&[hold], 3), "each hold record counts");
        assert!(!held_after(&[hold], 5), "four records so far");
        assert!(!held_after(&[], 1), "the let-go ends the hold");
        assert!(!held_after(&[press], 2), "a new press counts from one");
        assert!(held_after(&[hold], 2));
        assert!(
            !move_after((&runner, &mut state), (&[hold], &mapped), (KEYED, 0, 0)),
            "a hold is no new press: the press is two records back"
        );
    }

    /// `IfActiveAbilityMoveName BackTicks`: each test names the newest press of its ability for
    /// its own back ticks, in records; a test of another ability never. The old ability run kept
    /// a press for the longest `BackTicks` of all tests of its ability, in client frames of 34 ms.
    #[test]
    fn an_ability_move_test_names_the_press_for_its_own_back_ticks() {
        const OTHER: &str = "Ability_Life_Staff_Other";
        let runner = keyed_runner();
        let mapped = [lowercase_crc32(KEYED)];
        let mut state = RunnerState::default();
        let mut names = Vec::new();
        for record in 0..=KEYED_BACK_TICKS + 1 {
            let inputs: &[&str] = if record == 0 {
                &[ABILITY_PRESS_INPUTS[0]]
            } else {
                &[]
            };
            let engine = NoEngine;
            let read = CageFrame {
                key_abilities: vec![mapped.to_vec()],
                ..frame(inputs, &[], &engine)
            };
            runner.step(&mut state, &read);
            let world = RunnerWorld::of(&runner, &state, &read);
            names.push([
                world.ability_move(KEYED, 0, 0),
                world.ability_move(KEYED, KEYED_BACK_TICKS, 0),
                world.ability_move(OTHER, KEYED_BACK_TICKS, 0),
            ]);
        }
        assert_eq!(
            names,
            [
                [true, true, false],
                [false, true, false],
                [false, true, false],
                [false, false, false],
            ]
        );
    }

    /// A press of an ability key whose slot names no ability (the masteries leave empty slots
    /// out: [`CageFrame::key_abilities`]) makes no active move; a press of a mapped key does.
    #[test]
    fn a_press_of_an_empty_key_makes_no_move() {
        let runner = keyed_runner();
        let mut state = RunnerState::default();
        let press = [ABILITY_PRESS_INPUTS[0]];
        assert!(!move_after(
            (&runner, &mut state),
            (&press, &[]),
            (KEYED, 0, 0)
        ));
        assert_eq!(state.ability_key(), None);
        assert!(move_after(
            (&runner, &mut state),
            (&press, &[lowercase_crc32(KEYED)]),
            (KEYED, 0, 0)
        ));
        assert_eq!(state.ability_key(), Some(0));
    }

    /// The fire staff's `Ability_Fire_Staff_Incinerate_Intro` (alias `Attack`, `FullBody`) goes
    /// on to its `_Loop` (alias `Attack`) by its transition clip at 0.667 s, and `Idle` (alias
    /// `Idle`, an activation that always holds) asks to start in that record, as the intro
    /// stopped. The grid's `Attack -> Idle` cell is `Never` (`player.grid`,
    /// `playeractions_ability_firemagic.actionlist`, build 25810808): the loop takes the body in
    /// the first pass, and the stand may not take it from the loop in the next pass.
    #[test]
    fn a_stand_asked_in_a_transition_record_leaves_the_action_the_transition_started() {
        const STAND: &str = "Stand";
        const INTRO: &str = "Intro";
        const LOOP: &str = "Loop";
        const STAND_ALIAS: &str = "Idle";
        const ATTACK_ALIAS: &str = "Attack";
        const INTRO_MS: u64 = 300;
        const LOOP_AFTER_MS: u64 = 200;
        const LOOP_MS: u64 = 1_000;
        let intro = FragmentRow {
            transitions: vec![FragmentTransition {
                to: TransitionTo::Action(LOOP.to_owned()),
                input: None,
                condition: None,
                start_ms: LOOP_AFTER_MS,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            ..row(INTRO, INTRO_MS, false)
        };
        let cage = one_list(
            vec![
                action(STAND, IDLE, Condition::True),
                action(INTRO, INTRO, Condition::Input(InputTest::named(GO_KEY))),
                action(LOOP, LOOP, Condition::Not(Box::new(Condition::True))),
            ],
            &[STAND_ALIAS, ATTACK_ALIAS, ATTACK_ALIAS],
            vec![row(IDLE, 0, true), intro, row(LOOP, LOOP_MS, false)],
            vec![
                rule(STAND_ALIAS, STAND_ALIAS, RuleTransition::Never),
                rule(ATTACK_ALIAS, STAND_ALIAS, RuleTransition::Never),
            ],
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[GO_KEY], &[], &engine));
        assert_eq!(running_names(&runner, &state), [INTRO]);
        while running_names(&runner, &state) == [INTRO] {
            runner.step(&mut state, &frame(&[], &[], &engine));
        }
        assert_eq!(
            running_names(&runner, &state),
            [LOOP],
            "after the intro, at {} ms",
            state.now_ms()
        );
    }

    /// The musket's reload goes on to its ready by a transition clip at 633 ms, and the ready to
    /// its shot by one from 300 ms; retail moves on 18 and 8 records after the record that
    /// started each (Observed, retail own rifle ledgers: 599 ms and 267 ms at 30 records a
    /// second): a fragment's time counts the record that started it, and the client's 33.3 ms
    /// frames add up ([`RunnerState::record_start_us`], [`RunnerState::clock_us`]).
    #[test]
    fn a_window_passes_in_the_record_its_retail_time_passes_in() {
        const RELOAD: &str = "Reload";
        const READY: &str = "Ready";
        const SHOOT: &str = "Shoot";
        const RELOAD_WINDOW_MS: u64 = 633;
        const READY_WINDOW_MS: u64 = 300;
        const RELOAD_RECORDS: u32 = 18;
        const READY_RECORDS: u32 = 8;
        const LONG_MS: u64 = 2_000;
        const CLIENT_FRAME_S: f32 = 1.0 / 30.0;
        let window = |to: &str, start_ms: u64, name: &str| FragmentRow {
            transitions: vec![FragmentTransition {
                to: TransitionTo::Action(to.to_owned()),
                input: None,
                condition: None,
                start_ms,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            ..row(name, LONG_MS, false)
        };
        let asked_only = Condition::Not(Box::new(Condition::True));
        let cage = one_list(
            vec![
                action(RELOAD, RELOAD, Condition::Input(InputTest::named(GO_KEY))),
                action(READY, READY, asked_only.clone()),
                action(SHOOT, SHOOT, asked_only),
            ],
            &[RELOAD, READY, SHOOT],
            vec![
                window(READY, RELOAD_WINDOW_MS, RELOAD),
                window(SHOOT, READY_WINDOW_MS, READY),
                row(SHOOT, LONG_MS, false),
            ],
            Vec::new(),
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let client_frame = |inputs: &[&str]| CageFrame {
            frame_us: frame_us(CLIENT_FRAME_S),
            ..frame(inputs, &[], &engine)
        };
        let mut state = RunnerState::default();
        runner.step(&mut state, &client_frame(&[GO_KEY]));
        let mut records_to = |from: &str| {
            let mut records = 0;
            while running_names(&runner, &state) == [from] {
                runner.step(&mut state, &client_frame(&[]));
                records += 1;
            }
            records
        };
        assert_eq!(records_to(RELOAD), RELOAD_RECORDS, "the reload's window");
        assert_eq!(records_to(READY), READY_RECORDS, "the ready's window");
        assert_eq!(running_names(&runner, &state), [SHOOT]);
    }

    #[test]
    fn a_clip_of_whole_client_frames_passes_in_its_record_at_each_clock_phase() {
        const CHARGE: &str = "Charge";
        const HEAVY: &str = "Heavy";
        const HEAVY_START_MS: u64 = 667;
        const CHARGE_RECORDS: u32 = 19;
        const CLOCK_PHASES: u32 = 3;
        const LONG_MS: u64 = 2_000;
        const CLIENT_FRAME_S: f32 = 1.0 / 30.0;
        let charge = FragmentRow {
            transitions: vec![FragmentTransition {
                to: TransitionTo::Action(HEAVY.to_owned()),
                input: None,
                condition: None,
                start_ms: HEAVY_START_MS,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            ..row(CHARGE, LONG_MS, false)
        };
        let cage = one_list(
            vec![
                action(CHARGE, CHARGE, Condition::Input(InputTest::named(GO_KEY))),
                action(HEAVY, HEAVY, Condition::Not(Box::new(Condition::True))),
            ],
            &[CHARGE, HEAVY],
            vec![charge, row(HEAVY, LONG_MS, false)],
            Vec::new(),
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let client_frame = |inputs: &[&str]| CageFrame {
            frame_us: frame_us(CLIENT_FRAME_S),
            ..frame(inputs, &[], &engine)
        };
        for lead in 0..CLOCK_PHASES {
            let mut state = RunnerState::default();
            for _ in 0..lead {
                runner.step(&mut state, &client_frame(&[]));
            }
            runner.step(&mut state, &client_frame(&[GO_KEY]));
            let mut records = 0;
            while running_names(&runner, &state) == [CHARGE] {
                runner.step(&mut state, &client_frame(&[]));
                records += 1;
            }
            assert_eq!(
                records, CHARGE_RECORDS,
                "the heavy after {lead} records before the charge"
            );
            assert_eq!(running_names(&runner, &state), [HEAVY]);
        }
    }

    /// The action update reads a marker one record after the controller update that installs its
    /// clip; a transition clip of the same time acts in that controller update
    /// ([`RunnerWorld::clips_us`]). Observed (retail own rifle ledgers, findings 6.12 of
    /// `2026-12-03-cage-engine.md`): the musket's reload starts 8 records after the shot's start
    /// record on its `ForceReload` marker at 8/30 s, where a transition of k/30 s moves on k - 1
    /// records after its start record. Observed (patched client trace, live play 2026-12-08):
    /// the client left `Land_Sprint_Diagonal` on its 100 ms `CanTransition` marker one record
    /// after the server in 5 of 5 landings.
    #[test]
    fn a_marker_starts_its_action_one_record_after_a_transition_of_its_time() {
        const SHOOT: &str = "Shoot";
        const RELOAD: &str = "Reload";
        const FORCE_RELOAD: &str = "ForceReload";
        /// 8/30 s, the musket shot's `ForceReload`, to the nearest millisecond.
        const FORCE_RELOAD_MS: u64 = 267;
        const MARKER_RECORDS: u32 = 8;
        const TRANSITION_RECORDS: u32 = 7;
        const LONG_MS: u64 = 2_000;
        const CLIENT_FRAME_S: f32 = 1.0 / 30.0;
        let by_marker = FragmentRow {
            markers: vec![FragmentMarker {
                name: FORCE_RELOAD.to_owned(),
                start_ms: FORCE_RELOAD_MS,
                end_ms: None,
            }],
            ..row(SHOOT, LONG_MS, false)
        };
        let by_transition = FragmentRow {
            transitions: vec![FragmentTransition {
                to: TransitionTo::Action(RELOAD.to_owned()),
                input: None,
                condition: None,
                start_ms: FORCE_RELOAD_MS,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            ..row(SHOOT, LONG_MS, false)
        };
        let engine = NoEngine;
        let client_frame = |inputs: &[&str]| CageFrame {
            frame_us: frame_us(CLIENT_FRAME_S),
            ..frame(inputs, &[], &engine)
        };
        for (shot, reload_activation, records, by) in [
            (
                by_marker,
                Condition::Marker(FORCE_RELOAD.to_owned()),
                MARKER_RECORDS,
                "marker",
            ),
            (
                by_transition,
                Condition::Not(Box::new(Condition::True)),
                TRANSITION_RECORDS,
                "transition",
            ),
        ] {
            let cage = one_list(
                vec![
                    action(SHOOT, SHOOT, Condition::Input(InputTest::named(GO_KEY))),
                    action(RELOAD, RELOAD, reload_activation),
                ],
                &[SHOOT, RELOAD],
                vec![shot, row(RELOAD, LONG_MS, false)],
                Vec::new(),
            );
            let runner = runner_of(cage);
            let mut state = RunnerState::default();
            runner.step(&mut state, &client_frame(&[GO_KEY]));
            let mut after = 0;
            while running_names(&runner, &state) == [SHOOT] {
                runner.step(&mut state, &client_frame(&[]));
                after += 1;
            }
            assert_eq!(after, records, "the reload by the {by}");
            assert_eq!(running_names(&runner, &state), [RELOAD], "by the {by}");
        }
    }

    /// The action update of a record runs before its controller update, where a transition clip
    /// acts: an action reads its markers of the record before its transition moves it on
    /// ([`CageRunner::activities_of`]). The musket's `Firearm_Reload_Finish_UpperBody`
    /// (`playeractions_firearms.actionlist`, build 25810808) sets `WeaponReloaded` at 600 ms
    /// (18/30 s), which clears `ReloadRequired`, and goes on to the ready at 633 ms (19/30 s): the
    /// action update reads the marker in the record whose controller update takes the
    /// transition. Retail (findings 6.12): the next aimed shot comes 1,733 ms after the one
    /// before, so the tag was clear when the ready's shot transition read it.
    #[test]
    fn an_action_reads_its_markers_of_the_record_before_its_transition_moves_it_on() {
        const FINISH: &str = "Finish";
        const READY: &str = "Ready";
        const RELOADED: &str = "WeaponReloaded";
        const RELOAD_REQUIRED: &str = "ReloadRequired";
        /// 18/30 s and 19/30 s, to the nearest millisecond.
        const RELOADED_MS: u64 = 600;
        const READY_MS: u64 = 633;
        const LONG_MS: u64 = 2_000;
        const CLIENT_FRAME_S: f32 = 1.0 / 30.0;
        let finish = FragmentRow {
            markers: vec![FragmentMarker {
                name: RELOADED.to_owned(),
                start_ms: RELOADED_MS,
                end_ms: None,
            }],
            transitions: vec![FragmentTransition {
                to: TransitionTo::Action(READY.to_owned()),
                input: None,
                condition: None,
                start_ms: READY_MS,
                end_ms: None,
                buffer_start_ms: None,
                locked_key: None,
            }],
            ..row(FINISH, LONG_MS, false)
        };
        let clears = ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::Marker(RELOADED.to_owned()),
                resets: false,
                cases: Vec::new(),
                default: Some(TagCase {
                    tag: RELOAD_REQUIRED.to_owned(),
                    on_enter: TagChange::Unset,
                    on_exit: TagChange::Keep,
                    delay_ms: 0,
                }),
            }],
            ..action(FINISH, FINISH, Condition::Input(InputTest::named(GO_KEY)))
        };
        let cage = one_list(
            vec![
                clears,
                action(READY, READY, Condition::Not(Box::new(Condition::True))),
            ],
            &[FINISH, READY],
            vec![finish, row(READY, LONG_MS, false)],
            Vec::new(),
        );
        let runner = runner_of(cage);
        let engine = NoEngine;
        let client_frame = |inputs: &[&str]| CageFrame {
            frame_us: frame_us(CLIENT_FRAME_S),
            ..frame(inputs, &[], &engine)
        };
        let mut state = RunnerState {
            tags: vec![RELOAD_REQUIRED.to_owned()],
            ..RunnerState::default()
        };
        runner.step(&mut state, &client_frame(&[GO_KEY]));
        while running_names(&runner, &state) == [FINISH] {
            runner.step(&mut state, &client_frame(&[]));
        }
        assert_eq!(running_names(&runner, &state), [READY]);
        assert!(
            !state.tags.iter().any(|tag| tag == RELOAD_REQUIRED),
            "the marker cleared the tag before the transition: {:?}",
            state.tags
        );
    }

    /// The upper-body attack of [`attack_action_runner`] (grid alias `UpperBodyAttack`).
    const UPPER_ATTACK: &str = "Upper_Attack";
    /// The aim cast of [`attack_action_runner`] (grid alias `Aim`, as `IceMagic_IceStorm_Cast`).
    const AIM_CAST: &str = "Aim_Cast";
    /// The aim cast's key.
    const CAST_KEY: &str = "cast";
    /// The upper-body scope of the attack and the cast.
    const UPPER_BODY_SCOPE: &str = "UpperBody";
    /// The upper-body states of the attack and the cast.
    const UPPER_ATTACK_STATE: u8 = 32;
    const AIM_CAST_STATE: u8 = 35;
    /// The length of the attack's and the cast's fragments, ms: longer than the records a test
    /// reads.
    const UPPER_MS: u64 = 2_000;
    /// The slayer sequences of [`attack_action_runner`], counted from 0.
    const PLAIN_STRAFE: u32 = 0;
    const ATTACK_ACTION_STRAFE: u32 = 1;
    const ATTACK_ACTION_UPPER: u32 = 3;
    /// The records a held attack key is read for.
    const HELD_RECORDS: usize = 10;

    /// A runner of a body strafe that always runs (grid alias `Nav`), an upper-body attack on
    /// [`ATTACK_KEY`] (grid alias [`UPPER_BODY_ATTACK_ALIAS`]) and an aim cast on [`CAST_KEY`]
    /// (grid alias [`AIM_ALIAS`]). The attack and the cast set [`ATTACK_ACTION_TAG`] as they
    /// start and take it off as they stop; the strafe and the attack have a plain row and an
    /// `AttackAction` row, as `Strafe` and the ice gauntlet's attacks have
    /// (`player_magicgauntlet_ice.adb`, build 25810808).
    fn attack_action_runner() -> CageRunner {
        let sets_attack_action = |name: &str, fragment: &str, key: &str| ListAction {
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(TagCase {
                    tag: ATTACK_ACTION_TAG.to_owned(),
                    on_enter: TagChange::Set,
                    on_exit: TagChange::Unset,
                    delay_ms: 0,
                }),
            }],
            ..action(name, fragment, Condition::Input(InputTest::named(key)))
        };
        let upper = |fragment: &str| FragmentRow {
            scopes: vec![UPPER_BODY_SCOPE.to_owned()],
            ..row(fragment, UPPER_MS, false)
        };
        let cage = one_list(
            vec![
                action("Nav", STRAFE, Condition::True),
                sets_attack_action(UPPER_ATTACK, ATTACK, ATTACK_KEY),
                sets_attack_action(AIM_CAST, AIM_CAST, CAST_KEY),
            ],
            &["Nav", UPPER_BODY_ATTACK_ALIAS, AIM_ALIAS],
            vec![row(STRAFE, 0, true), upper(ATTACK), upper(AIM_CAST)],
            Vec::new(),
        );
        let fragment = |name: &str, rows: &[&[&str]]| SlayerFragment {
            name: name.to_owned(),
            entries: rows
                .iter()
                .map(|tags| tags.iter().map(|tag| (*tag).to_owned()).collect())
                .collect(),
        };
        let recipe = |name: &str, tags: &[&str]| SlayerRecipe {
            name: Some([&[name][..], tags].concat().join(SEQUENCE_NAME_SEPARATOR)),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            ..SlayerRecipe::default()
        };
        let slayer = PlayerSlayer::new(SlayerTable {
            fragments: vec![
                fragment(STRAFE, &[&[], &[ATTACK_ACTION_TAG]]),
                fragment(ATTACK, &[&[], &[ATTACK_ACTION_TAG]]),
                fragment(AIM_CAST, &[&[]]),
            ],
            sequences: vec![
                recipe(STRAFE, &[]),
                recipe(STRAFE, &[ATTACK_ACTION_TAG]),
                recipe(ATTACK, &[]),
                recipe(ATTACK, &[ATTACK_ACTION_TAG]),
                recipe(AIM_CAST, &[]),
            ],
            ..SlayerTable::default()
        });
        let upper_state = |fragment: &str, state: u8| FragmentState {
            layer: UPPER_LAYER,
            ..body_state(fragment, state)
        };
        let states = FragmentStates {
            fragments: vec![
                body_state(STRAFE, MOVE_STATE),
                upper_state(ATTACK, UPPER_ATTACK_STATE),
                upper_state(AIM_CAST, AIM_CAST_STATE),
            ],
        };
        CageRunner::new(Arc::new(cage), Arc::new(slayer), Arc::new(states))
    }

    /// The sequence `plays` gives layer `layer`.
    fn layer_sequence(plays: &[LayerPlay], layer: u8) -> Option<u32> {
        plays
            .iter()
            .find(|play| play.layer == layer)
            .and_then(|play| play.sequence)
    }

    /// While only an upper-body attack sets `AttackAction`, the body strafe plays its plain row
    /// and the attack its `AttackAction` row, and the conditions read the tag on
    /// ([`CageRunner::body_row_tags`]): the ice gauntlet's held charge (the key held) and its
    /// light (one press), as retail plays them (`Strafe_MagicGauntlet_Ice`, wire `1522`, in
    /// 2,928 of 2,928 own records of these attacks).
    #[test]
    fn an_upper_body_attack_keeps_attack_action_out_of_the_body_row_only() {
        let runner = attack_action_runner();
        let engine = NoEngine;
        for (case, held) in [("held charge", true), ("light", false)] {
            let mut state = RunnerState::default();
            let strafe = runner.step(&mut state, &frame(&[], &[], &engine));
            assert_eq!(layer_sequence(&strafe, BODY_LAYER), Some(PLAIN_STRAFE));
            for record in 0..HELD_RECORDS {
                let inputs: &[&str] = if held || record == 0 {
                    &[ATTACK_KEY]
                } else {
                    &[]
                };
                let read = frame(inputs, &[], &engine);
                let plays = runner.step(&mut state, &read);
                assert_eq!(
                    running_names(&runner, &state),
                    ["Nav", UPPER_ATTACK],
                    "{case}, record {record}"
                );
                assert_eq!(
                    layer_sequence(&plays, BODY_LAYER),
                    Some(PLAIN_STRAFE),
                    "{case}, record {record}: the body strafe plays its plain row"
                );
                assert_eq!(
                    layer_sequence(&plays, UPPER_LAYER),
                    Some(ATTACK_ACTION_UPPER),
                    "{case}, record {record}: the upper body reads the tag"
                );
                assert!(
                    RunnerWorld::of(&runner, &state, &read).tag(ATTACK_ACTION_TAG),
                    "{case}, record {record}: the conditions read the tag"
                );
            }
        }
    }

    /// An aim cast (grid alias `Aim`) that sets `AttackAction` gives the body strafe its
    /// `AttackAction` row, as retail plays `Strafe_MagicGauntlet_Ice_AttackAction` (wire `1108`)
    /// under `Ability_IceMagic_IceStorm_Cast` ([`CageRunner::body_row_tags`]).
    #[test]
    fn an_aim_cast_keeps_attack_action_in_the_body_row() {
        let runner = attack_action_runner();
        let engine = NoEngine;
        let mut state = RunnerState::default();
        runner.step(&mut state, &frame(&[], &[], &engine));
        let plays = runner.step(&mut state, &frame(&[CAST_KEY], &[], &engine));
        assert_eq!(running_names(&runner, &state), ["Nav", AIM_CAST]);
        assert_eq!(
            layer_sequence(&plays, BODY_LAYER),
            Some(ATTACK_ACTION_STRAFE)
        );
    }

    /// The facing of a back roll turned by a side key after `ApplyRotation_PostDodge` (167 ms),
    /// replayed from the frames of a live test with the installed tables. Observed (VM test
    /// 2026-12-10, player 3000, records 1910 to 1921, a life staff): the dodge pressed with the
    /// left and the right key held rolled back (`BackNav`); the left key went off at 1915. The
    /// client body turned 4.4, 4.1, 3.6, 3.3, 3.0, 2.6 and 2.4 degrees a record to the left,
    /// 45 x (1 - 0.9^n): the `BackNav` case of the `Dodge` facing activity (left and right
    /// swapped, forward `Test_AlwaysTrue`, rate 0.1). The live server turned 90 x (1 - 0.9^n)
    /// to the right: the plain case after it. The runner picks the `BackNav` case for the
    /// keys and for a pad's stick while the body faces the camera, and the plain case once the
    /// body is turned 1 degree clockwise of the camera: the `BackNav` case holds only while the
    /// side input is more than 89 degrees off the body's forward (`IfAnalogInput`
    /// `CharacterRelative`, target 0, tolerance 89). The body turn the live sim gave the runner
    /// is not in its log.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_back_roll_turned_by_a_side_input_takes_the_back_nav_case_while_the_body_faces_the_camera()
    {
        use crate::cage_body::{BodyFacts, ControllerFits};
        use nw_formats::mannequin::EngineTest;
        /// The engine of the replay: a free body with stamina, whose capsules fit.
        struct FreeBody;
        impl CageWorld for FreeBody {
            fn tag(&self, _tag: &str) -> bool {
                false
            }
            fn marker(&self, _marker: &str) -> bool {
                false
            }
            fn input(&self, _input: &str) -> bool {
                false
            }
            fn other(&self, test: &EngineTest) -> bool {
                BodyFacts {
                    stamina: FULL_STAMINA,
                    stamina_share: 1.0,
                    controller_fits: ControllerFits {
                        default: true,
                        crouch: true,
                        prone: true,
                        mount: true,
                    },
                    ..BodyFacts::default()
                }
                .answer(test)
                .unwrap_or(false)
            }
        }
        const FULL_STAMINA: f64 = 100.0;
        /// The live player's settings mask and record flags (sim log, 12:44:14 and record 1915).
        const LIVE_SETTINGS: u32 = 38_857;
        const LIVE_RECORD_FLAGS: u64 = 33_817_840;
        const HAND_TAGS: [&str; 3] = ["Unarmed_OH", "MagicStaff", "Heal"];
        const ALWAYS_ON: &str = "Test_AlwaysTrue";
        const LEFT: &str = "moveleft";
        const RIGHT: &str = "moveright";
        const DODGE: &str = "dodge";
        const DODGE_ACTION: &str = "Dodge";
        const DODGE_RECORD: u32 = 1910;
        const SIDE_RECORD: u32 = 1915;
        const LAST_RECORD: u32 = 1921;
        const FIRST_RECORD: u32 = 1897;
        const STICK_RIGHT: [f32; 2] = [1.0, 0.0];
        const POST_DODGE_RATE: f32 = 0.1;
        /// The way the `BackNav` case turns to with the right key: forward-left of the camera.
        const KEYS_BACK_NAV_WAY: [f32; 2] = [
            -std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
        ];
        /// With the stick pushed right: its inverted stick, left of the camera.
        const STICK_BACK_NAV_WAY: [f32; 2] = [-1.0, 0.0];
        /// The plain case's way: the input itself, right of the camera.
        const PLAIN_WAY: [f32; 2] = [1.0, 0.0];
        const TURNED_CLOCKWISE_DEG: f32 = 1.0;
        let layout = nw_content::layout::repo_layout();
        let runner = CageRunner::new(
            Arc::new(PlayerCage::load(&layout).expect("player cage")),
            Arc::new(PlayerSlayer::load(&layout).expect("player slayer")),
            Arc::new(FragmentStates::load(&layout).expect("fragment states")),
        );
        let engine = FreeBody;
        let side_way = |pad: bool, body_turn_deg: f32| {
            let mut state = RunnerState::default();
            let mut ways = Vec::new();
            for record in FIRST_RECORD..=LAST_RECORD {
                let mut inputs = vec![ALWAYS_ON];
                match record {
                    _ if record < DODGE_RECORD => inputs.push(LEFT),
                    DODGE_RECORD => inputs.extend([LEFT, RIGHT, DODGE]),
                    _ if record < SIDE_RECORD => inputs.extend([LEFT, RIGHT]),
                    _ if !pad => inputs.push(RIGHT),
                    _ => {}
                }
                let frame = CageFrame {
                    frame_us: FRAME_MS * US_PER_MS,
                    inputs: inputs.iter().map(|name| (*name).to_owned()).collect(),
                    weapon_classes: Vec::new(),
                    tags: HAND_TAGS.iter().map(|tag| (*tag).to_owned()).collect(),
                    drawn: true,
                    active_slot: 0,
                    stick: (pad && record >= SIDE_RECORD).then_some(STICK_RIGHT),
                    body_turn_deg: if record >= SIDE_RECORD {
                        body_turn_deg
                    } else {
                        0.0
                    },
                    settings: LIVE_SETTINGS,
                    record_flags: LIVE_RECORD_FLAGS,
                    key_abilities: Vec::new(),
                    engine: &engine,
                };
                runner.step(&mut state, &frame);
                if record >= SIDE_RECORD {
                    let facing = runner.body_motion(&state, &frame).facing.expect("a facing");
                    assert!(
                        (facing.turn_rate - POST_DODGE_RATE).abs() < f32::EPSILON,
                        "record {record}: the post-dodge rate"
                    );
                    match facing.aim {
                        FacingAim::Input { way, .. } => ways.push(way),
                        FacingAim::Camera { .. } => panic!("record {record}: an input facing"),
                    }
                }
            }
            assert!(
                running_names(&runner, &state)
                    .iter()
                    .any(|name| name == DODGE_ACTION),
                "the roll runs to the last record"
            );
            ways
        };
        let all = |ways: Vec<[f32; 2]>, want: [f32; 2]| {
            ways.iter().all(|way| {
                (way[0] - want[0]).abs() < f32::EPSILON && (way[1] - want[1]).abs() < f32::EPSILON
            })
        };
        assert!(
            all(side_way(false, 0.0), KEYS_BACK_NAV_WAY),
            "keys: the BackNav case"
        );
        assert!(
            all(side_way(true, 0.0), STICK_BACK_NAV_WAY),
            "pad: the BackNav case"
        );
        assert!(
            all(side_way(false, TURNED_CLOCKWISE_DEG), PLAIN_WAY),
            "keys, body turned 1 degree clockwise: the plain case"
        );
        assert!(
            all(side_way(true, TURNED_CLOCKWISE_DEG), PLAIN_WAY),
            "pad, body turned 1 degree clockwise: the plain case"
        );
    }

    /// With the auto traversal option on (4272), the client vaults a fence ahead with no jump
    /// key: retail `playeractions_traversal` `Vault` takes `IfAutoTraverse` in place of the jump
    /// input. Before, the server answered no to the test and ran on while the client vaulted,
    /// so each auto vault was a take-over. With the option off the runner waits for the jump
    /// key, with the keys and with a pad's stick alike.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_auto_traversal_option_vaults_a_fence_with_no_jump_key_with_keyboard_and_controller() {
        use crate::cage_body::{BodyFacts, ControllerFits};
        use crate::traversal::{Ledge, TraversalFacts};
        use nw_formats::mannequin::EngineTest;
        /// A free body with stamina whose capsules fit, before a fence, its client's auto
        /// traversal option as given.
        struct BeforeFence {
            auto_traverse: bool,
        }
        impl CageWorld for BeforeFence {
            fn tag(&self, _tag: &str) -> bool {
                false
            }
            fn marker(&self, _marker: &str) -> bool {
                false
            }
            fn input(&self, _input: &str) -> bool {
                false
            }
            fn other(&self, test: &EngineTest) -> bool {
                BodyFacts {
                    stamina: FULL_STAMINA,
                    stamina_share: 1.0,
                    controller_fits: ControllerFits {
                        default: true,
                        crouch: true,
                        prone: true,
                        mount: true,
                    },
                    traversal: TraversalFacts {
                        vault: Some(FENCE),
                        ..TraversalFacts::default()
                    },
                    auto_traverse: self.auto_traverse,
                    ..BodyFacts::default()
                }
                .answer(test)
                .unwrap_or(false)
            }
        }
        const FULL_STAMINA: f64 = 100.0;
        /// A waist-high fence half a metre ahead, thin enough to vault.
        const FENCE: Ledge = Ledge {
            face_m: 0.5,
            rise_m: 0.9,
            length_m: Some(0.3),
        };
        const ALWAYS_ON: &str = "Test_AlwaysTrue";
        const FORWARD_KEY: &str = "ForwardNav";
        const STICK_FORWARD: [f32; 2] = [0.0, 1.0];
        const VAULT_ACTION: &str = "Vault";
        const RECORDS: usize = 10;
        let layout = nw_content::layout::repo_layout();
        let runner = CageRunner::new(
            Arc::new(PlayerCage::load(&layout).expect("player cage")),
            Arc::new(PlayerSlayer::load(&layout).expect("player slayer")),
            Arc::new(FragmentStates::load(&layout).expect("fragment states")),
        );
        let vaults = |pad: bool, auto_traverse: bool| {
            let engine = BeforeFence { auto_traverse };
            let mut state = RunnerState::default();
            let mut inputs = vec![ALWAYS_ON.to_owned()];
            if !pad {
                inputs.push(FORWARD_KEY.to_owned());
            }
            (0..RECORDS).any(|_| {
                let frame = CageFrame {
                    frame_us: FRAME_MS * US_PER_MS,
                    inputs: inputs.clone(),
                    weapon_classes: Vec::new(),
                    tags: Vec::new(),
                    drawn: false,
                    active_slot: 0,
                    stick: pad.then_some(STICK_FORWARD),
                    body_turn_deg: 0.0,
                    settings: UNCHANGED_CLIENT_SETTINGS,
                    record_flags: 0,
                    key_abilities: Vec::new(),
                    engine: &engine,
                };
                runner.step(&mut state, &frame);
                running_names(&runner, &state)
                    .iter()
                    .any(|name| name == VAULT_ACTION)
            })
        };
        for pad in [false, true] {
            assert!(vaults(pad, true), "pad {pad}: the option on vaults");
            assert!(
                !vaults(pad, false),
                "pad {pad}: the option off waits for the jump"
            );
        }
    }

    /// The emote tests: the `Emote` action of `playeractions_social.actionlist` (build
    /// 25810808, its own fragment `Emote_Wave`), cut to the parts these tests read, with a stand,
    /// a move, a fall and a barrier, and the grid rules of the emote (`player.grid`: `Emote` to
    /// anything `Always`, `Emote` to `Emote` and `Idle` `Never`, `Fall` to `Emote` `Never`). No
    /// action starts itself again, and the stand starts only from no action or another stand.
    mod emotes {
        use nw_content::player_abilities::FragmentMarker;
        use nw_content::player_attacks::AttackMotion;
        use nw_content::player_cage::FragmentRoot;
        use nw_formats::mannequin::{AnalogSource, EmoteRequest, MotionActivity, StateActivity};

        use super::*;

        const EMOTE: &str = "Emote";
        const OWN_FRAGMENT: &str = "Emote_Wave";
        const ONE_SHOT: &str = "Emote_Sit";
        const LOOPING: &str = "Emote_Disco";
        const MOVING: &str = "Emote_Walk_Crab";
        const NAV: &str = "Nav";
        const FALL: &str = "Fall";
        const BARRIER: &str = "AzothStaff_Barrier";
        const BARRIER_KEY: &str = "barrier";
        const MOVE_KEY: &str = "moveforward";
        /// Retail states of the body layer (`combat/fragment-states.json`): the emote fragments
        /// play in 28, `Fall` in 11.
        const EMOTE_STATE: u8 = 28;
        const FALL_STATE: u8 = 11;
        /// Made-up lengths.
        const OWN_MS: u64 = 3967;
        const ONE_SHOT_MS: u64 = 1000;
        const LOOP_MS: u64 = 500;
        const MOVING_MS: u64 = 2000;
        /// The emote's `IfFragmentDone` (no `ExitOffsetSeconds`).
        const EXIT_OFFSET_MS: u32 = 200;
        /// The marker of the emote clips that move the body by their root.
        const USE_TRANSLATION: &str = "UseTranslation";
        /// The moving emote's root speed, m/s (made up).
        const ROOT_MPS: f32 = 1.5;
        /// The emote's `AnimationDrivenMotion` multipliers: `EmoteForceWalkSpeed` (encumbered or
        /// cannot run) and `EmoteForceRunSpeed` (cannot sprint).
        const WALK_SPEED_MULTIPLIER: f32 = 0.3;
        const RUN_SPEED_MULTIPLIER: f32 = 0.72;
        const ENCUMBERED_TEST: &str = "IfEncumbered";
        const CAN_RUN_TEST: &str = "IfCanRun";
        const RESIZE_TEST: &str = "IfCanResizeCharacterController";
        const HEIGHT_TEST: &str = "HeightToGround";
        const HEIGHT_ATTRIBUTE: &str = "ActivationHeight";
        /// `Fall` starts 0.6 m over the floor and ends 0.01 m over it
        /// (`playeractions_fall.actionlist`).
        const FALL_START: &str = "0.60";
        const FALL_END: &str = "0.01";
        /// A ledge's drop under the body, m (made up).
        const LEDGE_DROP_M: f32 = 2.0;
        const STICK_MIN_HUNDREDTHS: u32 = 20;
        const FULL_STICK_HUNDREDTHS: u32 = 100;
        const FULL_STICK_FORWARD: [f32; 2] = [0.0, 1.0];
        const FLOAT_TOLERANCE: f32 = 1e-4;
        const MS_PER_SECOND: f32 = 1000.0;

        /// The character's facts these tests read.
        #[derive(Default)]
        struct EmoteEngine {
            emote: Option<EmoteRequest>,
            encumbered: bool,
            cannot_sprint: bool,
            height_m: f32,
        }

        impl CageWorld for EmoteEngine {
            fn tag(&self, _tag: &str) -> bool {
                false
            }
            fn marker(&self, _marker: &str) -> bool {
                false
            }
            fn input(&self, _input: &str) -> bool {
                false
            }
            fn emote(&self) -> Option<EmoteRequest> {
                self.emote.clone()
            }
            fn other(&self, test: &EngineTest) -> bool {
                match test.name.as_str() {
                    ENCUMBERED_TEST => self.encumbered,
                    CAN_RUN_TEST => !self.encumbered,
                    CAN_SPRINT_TEST => !self.cannot_sprint,
                    RESIZE_TEST => true,
                    HEIGHT_TEST => test
                        .attribute(HEIGHT_ATTRIBUTE)
                        .and_then(|height| height.parse::<f32>().ok())
                        .is_some_and(|height| self.height_m >= height),
                    _ => false,
                }
            }
        }

        /// A record's request for the emote whose fragment is `fragment`, which the player may
        /// play.
        fn asks(fragment: &str) -> EmoteEngine {
            EmoteEngine {
                emote: Some(EmoteRequest {
                    id: lowercase_crc32(fragment),
                    fragment: Some(fragment.to_owned()),
                }),
                ..EmoteEngine::default()
            }
        }

        fn driven(multiplier: f32) -> BodyMotion {
            BodyMotion::Driven(AnimationMotion {
                motion_multiplier: multiplier,
                rotation_multiplier: 0.0,
                disable_gravity: false,
                clear_motion_on_exit: false,
                inherit_velocity: false,
                inherit_xy_only: false,
                inherit_output_velocity: false,
                inherit_max_mps: -1.0,
                reduce_initial_inherited_xy_mps: 0.0,
                layer: 0,
                decel_mps2: [0.0; 3],
            })
        }

        fn state_activity(case: StateCase) -> StateActivity {
            StateActivity {
                condition: Condition::True,
                resets: false,
                cases: Vec::new(),
                default: Some(case),
            }
        }

        fn not(condition: Condition) -> Condition {
            Condition::Not(Box::new(condition))
        }

        fn emote_action() -> ListAction {
            let enabled = || engine_test(EMOTE_ENABLED_TEST, &[]);
            ListAction {
                deactivation: Some(Condition::Any(vec![
                    Condition::FragmentDone {
                        fragment: None,
                        exit_offset_ms: EXIT_OFFSET_MS,
                    },
                    not(enabled()),
                ])),
                state_activities: vec![state_activity(StateCase::EmoteController)],
                motion_activities: vec![MotionActivity {
                    condition: Condition::Marker(USE_TRANSLATION.to_owned()),
                    resets: false,
                    cases: vec![
                        (
                            Condition::Any(vec![
                                engine_test(ENCUMBERED_TEST, &[]),
                                not(engine_test(CAN_RUN_TEST, &[])),
                            ]),
                            driven(WALK_SPEED_MULTIPLIER),
                        ),
                        (
                            not(engine_test(CAN_SPRINT_TEST, &[])),
                            driven(RUN_SPEED_MULTIPLIER),
                        ),
                    ],
                    default: Some(driven(1.0)),
                }],
                ..action(
                    EMOTE,
                    OWN_FRAGMENT,
                    Condition::All(vec![enabled(), engine_test(RESIZE_TEST, &[])]),
                )
            }
        }

        fn height(value: &str) -> Condition {
            engine_test(HEIGHT_TEST, &[(HEIGHT_ATTRIBUTE, value)])
        }

        fn emote_runner() -> CageRunner {
            let moving = || {
                Condition::Any(vec![
                    Condition::Input(InputTest::named(MOVE_KEY)),
                    Condition::AnalogInput(AnalogTest {
                        source: AnalogSource::LeftStick,
                        min_hundredths: STICK_MIN_HUNDREDTHS,
                        max_hundredths: FULL_STICK_HUNDREDTHS,
                        angle: None,
                        character_relative: false,
                    }),
                ])
            };
            let nav = ListAction {
                deactivation: Some(not(moving())),
                ..action(NAV, STRAFE, moving())
            };
            let fall = ListAction {
                deactivation: Some(not(height(FALL_END))),
                ..action(FALL, FALL, height(FALL_START))
            };
            let barrier = ListAction {
                deactivation: Some(not(Condition::Input(InputTest::named(BARRIER_KEY)))),
                state_activities: vec![state_activity(StateCase::BlockEmotes)],
                ..action(
                    BARRIER,
                    BARRIER,
                    Condition::Input(InputTest::named(BARRIER_KEY)),
                )
            };
            let rows = vec![
                row(IDLE, 0, true),
                row(STRAFE, 0, true),
                row(FALL, 0, true),
                row(BARRIER, 0, true),
                row(OWN_FRAGMENT, OWN_MS, false),
                row(ONE_SHOT, ONE_SHOT_MS, false),
                row(LOOPING, LOOP_MS, true),
                FragmentRow {
                    markers: vec![FragmentMarker {
                        name: USE_TRANSLATION.to_owned(),
                        start_ms: 0,
                        end_ms: None,
                    }],
                    ..row(MOVING, MOVING_MS, true)
                },
            ];
            let names = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect();
            let rules = vec![
                rule(ANY_ALIAS, ANY_ALIAS, RuleTransition::Never),
                rule(IDLE, ANY_ALIAS, RuleTransition::Always),
                rule(IDLE, IDLE, RuleTransition::Never),
                GridRule {
                    from: names(&[NAV]),
                    to: names(&[FALL, BARRIER, EMOTE]),
                    transition: RuleTransition::Always,
                    ..GridRule::default()
                },
                rule(BARRIER, EMOTE, RuleTransition::Always),
                rule(EMOTE, ANY_ALIAS, RuleTransition::Always),
                GridRule {
                    from: names(&[EMOTE]),
                    to: names(&[EMOTE, IDLE]),
                    transition: RuleTransition::Never,
                    ..GridRule::default()
                },
                GridRule {
                    from: names(&[FALL]),
                    to: names(&[IDLE, NAV, FALL, EMOTE]),
                    transition: RuleTransition::Never,
                    ..GridRule::default()
                },
            ];
            let step_ms = u16::try_from(FRAME_MS).expect("a frame");
            let root = AttackMotion {
                step_ms: f32::from(step_ms),
                offsets: (0..=MOVING_MS / FRAME_MS)
                    .map(|step| {
                        let step = u16::try_from(step).expect("a step");
                        [
                            0.0,
                            ROOT_MPS * f32::from(step) * f32::from(step_ms) / MS_PER_SECOND,
                        ]
                    })
                    .collect(),
                inherit_velocity: false,
                inherit_max_mps: None,
                decel_mps2: [0.0; 2],
            };
            let cage = PlayerCage {
                fragment_roots: vec![FragmentRoot {
                    fragment: MOVING.to_owned(),
                    tags: Vec::new(),
                    motion: root,
                    yaws_rad: Vec::new(),
                }],
                ..one_list(
                    vec![
                        action(IDLE, IDLE, Condition::True),
                        nav,
                        fall,
                        barrier,
                        emote_action(),
                    ],
                    &[IDLE, NAV, FALL, BARRIER, EMOTE],
                    rows,
                    rules,
                )
            };
            let sequences = [
                IDLE,
                STRAFE,
                FALL,
                BARRIER,
                OWN_FRAGMENT,
                ONE_SHOT,
                LOOPING,
                MOVING,
            ];
            let states = FragmentStates {
                fragments: vec![
                    body_state(IDLE, IDLE_STATE),
                    body_state(STRAFE, MOVE_STATE),
                    body_state(FALL, FALL_STATE),
                    body_state(BARRIER, ATTACK_STATE),
                    body_state(OWN_FRAGMENT, EMOTE_STATE),
                ],
            };
            CageRunner::new(
                Arc::new(cage),
                Arc::new(slayer_of(&sequences)),
                Arc::new(states),
            )
        }

        /// Reads one record of `engine` with the inputs `inputs` and the left stick `stick`; the
        /// body layer after it.
        fn step(
            runner: &CageRunner,
            state: &mut RunnerState,
            engine: &EmoteEngine,
            (inputs, stick): (&[&str], Option<[f32; 2]>),
        ) -> LayerPlay {
            let record = CageFrame {
                stick,
                engine,
                ..frame(inputs, &[], &NoEngine)
            };
            runner
                .step(state, &record)
                .into_iter()
                .find(|play| play.layer == 0)
                .expect("a body layer")
        }

        const NO_INPUT: (&[&str], Option<[f32; 2]>) = (&[], None);

        /// The record's emote plays its own fragment in the state of the action's own fragment
        /// (retail capture `Emotes`: 127 of 127 starts with records); an emote the player may not
        /// play and a record with no emote play none.
        #[test]
        fn the_record_emote_plays_its_fragment_in_the_emote_state() {
            let runner = emote_runner();
            let mut state = RunnerState::default();
            let idle = step(&runner, &mut state, &EmoteEngine::default(), NO_INPUT);
            assert_eq!(idle.fragment, IDLE);
            let not_held = EmoteEngine {
                emote: Some(EmoteRequest {
                    id: lowercase_crc32(LOOPING),
                    fragment: None,
                }),
                ..EmoteEngine::default()
            };
            assert_eq!(
                step(&runner, &mut state, &not_held, NO_INPUT).fragment,
                IDLE
            );
            let play = step(&runner, &mut state, &asks(LOOPING), NO_INPUT);
            assert_eq!(play.fragment, LOOPING);
            assert_eq!(play.state, EMOTE_STATE);
            let looping_sequence = 6;
            assert_eq!(play.sequence, Some(looping_sequence));
        }

        /// A one-shot emote ends at its fragment's end (less the exit offset) and does not start
        /// again from the records that still name it; a new request plays it again.
        #[test]
        fn a_one_shot_emote_ends_at_its_end_and_plays_again_only_on_a_new_request() {
            let runner = emote_runner();
            let mut state = RunnerState::default();
            let engine = asks(ONE_SHOT);
            let playing_records = (ONE_SHOT_MS - u64::from(EXIT_OFFSET_MS)) / FRAME_MS;
            for record in 0..playing_records {
                let play = step(&runner, &mut state, &engine, NO_INPUT);
                assert_eq!(play.fragment, ONE_SHOT, "record {record}");
            }
            let mut ended = false;
            for _ in 0..ONE_SHOT_MS / FRAME_MS {
                let play = step(&runner, &mut state, &engine, NO_INPUT);
                ended |= play.fragment == IDLE;
                if ended {
                    assert_eq!(play.fragment, IDLE, "the ended emote does not start again");
                }
            }
            assert!(ended, "the one-shot ended");
            let idle = step(&runner, &mut state, &EmoteEngine::default(), NO_INPUT);
            assert_eq!(idle.fragment, IDLE);
            assert_eq!(
                step(&runner, &mut state, &engine, NO_INPUT).fragment,
                ONE_SHOT,
                "a new request"
            );
        }

        /// A looping emote loops while the records name it, and ends on a move with keys or a
        /// pad, or as the request ends (retail capture `Emotes`: `Emote_Disco` looped until a
        /// move key).
        #[test]
        fn a_looping_emote_loops_until_a_move_or_the_end_of_the_request() {
            let runner = emote_runner();
            let looping = asks(LOOPING);
            let looped = |state: &mut RunnerState| {
                for record in 0..LOOP_MS * 4 / FRAME_MS {
                    let play = step(&runner, state, &looping, NO_INPUT);
                    assert_eq!(play.fragment, LOOPING, "record {record}");
                }
            };
            let keys = (&[MOVE_KEY][..], None);
            let pad = (&[][..], Some(FULL_STICK_FORWARD));
            for (device, input) in [("keys", keys), ("pad", pad)] {
                let mut state = RunnerState::default();
                looped(&mut state);
                let moved = step(&runner, &mut state, &looping, input);
                assert_eq!(moved.fragment, STRAFE, "{device}");
                assert_eq!(moved.state, MOVE_STATE, "{device}");
            }
            let mut state = RunnerState::default();
            looped(&mut state);
            let ended = step(&runner, &mut state, &EmoteEngine::default(), NO_INPUT);
            assert_eq!(ended.fragment, IDLE);
        }

        /// A moving emote moves the body by its clip's root alone, slowed by the emote's load
        /// cases: 0.3 encumbered, 0.72 when the player cannot sprint.
        #[test]
        fn a_moving_emote_moves_the_body_by_its_root_with_the_load_cases() {
            let runner = emote_runner();
            let frame_s = f32::from(u16::try_from(FRAME_MS).expect("a frame")) / MS_PER_SECOND;
            for (engine, multiplier) in [
                (asks(MOVING), 1.0),
                (
                    EmoteEngine {
                        encumbered: true,
                        ..asks(MOVING)
                    },
                    WALK_SPEED_MULTIPLIER,
                ),
                (
                    EmoteEngine {
                        cannot_sprint: true,
                        ..asks(MOVING)
                    },
                    RUN_SPEED_MULTIPLIER,
                ),
            ] {
                let mut state = RunnerState::default();
                step(&runner, &mut state, &engine, NO_INPUT);
                let play = step(&runner, &mut state, &engine, NO_INPUT);
                assert_eq!(play.fragment, MOVING);
                let record = CageFrame {
                    engine: &engine,
                    ..frame(&[], &[], &NoEngine)
                };
                let driven = runner
                    .body_motion(&state, &record)
                    .driven
                    .expect("a root step");
                assert!(driven.root_only, "no key moves the body");
                assert!(
                    (driven.local_m[1] - ROOT_MPS * frame_s * multiplier).abs() < FLOAT_TOLERANCE,
                    "{multiplier}: {driven:?}"
                );
            }
        }

        /// A moving emote off a ledge ends in a fall, and the fall plays no emote (retail
        /// capture `Emotes`: `Emote_Walk_NinjaRun` went to the fall state).
        #[test]
        fn a_moving_emote_off_a_ledge_falls() {
            let runner = emote_runner();
            let mut state = RunnerState::default();
            let walking = asks(MOVING);
            assert_eq!(
                step(&runner, &mut state, &walking, NO_INPUT).fragment,
                MOVING
            );
            let over_ledge = EmoteEngine {
                height_m: LEDGE_DROP_M,
                ..asks(MOVING)
            };
            let falling = step(&runner, &mut state, &over_ledge, NO_INPUT);
            assert_eq!(falling.fragment, FALL);
            assert_eq!(falling.state, FALL_STATE);
            assert_eq!(
                step(&runner, &mut state, &over_ledge, NO_INPUT).fragment,
                FALL
            );
        }

        /// No emote starts while a `BlockEmotes` activity is on (`AzothStaff_Barrier`); it
        /// starts after the block ends.
        #[test]
        fn no_emote_plays_while_an_action_blocks_emotes() {
            let runner = emote_runner();
            let mut state = RunnerState::default();
            let barrier = (&[BARRIER_KEY][..], None);
            assert_eq!(
                step(&runner, &mut state, &EmoteEngine::default(), barrier).fragment,
                BARRIER
            );
            let looping = asks(LOOPING);
            for _ in 0..LOOP_MS / FRAME_MS {
                assert_eq!(
                    step(&runner, &mut state, &looping, barrier).fragment,
                    BARRIER
                );
            }
            let after = (0..2)
                .map(|_| step(&runner, &mut state, &looping, NO_INPUT).fragment)
                .last();
            assert_eq!(after.as_deref(), Some(LOOPING));
        }
    }
}

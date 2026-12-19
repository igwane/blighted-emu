// SPDX-License-Identifier: AGPL-3.0-or-later
//! The slayer state of a player: the action each of its four Slayer layers plays, which the client
//! and the other players see in the ALC children 13 to 24, and the time into the first slot's
//! sequence (children 2 and 3) and into each upper slot's.
//!
//! The player script runner ([`nw_sim_core::cage_runner`], glue [`super::cage`]) is its only
//! source (design note `2026-12-01-server-led-movement-rules.md`, sections 19, 35 and 37; build
//! plan `2026-12-06-slayer-engine-build-plan.md`, items 11, 12, 17 and 18; both in the research
//! repository). Each input record goes through the game's own action lists
//! ([`SlayerTrack::cage_step`]); the runner's layer 0 becomes the own state's first slot and its
//! layers 1 to 3 the upper slots ([`SlayerTrack::advance`]), and the other players get the same
//! layers. A server event sets the fact that the lists test, and the lists start their own action
//! (the server's runner starts the actions marked `ServerStarted` from their activation): a hit
//! sets the damage that `Reaction` and `UpperBodyReaction` test ([`SlayerTrack::cage_hit`]); a
//! death, a ride, a swim, a fast travel and an unstuck are facts of the body
//! ([`nw_sim_core::cage_body::BodyFacts`]); the inventory is an input of the record
//! (`Player_LoadoutOpen`).
//!
//! An interaction is a fact of the record and of the server: the request kind the input names
//! (`IsRequestingInteraction`) and whether the player may interact (`CanInteract`); the lists'
//! `Gather`, `CommittedInteraction` and `CraftingStationInteraction` play it.
//!
//! The sequence time of a layer is the sum of the input records' frame times since the record
//! that started its fragment, that record's own included ([`SequenceClock`] has the wire form).

use nw_bus::RunnerMotion;
use nw_content::player_sequences::CLIENT_SEQUENCE_OFFSET;
use nw_formats::mannequin::AmmoLoad;
use nw_messages::{
    AlcPosture, RemoteUpper, RemoteUpperClocks, SPAWN_MOVEMENT, SequenceClock, SequenceTime,
    SlayerInput, SlayerState, SlotChange, UPPER_SLOTS, UpperSequenceTimes, UpperSlots,
};
use nw_sim_core::Posture;
use nw_sim_core::cage_body::Damage;
use nw_sim_core::cage_runner::{
    AbilityEffect, CageFrame, CageRunner, EffectChange, LayerPlay, MainHand, RunnerState,
    UNCHANGED_CLIENT_SETTINGS,
};

/// The value of a slot's state or sequence that clears it (retail `19=00 21=00`).
/// Debug knob (env `NW_EXPLAIN_ACTIONS`, action names split by commas): before each record, log
/// at debug level the parts of each named action's activation that do not hold
/// ([`CageRunner::explain`]), so a replay shows why the runner did not start an action with no
/// rebuild. Empty by default. The name is outside the `NW_SIM_` prefix on purpose: the sim
/// config parser rejects unknown `NW_SIM_*` env vars. Read once.
fn explained_actions() -> &'static [String] {
    use std::sync::OnceLock;
    static ACTIONS: OnceLock<Vec<String>> = OnceLock::new();
    ACTIONS.get_or_init(|| {
        std::env::var("NW_EXPLAIN_ACTIONS")
            .map(|names| {
                names
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    })
}

const CLEARED_SLOT: u64 = 0;
/// How many own states carry one slayer change (Observed: retail sent a follow-up in the state
/// that started it and the next one, 15c1 and 15c2 at 206528 to 206577 ms).
const ECHO_STATES: u8 = 2;
/// A slayer state number on the wire is the client's own number plus this (the fragment state
/// table counts states as the client does, `nw_content::fragment_states`).
const CLIENT_STATE_OFFSET: u64 = 1;
/// The Slayer layers the script runner plays: the first slot's (0) and the upper slots' (1 to 3).
const CAGE_LAYERS: usize = 4;
/// The runner's layer of the first slot (children 13 to 15).
const BODY_LAYER: usize = 0;

/// The wire states of the first slot that the remote view and the weapon accuracy read: the
/// layer 0 states of `combat/fragment-states.json` plus [`CLIENT_STATE_OFFSET`].
mod body_state {
    /// `Sprint_Start`, `Sprint` and the sprint turns (`13=1a`).
    pub(super) const SPRINT: u64 = 0x1a;
    /// `Strafe` (the `Nav` moves) and `Nav_Stop` (`13=1b`).
    pub(super) const NAV: u64 = 0x1b;
    /// `Idle`, `Turn_InPlace` and `Idle_PostureTransition` (`13=1f`).
    pub(super) const IDLE: u64 = 0x1f;
    /// `JumpV2`, `Jump_Standing` and `Jump_Strafe` (`13=0e`).
    pub(super) const JUMP: u64 = 0x0e;
    /// `Dodge_Roll`, its load kinds and `Dodge_Stunlock` (`13=07`).
    pub(super) const DODGE: u64 = 0x07;
    /// The `Ability_*` fragments (`13=08`).
    pub(super) const ABILITY: u64 = 0x08;
    /// The emotes and `Gather` (`13=09`).
    pub(super) const EMOTE: u64 = 0x09;
    /// The `Attack_*` fragments (`13=0a`).
    pub(super) const ATTACK: u64 = 0x0a;
}

/// The upper layer whose rest starts again with the body ([`UPPER_REST_RESTART_BODY_STATES`]):
/// the second slot (children 16 to 18).
const UPPER_REST_RESTART_LAYER: usize = BODY_LAYER + 1;
/// The first-slot wire states whose start also starts the second slot's rest again (`17` takes
/// the body's start record while `16=2d` stays). Observed (retail census of the own states, the
/// ledgers of `seqmine-2026-11-17/attackseq3`, a body start with the second slot at rest before
/// and after): the rest started again in 91,286 of 91,476 starts of state 7, 48,323 of 49,703 of
/// 8, 9,513 of 9,537 of 9 and 81,687 of 81,780 of 10; the moves kept it (26: 15,652 of 196,158,
/// 27: 7,815 of 119,259, 31: 8,621 of 64,810). The 1,380 state 8 starts that kept it share no
/// ability and no state before them. No client function is known for it.
const UPPER_REST_RESTART_BODY_STATES: [u64; 4] = [
    body_state::DODGE,
    body_state::ABILITY,
    body_state::EMOTE,
    body_state::ATTACK,
];

/// Seconds from a jump's start through which the players who see the player still get its floor
/// bit (child 41 bit `0x10`) set (Observed, `retail-2026-11-19-towns-duels`: the other players'
/// floor bit cleared 103/166/235 ms after the jump's start, p10/50/90 of 170 jumps; 164 to 167 ms
/// at the median for each of the five most common jump sequences, moving or standing, with the
/// body 0.34 m up then at the median). Ours cleared it at the body's lift, 0/52/66 ms (live
/// 2026-11-19c and 19e).
const JUMP_FLOOR_S: f32 = 0.165;
/// Seconds from a dodge's start through which the players who see the player get its dodge bit
/// (child 41 bit `0x02`) cleared (Observed, `retail-2026-11-19-towns-duels`: the other players'
/// bit set again 384/400/415 ms after the dodge's start, p10/50/90 of 251 dodges;
/// [`nw_messages::RemoteMoveFlags::dodging`]).
const DODGE_FLAG_S: f32 = 0.4;

/// The weapon accuracy of a player's movement ([`nw_messages::RemoteStep::movement_accuracy`],
/// Observed by the movement state retail played): the move start and run, a back move, the other
/// moves (stops, block and aim walks), standing still or in a jump. Another state keeps the last
/// value (Unknown: the dodge's, the fall's and the attacks' own; retail mostly kept it).
/// Inferred: the runner's first-slot state names the same moves ([`accuracy_of`]).
const RUN_ACCURACY: f32 = -5.0;
const BACK_ACCURACY: f32 = -7.0;
const WALK_ACCURACY: f32 = -2.0;
const STILL_ACCURACY: f32 = 0.0;
/// The tags of the `NavDirection` group that name a move back: the `Nav` actions set the one of
/// the move keys (`playeractions_nav.actionlist`; the group in the player's tag definition).
const BACK_NAV_TAGS: [&str; 3] = ["BackNav", "BackLeftNav", "BackRightNav"];

/// The tag the mount actions set from the mount-up on and unset at the dismount's end
/// (`playeractions_mount.actionlist`: `MountMountUp` and the riding actions set `Mount`,
/// `MountDisMount` unsets it as it exits).
const MOUNT_TAG: &str = "Mount";
/// The tags of the `Posture` group (the player's tag definition) that the posture actions set.
const PRONE_TAG: &str = "Prone";
const CROUCH_TAG: &str = "Crouch";
/// The tags of the `DesiredPosture` group that `ToggleCrouch` and `ToggleProne` set
/// (`playeractions_postureinput.actionlist`); `Stand_Desired` is the rest of the group.
const CROUCH_DESIRED_TAG: &str = "Crouch_Desired";
const PRONE_DESIRED_TAG: &str = "Prone_Desired";

/// The power level of the hit that a mob's pull is to the player's lists. Inferred from the list
/// data and a retail capture: retail started the grab pull (newchar 2026-09-12, the tutorial
/// mob's first grab at 456719 ms) as `13=04 14=3163 15=8a37 16=00 17=3163`, sequence 3530 on
/// the wire, `r_R3_F`; the player's reaction table (`playerreactiontableharness.actionlist`) plays
/// `r_R3_F` for a hit of power level 3 from the front, and the server-started `Reaction` takes a
/// hit of power level 1 to 3 that no block met (`playeractions_reaction.actionlist`).
const PULL_POWER_LEVEL: u32 = 3;
/// The side of the pull's hit, degrees clockwise of the facing: straight ahead (the reaction
/// table's `damaged_front`, the `F` of `r_R3_F`).
const PULL_ANGLE_DEG: f32 = 0.0;

/// The player's script runner ([`super::cage`]): its state, what it played after the newest
/// record, and what the own states sent of it.
#[derive(Debug, Clone, PartialEq)]
struct CageDrive {
    /// The runner's own state.
    state: RunnerState,
    /// The layers it played after the newest record; empty before it read one.
    plays: Vec<LayerPlay>,
    /// The record counter in which each layer's fragment started.
    started: [u16; CAGE_LAYERS],
    /// What the own states sent of each layer; `None` for nothing sent.
    sent: [Option<LayerPlay>; CAGE_LAYERS],
    /// Whether the own states cleared each layer's slot last: the client shows no upper action
    /// there, not the rest the spawn state gave it, so the rest starts again when it comes back.
    cleared: [bool; CAGE_LAYERS],
    /// Whether each layer's rest started again with the body since the last own state
    /// ([`UPPER_REST_RESTART_BODY_STATES`]).
    rest_restarted: [bool; CAGE_LAYERS],
    /// Seconds into the first slot's sequence, the start record's frame included; `None` before
    /// the runner played one.
    body_s: Option<f32>,
    /// The frame time of the record that started the first slot's fragment, s.
    body_start_s: f32,
    /// Each fragment the first slot started since the attack input took them last, oldest
    /// first ([`SlayerTrack::take_body_starts`]).
    body_starts: Vec<BodyStart>,
    /// The player's settings mask (message 2515).
    settings: u32,
    /// The client climbs and vaults on its own (message 4272).
    auto_traverse: bool,
}

/// A fragment that the script runner's layer 0 (the full body) started in one record.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct BodyStart {
    /// The play it started.
    pub(super) play: LayerPlay,
    /// The own state number of the record it started in
    /// ([`super::members::own_state_counter`]).
    pub(super) counter: u16,
    /// That record's frame time, s.
    pub(super) frame_s: f32,
}

impl Default for CageDrive {
    fn default() -> Self {
        Self {
            state: RunnerState::standing(),
            plays: Vec::new(),
            started: [0; CAGE_LAYERS],
            sent: Default::default(),
            cleared: [false; CAGE_LAYERS],
            rest_restarted: [false; CAGE_LAYERS],
            body_s: None,
            body_start_s: 0.0,
            body_starts: Vec::new(),
            settings: UNCHANGED_CLIENT_SETTINGS,
            auto_traverse: false,
        }
    }
}

/// The play of layer `layer` in `plays`: an action's fragment, or the upper layer at rest.
fn layer_play(plays: &[LayerPlay], layer: usize) -> Option<&LayerPlay> {
    plays.iter().find(|play| usize::from(play.layer) == layer)
}

/// Whether `play` of layer `layer` is what the first own state gave the client, whose first
/// slot carried the stand of [`nw_messages::AlcState::spawn`] ([`SPAWN_MOVEMENT`]): that
/// movement, an upper slot at rest.
fn spawn_plays(play: &LayerPlay, layer: usize) -> bool {
    if layer == BODY_LAYER {
        (wire_state(play.state), wire_sequence(play.sequence)) == SPAWN_MOVEMENT
    } else {
        upper_at_rest(play)
    }
}

/// Whether an upper layer's `play` is the layer at rest, as every first own state shows it.
const fn upper_at_rest(play: &LayerPlay) -> bool {
    play.sequence.is_none()
}

/// The wire state of the runner's layer state `state`.
fn wire_state(state: u8) -> u64 {
    u64::from(state) + CLIENT_STATE_OFFSET
}

/// The wire sequence of the runner's layer sequence `sequence`; the cleared slot for none (the
/// upper layer at rest: retail ended a second slot with `16=2d 18=00`).
fn wire_sequence(sequence: Option<u32>) -> u64 {
    sequence.map_or(CLEARED_SLOT, |sequence| {
        u64::from(sequence) + CLIENT_SEQUENCE_OFFSET
    })
}

/// The runner's sequence of wire sequence `sequence` ([`wire_sequence`]); `None` for the
/// cleared slot or a number out of range.
fn runner_sequence(sequence: u64) -> Option<u32> {
    sequence
        .checked_sub(CLIENT_SEQUENCE_OFFSET)
        .and_then(|sequence| u32::try_from(sequence).ok())
}

/// Whether `tags` hold `tag` (any case).
fn holds_tag(tags: &[String], tag: &str) -> bool {
    tags.iter().any(|own| own.eq_ignore_ascii_case(tag))
}

/// The weapon accuracy of the first-slot wire state `state` in the runner's tag state `tags`
/// ([`RUN_ACCURACY`]); `None` for a state that keeps the last value.
fn accuracy_of(state: u64, tags: &[String]) -> Option<f32> {
    match state {
        body_state::SPRINT => Some(RUN_ACCURACY),
        body_state::NAV if BACK_NAV_TAGS.iter().any(|tag| holds_tag(tags, tag)) => {
            Some(BACK_ACCURACY)
        }
        body_state::NAV => Some(WALK_ACCURACY),
        body_state::IDLE | body_state::JUMP => Some(STILL_ACCURACY),
        _ => None,
    }
}

/// How the body holds itself in the runner's tag state `tags`, for the players who see it: on a
/// mount while the mount actions' tag is on ([`MOUNT_TAG`]), else the `Posture` group's tag.
fn posture_of(tags: &[String]) -> AlcPosture {
    if holds_tag(tags, MOUNT_TAG) {
        AlcPosture::Riding
    } else if holds_tag(tags, PRONE_TAG) {
        AlcPosture::Prone
    } else if holds_tag(tags, CROUCH_TAG) {
        AlcPosture::Crouch
    } else {
        AlcPosture::Stand
    }
}

/// The posture the runner's tag state `tags` asks the body for: its `DesiredPosture` tag.
fn desired_posture_of(tags: &[String]) -> Posture {
    if holds_tag(tags, PRONE_DESIRED_TAG) {
        Posture::Prone
    } else if holds_tag(tags, CROUCH_DESIRED_TAG) {
        Posture::Crouch
    } else {
        Posture::Stand
    }
}

/// Seconds into the sequence of each upper slot that plays, for the players who see this one
/// ([`nw_messages::RemoteUpperClocks`]): a slot's time starts at 0 in the own state that first
/// sends a new state or sequence of it, goes on with the records' frame times, and goes on
/// through the states that send its end. Observed (`retail-2026-11-19-towns-duels`, other
/// players): a new second-slot sequence without a new start (child 18 alone) took the byte back
/// in 510 of 626 cases; the end state (`16=0` or `16=45`) carried child 4 in 2,281 of 2,803.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct UpperSeconds {
    /// Seconds into each slot's sequence while it plays, second slot first.
    seconds: [Option<f32>; UPPER_SLOTS],
    /// The slot's end went out: its time stops once no state sends that end any more.
    ending: [bool; UPPER_SLOTS],
}

impl UpperSeconds {
    /// One input record of `frame_s` seconds went by.
    fn advance(&mut self, frame_s: f32) {
        for seconds in self.seconds.iter_mut().flatten() {
            *seconds += frame_s;
        }
    }

    /// An own state went out with the slot changes `changes` (second slot first, `None` for a
    /// slot it leaves alone), which it sends for the first time when `first`. A change whose
    /// state or sequence is the cleared one is an end: a stopped layer's clear, or the upper
    /// layer at rest.
    fn after(&mut self, changes: [Option<SlotChange>; UPPER_SLOTS], first: bool) {
        for (slot, change) in changes.into_iter().enumerate() {
            let change =
                change.filter(|change| change.state.is_some() || change.sequence.is_some());
            match change {
                Some(change) if first => {
                    let ends =
                        change.state == Some(CLEARED_SLOT) || change.sequence == Some(CLEARED_SLOT);
                    self.ending[slot] = ends;
                    if !ends {
                        self.seconds[slot] = Some(0.0);
                    }
                }
                Some(_) => {}
                None if self.ending[slot] => {
                    self.seconds[slot] = None;
                    self.ending[slot] = false;
                }
                None => {}
            }
        }
    }
}

/// What one own state carries of the slayer state.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct SlayerDue {
    /// The slayer state, when it changed or echoes.
    pub(super) state: Option<SlayerState>,
    /// The time into its sequence.
    pub(super) time: Option<SequenceTime>,
    /// The slots past the first, when they changed or echo.
    pub(super) slots: Option<UpperSlots>,
    /// The time into the sequence of each slot past the first that plays
    /// ([`nw_messages::AlcState::with_upper_times`]).
    pub(super) upper_times: UpperSequenceTimes,
}

/// One player's slayer state.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct SlayerTrack {
    /// The own states handed out for sending, kept for a test ([`SlayerTrack::keep_sent`]);
    /// `None`: none kept.
    #[cfg(test)]
    sent: Option<Vec<SlayerDue>>,
    /// The player's script runner.
    cage: CageDrive,
    /// The counter of the newest record.
    newest_counter: u16,
    /// The frame time of the newest record, s.
    newest_frame_s: f32,
    /// The sequence time the client has; `None` before its first own state.
    clock: Option<SequenceClock>,
    /// The upper slots' sequence clocks as the player's own client has them.
    own_upper: RemoteUpperClocks,
    /// The time into each upper slot's sequence.
    upper_seconds: UpperSeconds,
    /// The newest first-slot change, and how many more own states carry it.
    current: Option<SlayerState>,
    repeats: u8,
    /// The newest upper slot change, and how many more own states carry it.
    upper_current: Option<UpperSlots>,
    upper_repeats: u8,
    /// The newest upper slot change came after the newest first-slot start.
    upper_after_state: bool,
    /// The last upper slot change sent, untimed, and the own state that sent it first
    /// ([`SlayerTrack::timed`]).
    upper_first: Option<(UpperSlots, u16)>,
    /// The upper slots of the newest tick's own state, for the players who see this one; kept
    /// after the own state took them, until the next tick.
    remote: Option<RemoteUpper>,
    /// The newest first-slot change as the players who see this one get it.
    remote_action: Option<SlayerState>,
    /// The first-slot state the newest start plays in.
    played_state: Option<u64>,
    /// The weapon accuracy of the movement the newest start plays ([`RUN_ACCURACY`]).
    accuracy: f32,
    /// What this tick's own state carries, until that state takes it.
    due: SlayerDue,
}

impl SlayerTrack {
    /// The player's client took its first own state ([`nw_messages::AlcState::spawn`]), whose
    /// first slot carried the stand ([`SPAWN_MOVEMENT`]): at a login or a level change. Its slots
    /// and sequence time start there. The runner goes on: a layer that plays what the first
    /// state gave the client (the stand, an upper layer at rest) goes on unsent, its first slot at
    /// the spawn's sequence time; another goes out in the next own state. Retail: the own state
    /// after the spawn state carried no new start, and its sequence time ran on from the spawn's.
    pub(super) fn spawned(&mut self) {
        let cage = std::mem::take(&mut self.cage);
        *self = Self {
            clock: Some(SequenceClock::after_spawn()),
            played_state: Some(SPAWN_MOVEMENT.0),
            own_upper: RemoteUpperClocks::after_spawn(),
            ..Self::default()
        };
        let sent: [Option<LayerPlay>; CAGE_LAYERS] = std::array::from_fn(|layer| {
            layer_play(&cage.plays, layer)
                .filter(|play| spawn_plays(play, layer))
                .cloned()
        });
        let body_s = match (layer_play(&cage.plays, BODY_LAYER), &sent[BODY_LAYER]) {
            (Some(_), None) => cage.body_s,
            _ => Some(SequenceClock::spawn_seconds()),
        };
        self.cage = CageDrive {
            sent,
            cleared: [false; CAGE_LAYERS],
            body_s,
            ..cage
        };
    }

    /// The player's client took the first own state of this sim after a sim change
    /// ([`nw_messages::AlcState::migration`]): that state carries no slayer slot, and the client
    /// keeps the slots the sim before sent. The next own state sends each layer that plays again,
    /// with the record it started in, and the sequence time with its absolute part. Observed
    /// (`Playthrough_Part_21`, 695,461 ms, the state after the sim change): every slot child
    /// again, the first slot's start `14=42ab` the record of the sim before, and `3=4491`.
    pub(super) fn migrated(&mut self) {
        let cage = std::mem::take(&mut self.cage);
        *self = Self {
            clock: Some(SequenceClock::default()),
            accuracy: self.accuracy,
            remote_action: self.remote_action,
            newest_counter: self.newest_counter,
            newest_frame_s: self.newest_frame_s,
            ..Self::default()
        };
        self.cage = CageDrive {
            sent: Default::default(),
            cleared: [false; CAGE_LAYERS],
            ..cage
        };
    }

    /// The player's script runner as a handoff carries it to the next sim
    /// ([`Self::go_on_from`]).
    pub(super) fn carried(&self) -> RunnerMotion {
        RunnerMotion {
            state: self.cage.state.clone(),
            plays: self.cage.plays.clone(),
            started: self.cage.started.to_vec(),
            body_s: self.cage.body_s,
            body_start_s: self.cage.body_start_s,
            newest_frame_s: self.newest_frame_s,
            settings: self.cage.settings,
            auto_traverse: self.cage.auto_traverse,
        }
    }

    /// The player's script runner goes on from `motion`, which a handoff carried from the sim
    /// before, after that sim's newest record `counter`: with the actions it runs and the layers
    /// it plays, not from a stand. The own spawn state of this sim then sends the layers it
    /// plays ([`Self::spawned`]), each with the record it started in.
    pub(super) fn go_on_from(&mut self, motion: RunnerMotion, counter: Option<u16>) {
        let mut started = [0; CAGE_LAYERS];
        for (layer, start) in started.iter_mut().zip(motion.started) {
            *layer = start;
        }
        self.cage = CageDrive {
            state: motion.state,
            plays: motion.plays,
            started,
            sent: Default::default(),
            cleared: [false; CAGE_LAYERS],
            rest_restarted: [false; CAGE_LAYERS],
            body_s: motion.body_s,
            body_start_s: motion.body_start_s,
            body_starts: Vec::new(),
            settings: motion.settings,
            auto_traverse: motion.auto_traverse,
        };
        if let Some(counter) = counter {
            self.newest_counter = counter;
        }
        self.newest_frame_s = motion.newest_frame_s;
    }

    /// The player's settings mask (message 2515; [`UNCHANGED_CLIENT_SETTINGS`] before one came).
    pub(super) const fn settings(&self) -> u32 {
        self.cage.settings
    }

    /// The client sent the player's settings mask `settings` (message 2515).
    pub(super) fn set_settings(&mut self, settings: u32) {
        self.cage.settings = settings;
    }

    /// Whether the client climbs and vaults on its own (message 4272; off before one came).
    pub(super) const fn auto_traverse(&self) -> bool {
        self.cage.auto_traverse
    }

    /// The client sent its auto traversal option `enabled` (message 4272).
    pub(super) const fn set_auto_traverse(&mut self, enabled: bool) {
        self.cage.auto_traverse = enabled;
    }

    /// Reads input record `counter` of `frame_s` seconds into the player's script runner
    /// `runner` with `frame`: the layers it plays after the record, which the next own state
    /// sends ([`SlayerTrack::advance`]).
    pub(super) fn cage_step(
        &mut self,
        runner: &CageRunner,
        frame: &CageFrame<'_>,
        proposal: Option<SlayerInput>,
        (counter, frame_s): (u16, f32),
    ) -> Vec<LayerPlay> {
        for action in explained_actions() {
            tracing::debug!(
                counter,
                action = action.as_str(),
                failing = runner.explain(&self.cage.state, frame, action),
                "runner explain before the record"
            );
        }
        let mut plays = runner.step(&mut self.cage.state, frame);
        let proposed = proposal
            .into_iter()
            .flat_map(|input| [input.sequence, input.second_sequence])
            .filter_map(runner_sequence);
        for sequence in proposed {
            if let Some(taken) = runner.follow_proposal(&mut self.cage.state, frame, sequence) {
                tracing::debug!(counter, sequence, "client proposal taken");
                plays = taken;
            }
        }
        self.took(&plays, counter, frame_s);
        plays
    }

    /// The runner played `plays` after record `counter` of `frame_s` seconds: a layer whose
    /// fragment started there starts in that record, and the clocks go on by the frame.
    fn took(&mut self, plays: &[LayerPlay], counter: u16, frame_s: f32) {
        self.newest_counter = counter;
        self.newest_frame_s = frame_s;
        let mut body_restarts_rest = false;
        for layer in 0..CAGE_LAYERS {
            let now = layer_play(plays, layer);
            let fresh = now.is_some_and(|now| {
                layer_play(&self.cage.plays, layer).is_none_or(|before| now.starts_after(before))
            });
            if fresh {
                self.cage.started[layer] = counter;
            }
            if layer == BODY_LAYER {
                body_restarts_rest = fresh
                    && now.is_some_and(|now| {
                        UPPER_REST_RESTART_BODY_STATES.contains(&wire_state(now.state))
                    });
            } else if layer == UPPER_REST_RESTART_LAYER
                && body_restarts_rest
                && !fresh
                && now.is_some_and(upper_at_rest)
            {
                self.cage.started[layer] = counter;
                self.cage.rest_restarted[layer] = true;
            }
            if layer == BODY_LAYER {
                self.cage.body_s = match (now, self.cage.body_s) {
                    (Some(_), Some(seconds)) if !fresh => Some(seconds + frame_s),
                    (Some(_), _) => {
                        self.cage.body_start_s = frame_s;
                        Some(frame_s)
                    }
                    (None, seconds) => seconds,
                };
                if let Some(play) = now.filter(|_| fresh) {
                    self.cage.body_starts.push(BodyStart {
                        play: play.clone(),
                        counter,
                        frame_s,
                    });
                }
            }
        }
        self.upper_seconds.advance(frame_s);
        self.cage.plays = plays.to_vec();
    }

    /// The player took the hit `damage`: the script runner's damage tests read it in the next
    /// record only ([`RunnerState::hit`]): the server-started `Reaction`, `UpperBodyReaction`,
    /// `Deflection` and the other actions that test it start from their activation.
    pub(super) fn cage_hit(&mut self, damage: Damage) {
        self.cage.state.hit(damage);
    }

    /// A mob pulls the player: to its lists, a hit of power level [`PULL_POWER_LEVEL`] from the
    /// front, which starts `Reaction` and its `r_R3_F`.
    pub(super) fn pulled(&mut self) {
        self.cage_hit(Damage {
            power_level: PULL_POWER_LEVEL,
            angle_deg: PULL_ANGLE_DEG,
            ..Damage::default()
        });
    }

    /// The status effect changes of the runner's actions since the last drain, in order.
    pub(super) fn take_cage_effects(&mut self) -> Vec<EffectChange> {
        self.cage.state.take_effects()
    }

    /// The weapon loads of the runner's actions since the last drain, in order
    /// ([`RunnerState::take_ammo_loads`]).
    pub(super) fn take_cage_ammo_loads(&mut self) -> Vec<AmmoLoad> {
        self.cage.state.take_ammo_loads()
    }

    /// The ability effects of the runner's actions since the last drain, in order
    /// ([`RunnerState::take_ability_effects`]).
    pub(super) fn take_cage_ability_effects(&mut self) -> Vec<AbilityEffect> {
        self.cage.state.take_ability_effects()
    }

    /// The main hand the runner's weapon draw, swap and sheathe actions left since the last
    /// drain ([`RunnerState::take_hand_change`]).
    pub(super) const fn take_cage_hand_change(&mut self) -> Option<MainHand> {
        self.cage.state.take_hand_change()
    }

    /// The Mannequin tags the script runner's actions hold.
    pub(super) fn cage_tags(&self) -> &[String] {
        self.cage.state.tags()
    }

    /// The frame time of the newest record the script runner read, s: the client's, cut to the
    /// longest input frame ([`super::MAX_INPUT_FRAME_S`]); 0 before the first.
    pub(super) const fn newest_frame_s(&self) -> f32 {
        self.newest_frame_s
    }

    /// The script runner's state, for the tests that read it (its running actions, its tags).
    pub(super) const fn cage_state(&self) -> &RunnerState {
        &self.cage.state
    }

    /// Each fragment the script runner's layer 0 (the full body) started since the last take,
    /// one per record that started one, oldest first. The attack input takes them every message
    /// and starts each basic attack in its own record ([`super::SimWorld::attack_input`]).
    pub(super) fn take_body_starts(&mut self) -> Vec<BodyStart> {
        std::mem::take(&mut self.cage.body_starts)
    }

    /// The fragments the full-body layer started since the last take, for the tests that read
    /// them before the attack input takes them ([`Self::take_body_starts`]).
    #[cfg(test)]
    pub(super) fn body_starts(&self) -> &[BodyStart] {
        &self.cage.body_starts
    }

    /// The layers the script runner played after the newest record, for the tests that read
    /// their sequences.
    #[cfg(test)]
    pub(super) fn cage_plays(&self) -> &[LayerPlay] {
        &self.cage.plays
    }

    /// The own state's first slot and upper slots from the script runner's layers: a layer whose
    /// fragment started (or whose state changed) since the last own state starts again, in the
    /// record it started in; a layer whose sequence alone changed sends the sequence; an upper
    /// layer that stopped clears its slot. Gives the first slot's change with the start record's
    /// frame time when it starts, and the upper slot change.
    fn cage_due(&mut self) -> (Option<(SlayerState, Option<f32>)>, Option<UpperSlots>) {
        let plays = &self.cage.plays;
        let body = layer_play(plays, BODY_LAYER).and_then(|now| {
            let sent = self.cage.sent[BODY_LAYER].as_ref();
            if sent.is_none_or(|sent| now.starts_after(sent)) {
                Some((
                    SlayerState {
                        state: Some(wire_state(now.state)),
                        started: Some(self.cage.started[BODY_LAYER]),
                        sequence: wire_sequence(now.sequence),
                        second: None,
                    },
                    Some(self.cage.body_start_s),
                ))
            } else if sent.is_some_and(|sent| sent.sequence != now.sequence) {
                Some((
                    SlayerState {
                        state: None,
                        started: None,
                        sequence: wire_sequence(now.sequence),
                        second: None,
                    },
                    None,
                ))
            } else {
                None
            }
        });
        let mut slots = [SlotChange::default(); UPPER_SLOTS];
        let mut changed = false;
        for (slot, layer) in slots.iter_mut().zip(BODY_LAYER + 1..CAGE_LAYERS) {
            let sent = self.cage.sent[layer].as_ref();
            let cleared = self.cage.cleared[layer];
            let restarted = std::mem::take(&mut self.cage.rest_restarted[layer]);
            let now = layer_play(plays, layer);
            // Nothing sent yet: the first own state shows each upper slot at rest
            // ([`upper_at_rest`]), so the rest is no change. After a cleared slot the rest starts
            // again (retail `16=2d 18=00`).
            let change = match now {
                Some(now)
                    if cleared
                        || restarted
                        || sent.map_or(!upper_at_rest(now), |sent| now.starts_after(sent)) =>
                {
                    Some(SlotChange {
                        state: Some(wire_state(now.state)),
                        started: Some(self.cage.started[layer]),
                        sequence: Some(wire_sequence(now.sequence)),
                    })
                }
                Some(now) if sent.is_some_and(|sent| sent.sequence != now.sequence) => {
                    Some(SlotChange {
                        sequence: Some(wire_sequence(now.sequence)),
                        ..SlotChange::default()
                    })
                }
                None if sent.is_some() => Some(SlotChange {
                    state: Some(CLEARED_SLOT),
                    started: Some(self.newest_counter),
                    sequence: Some(CLEARED_SLOT),
                }),
                _ => None,
            };
            self.cage.cleared[layer] = now.is_none() && (cleared || sent.is_some());
            if let Some(change) = change {
                *slot = change;
                changed = true;
            }
        }
        self.cage.sent = std::array::from_fn(|layer| layer_play(plays, layer).cloned());
        let [second, third, fourth] = slots;
        let upper = changed.then_some(UpperSlots {
            second,
            third,
            fourth,
            ..UpperSlots::default()
        });
        (body, upper)
    }

    /// Seconds into the first slot's sequence: the runner's layer 0's.
    fn body_seconds(&self) -> f32 {
        self.cage.body_s.unwrap_or_default()
    }

    /// Moves on to the tick whose own state is numbered `number` at state time `state_ms`: its
    /// first slot is a newly started one, else the last change once more ([`ECHO_STATES`]); its
    /// upper slots so too; its sequence times go with every own state. The players who see this
    /// one get the newest start at once ([`SlayerTrack::remote_action`]).
    pub(super) fn advance(&mut self, number: u16, state_ms: u64) {
        let (body, upper) = self.cage_due();
        let (state, started) = match body {
            Some((state, started)) => (self.start(state), started),
            None if self.repeats > 0 => {
                self.repeats -= 1;
                (self.current, None)
            }
            None => (None, None),
        };
        let seconds = self.body_seconds();
        let time = self
            .clock
            .as_mut()
            .map(|clock| clock.time(seconds, started, state_ms));
        let slots = self
            .next_upper(upper)
            .map(|slots| self.timed(slots, number));
        let first = self.upper_first.is_some_and(|(_, first)| first == number);
        self.upper_seconds.after(
            slots.map_or([None; UPPER_SLOTS], |slots| {
                [Some(slots.second), Some(slots.third), Some(slots.fourth)]
            }),
            first,
        );
        self.remote = slots.map(|slots| RemoteUpper {
            slots,
            after_state: self.upper_after_state,
        });
        let upper_times = self.own_upper.times(self.own_upper_seconds());
        self.due = SlayerDue {
            state,
            time,
            slots,
            upper_times,
        };
    }

    /// Seconds into each upper slot's sequence as the own client counts them: from the record
    /// its fragment started in, that record's frame included, as the first slot's
    /// ([`SlayerTrack::body_seconds`]); `None` for a slot whose time ended. Observed (patched
    /// client trace, live play 2026-12-17, 833 take-overs): the client took the sent times as its
    /// own clip times; the first slot's time matched the records since its start in 679 of 801
    /// take-overs, while the upper slots' times, counted from the own state that first sent the
    /// change, came 1 record short in 803 of 1,215 and 4 records short in 94 of the aim slot's; the
    /// late clip then ended 1 record after the server's, the next chained hip shot made a new
    /// take-over, and each take-over played the shot and its sound again.
    fn own_upper_seconds(&self) -> [Option<f32>; UPPER_SLOTS] {
        std::array::from_fn(|slot| {
            self.upper_seconds.seconds[slot].map(|_| {
                let records = self
                    .newest_counter
                    .wrapping_sub(self.cage.started[slot + 1])
                    .saturating_add(1);
                f32::from(records) * self.newest_frame_s
            })
        })
    }

    /// The upper slot change of the next own state: `upper` when it is new, else the last once
    /// more ([`ECHO_STATES`]).
    fn next_upper(&mut self, upper: Option<UpperSlots>) -> Option<UpperSlots> {
        if let Some(upper) = upper {
            self.upper_current = Some(upper);
            self.upper_repeats = ECHO_STATES - 1;
            self.upper_after_state = true;
            return Some(upper);
        }
        if self.upper_repeats == 0 {
            return None;
        }
        self.upper_repeats -= 1;
        self.upper_current
    }

    /// `slots` as own state `number` sends them, with the time since the state that sent the
    /// same change first: the echoes of a change count on from its start (retail: `7f`, `81`,
    /// `83` over a start and its echoes; [`UpperSlots::time`]).
    fn timed(&mut self, slots: UpperSlots, number: u16) -> UpperSlots {
        let first = match self.upper_first {
            Some((sent, first)) if sent == slots => first,
            _ => {
                self.upper_first = Some((slots, number));
                number
            }
        };
        slots.at_seconds(f32::from(number.wrapping_sub(first)) * self.newest_frame_s)
    }

    /// Starts `state` in the first slot, for the own client and the players who see this one.
    /// A start in the state the start before it played in leaves the state (child 13) out.
    /// Observed (1,214 retail ledgers, the own starts that answer an action the client named in
    /// row 1, `echostate.txt` of 2026-12-02): 44,440 of the 44,869 whose named state was not the
    /// state the server sent last carried child 13; 33,058 of the 33,845 in the same state
    /// carried none. Other players (`11-Savage-Divide-ab1760f2e3180cab/EXP-Savage-Divide`, the
    /// starts with child 14): 3,042 of the 3,921 starts named a new state in child 13 and 233
    /// the same one again.
    fn start(&mut self, state: SlayerState) -> Option<SlayerState> {
        let played = state.state.or(self.played_state);
        if let Some(accuracy) =
            played.and_then(|played| accuracy_of(played, self.cage.state.tags()))
        {
            self.accuracy = accuracy;
        }
        let state = SlayerState {
            state: state.state.filter(|own| Some(*own) != self.played_state),
            ..state
        };
        self.played_state = played;
        self.remote_action = Some(state);
        self.upper_after_state = false;
        self.current = Some(state);
        self.repeats = ECHO_STATES - 1;
        self.current
    }

    /// What this tick's own state carries, once.
    pub(super) fn take_due(&mut self) -> SlayerDue {
        let due = std::mem::take(&mut self.due);
        #[cfg(test)]
        if let Some(sent) = self.sent.as_mut()
            && (due.state.is_some() || due.slots.is_some())
        {
            sent.push(due);
        }
        due
    }

    /// Keeps a copy of every own state handed out from now on ([`SlayerTrack::take_sent`]).
    #[cfg(test)]
    pub(super) fn keep_sent(&mut self) {
        self.sent = Some(Vec::new());
    }

    /// The own states handed out since the last call ([`SlayerTrack::keep_sent`]).
    #[cfg(test)]
    pub(super) fn take_sent(&mut self) -> Vec<SlayerDue> {
        self.sent.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// The newest first-slot change as the players who see this one get it: the own form
    /// ([`SlayerTrack::start`]). A viewer's copy of the player keeps its state without child 13,
    /// so a start in another state names it (live 2026-11-12: others saw the abilities, whose
    /// starts carry 13, and no attack, whose starts did not).
    pub(super) const fn remote_action(&self) -> Option<SlayerState> {
        self.remote_action
    }

    /// The state and sequence of its first slot now, for the first card of a player who comes
    /// into view of it: the runner's layer 0, else the spawn's stand ([`SPAWN_MOVEMENT`]).
    pub(super) fn card_movement(&self) -> (u64, u64) {
        layer_play(&self.cage.plays, BODY_LAYER).map_or(SPAWN_MOVEMENT, |body| {
            (wire_state(body.state), wire_sequence(body.sequence))
        })
    }

    /// Seconds from the newest first-slot start's record (the sequence time counts the start
    /// record's frame too).
    fn since_start_s(&self) -> f32 {
        self.body_seconds() - self.cage.body_start_s
    }

    /// Whether the players who see this one still get its floor bit set for its jump: the
    /// newest start is a jump ([`body_state::JUMP`]), under [`JUMP_FLOOR_S`] from its start.
    pub(super) fn jump_holds_floor(&self) -> bool {
        self.played_state == Some(body_state::JUMP) && self.since_start_s() < JUMP_FLOOR_S
    }

    /// Whether the players who see this one get its dodge bit (child 41 bit `0x02`) cleared: the
    /// newest start is a dodge ([`body_state::DODGE`]), under [`DODGE_FLAG_S`] from its start.
    pub(super) fn dodge_clears_flag(&self) -> bool {
        self.played_state == Some(body_state::DODGE) && self.since_start_s() < DODGE_FLAG_S
    }

    /// How its body holds itself now, for the players who see this one, by the runner's tags
    /// ([`posture_of`]). A gather crouches by its `SetCrouch` marker, which sets `Crouch`
    /// (`playeractions_gather.actionlist`; Observed, 2026-11-19 study: child 43's crouch bit `40`
    /// set 32 ms after the start of 2,664 of the 3,095 gathers by hand `13=09 15=3832`, 872 of
    /// 967 `3812` and 516 of 573 `3811`, none of the others).
    pub(super) fn remote_posture(&self) -> AlcPosture {
        posture_of(self.cage.state.tags())
    }

    /// The posture the player's lists ask the body for ([`desired_posture_of`]): the
    /// `ToggleCrouch` and `ToggleProne` that the record started, with their gates (no change
    /// with the inventory open, in an attack, a gather, a block or on a mount).
    pub(super) fn desired_posture(&self) -> Posture {
        desired_posture_of(self.cage.state.tags())
    }

    /// The upper slots of this tick's own state, for the players who see this one: retail's
    /// remote states echoed them as the own ones (arena capture 2026-09-13, a remote aim
    /// `16=24 18=9837 19=2e 21=9606 48=28` in 3 to 4 states, then without them).
    pub(super) const fn remote_upper(&self) -> Option<RemoteUpper> {
        self.remote
    }

    /// Seconds into the sequence of each upper slot that plays, second slot first, for the
    /// players who see this one ([`UpperSeconds`]).
    pub(super) const fn remote_upper_seconds(&self) -> [Option<f32>; UPPER_SLOTS] {
        self.upper_seconds.seconds
    }

    /// The weapon accuracy of its movement, for the players who see this one ([`RUN_ACCURACY`]).
    pub(super) const fn remote_movement_accuracy(&self) -> f32 {
        self.accuracy
    }

    /// The first-slot state its newest start plays in and the seconds into that state's
    /// sequence: what its body does, for the tests.
    #[cfg(test)]
    pub(super) fn played(&self) -> (Option<u64>, f32) {
        (self.played_state, self.body_seconds())
    }

    /// Seconds into the first slot's sequence, for the players who see this one; `None` before
    /// the first own state. Retail sends other players' `slayerSeqTimeRel` in 1,750 of 1,751 of
    /// their states (general-other-01 and newchar-retail, the states after each first card).
    pub(super) fn remote_sequence(&self) -> Option<f32> {
        self.clock.map(|_| self.body_seconds())
    }
}

#[cfg(test)]
mod tests {
    use nw_formats::mannequin::CageWorld;
    use nw_sim_core::cage_runner::frame_us;

    use super::super::tests::runner_world;
    use super::*;

    /// The 30 Hz frame time.
    const FRAME_S: f32 = 1.0 / 30.0;
    /// The 30 Hz frame time, ms.
    const FRAME_MS: u64 = 33;
    /// The own state time of the first test tick, ms.
    const NOW_MS: u64 = 10_000;
    /// The first test record.
    const FIRST: u16 = 100;
    /// Runner states and sequences of the test plays (made up, counted from 0).
    const STAND: u8 = 30;
    const STAND_SEQUENCE: u32 = 1080;
    const OTHER_RUN_SEQUENCE: u32 = 3050;
    const RUN: u8 = 25;
    const RUN_SEQUENCE: u32 = 3049;
    const DRAW: u8 = 43;
    const DRAW_SEQUENCE: u32 = 2842;
    const UPPER_REST: u8 = 44;
    const AIM: u8 = 45;
    const AIM_SEQUENCE: u32 = 448;
    /// A body state with no upper layer (the runner's swim).
    const SWIM: u8 = 5;
    const SWIM_SEQUENCE: u32 = 1201;

    fn play(layer: u8, state: u8, sequence: Option<u32>, started_ms: u64) -> LayerPlay {
        LayerPlay {
            layer,
            state,
            sequence,
            fragment: String::new(),
            started_ms,
        }
    }

    /// A player whose client took its first own state.
    fn spawned() -> SlayerTrack {
        let mut track = SlayerTrack::default();
        track.spawned();
        track
    }

    /// Record `counter` played `plays`; the own state `counter` goes out.
    fn tick(track: &mut SlayerTrack, plays: &[LayerPlay], counter: u16) -> SlayerDue {
        track.took(plays, counter, FRAME_S);
        track.advance(counter, NOW_MS + u64::from(counter - FIRST) * FRAME_MS);
        track.take_due()
    }

    #[test]
    fn the_first_slot_starts_in_its_record_and_echoes_once() {
        let mut track = spawned();
        let run = [play(0, RUN, Some(RUN_SEQUENCE), 0)];
        let start = tick(&mut track, &run, FIRST).state.expect("the start");
        assert_eq!(
            start,
            SlayerState {
                state: Some(u64::from(RUN) + CLIENT_STATE_OFFSET),
                started: Some(FIRST),
                sequence: u64::from(RUN_SEQUENCE) + CLIENT_SEQUENCE_OFFSET,
                second: None,
            }
        );
        assert_eq!(tick(&mut track, &run, FIRST + 1).state, Some(start));
        assert_eq!(tick(&mut track, &run, FIRST + 2).state, None);
        assert_eq!(track.remote_action(), Some(start));
        assert_eq!(
            track.card_movement(),
            (
                u64::from(RUN) + CLIENT_STATE_OFFSET,
                u64::from(RUN_SEQUENCE) + CLIENT_SEQUENCE_OFFSET
            )
        );
    }

    /// Live 2026-12-11 (sim-2 to sim-3 at 21:36:40.54): the taking sim's first own state was a
    /// spawn state, which carried the runner's layer 0 (`MountNavWalk`, client 956) while the
    /// client galloped (`MountNavGallop`, client 953), and the client turned and was pulled back. The state of a sim change carries
    /// no slot; the next own state sends the run again with the record it started in on the sim
    /// before, its state named, and the sequence time with a new absolute part.
    #[test]
    fn a_migrated_player_s_run_goes_out_again_with_the_record_it_started_in() {
        /// Records the run played on the sim before the change.
        const RUN_BEFORE: u16 = 5;
        let run = [play(0, RUN, Some(RUN_SEQUENCE), 0)];
        let mut giver = spawned();
        let first = tick(&mut giver, &run, FIRST).state.expect("the run starts");
        for counter in FIRST + 1..FIRST + RUN_BEFORE {
            let _ = tick(&mut giver, &run, counter);
        }
        let newest = FIRST + RUN_BEFORE - 1;
        let mut taker = SlayerTrack::default();
        taker.go_on_from(giver.carried(), Some(newest));
        taker.migrated();
        let again = tick(&mut taker, &run, newest + 1);
        assert_eq!(first.state, Some(u64::from(RUN) + CLIENT_STATE_OFFSET));
        assert_eq!(
            again.state,
            Some(first),
            "the run with its start record and its state"
        );
        let time = again.time.expect("the sequence time");
        assert!(time.abs.is_some(), "a new absolute part: {time:?}");
        assert_eq!(
            tick(&mut taker, &run, newest + 2).state,
            again.state,
            "echoed once"
        );
        assert_eq!(tick(&mut taker, &run, newest + 3).state, None);
    }

    #[test]
    fn a_start_in_the_spawn_s_state_leaves_the_state_out() {
        let mut track = spawned();
        let stand = [play(0, STAND, Some(STAND_SEQUENCE), 0)];
        assert_eq!(u64::from(STAND) + CLIENT_STATE_OFFSET, SPAWN_MOVEMENT.0);
        let start = tick(&mut track, &stand, FIRST).state.expect("the start");
        assert_eq!(start.state, None, "the stand of the spawn's state");
        assert_eq!(start.started, Some(FIRST));
        let run = [play(0, RUN, Some(RUN_SEQUENCE), FRAME_MS)];
        let moved = tick(&mut track, &run, FIRST + 1).state.expect("the run");
        assert_eq!(moved.state, Some(u64::from(RUN) + CLIENT_STATE_OFFSET));
    }

    #[test]
    fn a_fragment_that_starts_again_starts_again_and_a_new_sequence_goes_alone() {
        let mut track = spawned();
        let first = [play(0, RUN, Some(RUN_SEQUENCE), 0)];
        let _ = tick(&mut track, &first, FIRST);
        let _ = tick(&mut track, &first, FIRST + 1);
        let retagged = [play(0, RUN, Some(OTHER_RUN_SEQUENCE), 0)];
        let sequence = tick(&mut track, &retagged, FIRST + 2)
            .state
            .expect("the sequence");
        assert_eq!(
            sequence,
            SlayerState {
                state: None,
                started: None,
                sequence: u64::from(OTHER_RUN_SEQUENCE) + CLIENT_SEQUENCE_OFFSET,
                second: None,
            }
        );
        let again = [play(0, RUN, Some(RUN_SEQUENCE), 3 * FRAME_MS)];
        let restart = tick(&mut track, &again, FIRST + 3).state.expect("again");
        assert_eq!(restart.started, Some(FIRST + 3));
        assert_eq!(restart.state, None, "the same state");
    }

    #[test]
    fn the_sequence_time_counts_the_start_record_s_frame() {
        let mut track = spawned();
        let run = [play(0, RUN, Some(RUN_SEQUENCE), 0)];
        let _ = tick(&mut track, &run, FIRST);
        let _ = tick(&mut track, &run, FIRST + 1);
        let _ = tick(&mut track, &run, FIRST + 2);
        let (state, seconds) = track.played();
        assert_eq!(state, Some(u64::from(RUN) + CLIENT_STATE_OFFSET));
        assert!((seconds - 3.0 * FRAME_S).abs() < f32::EPSILON, "{seconds}");
        assert_eq!(track.remote_sequence(), Some(seconds));
    }

    #[test]
    fn the_own_upper_times_count_from_their_start_record_as_the_first_slot_s() {
        let mut track = spawned();
        let stand = play(0, STAND, Some(STAND_SEQUENCE), 0);
        let draw = [stand.clone(), play(1, DRAW, Some(DRAW_SEQUENCE), 0)];
        let aimed = [
            stand.clone(),
            play(1, DRAW, Some(DRAW_SEQUENCE), 0),
            play(2, AIM, Some(AIM_SEQUENCE), FRAME_MS),
        ];
        let _ = tick(&mut track, &draw, FIRST);
        assert_eq!(track.own_upper_seconds(), [Some(FRAME_S), None, None]);
        for counter in FIRST + 1..=FIRST + 3 {
            let _ = tick(&mut track, &aimed, counter);
        }
        let [draw_s, aim_s, fourth] = track.own_upper_seconds();
        let draw_s = draw_s.expect("the draw plays");
        let aim_s = aim_s.expect("the aim plays");
        assert!((draw_s - 4.0 * FRAME_S).abs() < f32::EPSILON, "{draw_s}");
        assert!((aim_s - 3.0 * FRAME_S).abs() < f32::EPSILON, "{aim_s}");
        assert_eq!(fourth, None);
    }

    #[test]
    fn an_upper_layer_starts_rests_and_clears_from_the_runner() {
        let mut track = spawned();
        let stand = play(0, STAND, Some(STAND_SEQUENCE), 0);
        let draw = [stand.clone(), play(1, DRAW, Some(DRAW_SEQUENCE), 0)];
        let started = tick(&mut track, &draw, FIRST).slots.expect("the draw");
        assert_eq!(
            started.second.state,
            Some(u64::from(DRAW) + CLIENT_STATE_OFFSET)
        );
        assert_eq!(started.second.started, Some(FIRST));
        assert_eq!(
            started.second.sequence,
            Some(u64::from(DRAW_SEQUENCE) + CLIENT_SEQUENCE_OFFSET)
        );
        assert_eq!(track.remote_upper().map(|upper| upper.slots), Some(started));
        assert!(track.remote_upper_seconds()[0].is_some());
        // The rest of the upper layer: retail's `16=2d 18=00`.
        let rest = [stand.clone(), play(1, UPPER_REST, None, 2 * FRAME_MS)];
        let _ = tick(&mut track, &draw, FIRST + 1);
        let ended = tick(&mut track, &rest, FIRST + 2).slots.expect("the rest");
        assert_eq!(
            ended.second.state,
            Some(u64::from(UPPER_REST) + CLIENT_STATE_OFFSET)
        );
        assert_eq!(ended.second.started, Some(FIRST + 2));
        assert_eq!(ended.second.sequence, Some(CLEARED_SLOT));
        let rest_later = [stand.clone(), play(1, UPPER_REST, None, 3 * FRAME_MS)];
        let _ = tick(&mut track, &rest_later, FIRST + 3);
        assert_eq!(
            tick(&mut track, &rest_later, FIRST + 4).slots,
            None,
            "the rest that goes on starts nothing"
        );
        assert_eq!(track.remote_upper_seconds()[0], None, "its time ended");
        let aim = [
            stand.clone(),
            play(1, UPPER_REST, None, 5 * FRAME_MS),
            play(2, AIM, Some(AIM_SEQUENCE), 5 * FRAME_MS),
        ];
        let aimed = tick(&mut track, &aim, FIRST + 5).slots.expect("the aim");
        assert_eq!(
            aimed.third.state,
            Some(u64::from(AIM) + CLIENT_STATE_OFFSET)
        );
        assert_eq!(aimed.second, SlotChange::default());
        let _ = tick(&mut track, &aim, FIRST + 6);
        let cleared = tick(&mut track, &rest_later, FIRST + 7)
            .slots
            .expect("the aim's end");
        assert_eq!(
            cleared.third,
            SlotChange {
                state: Some(CLEARED_SLOT),
                started: Some(FIRST + 7),
                sequence: Some(CLEARED_SLOT),
            }
        );
    }

    /// The hatchet's light attack of the retail run (`13=0a 15=0245` on the wire, record 3852):
    /// retail's second slot stayed at rest and took the attack's start record.
    #[test]
    fn an_attack_starts_the_upper_rest_again_and_a_run_does_not() {
        /// `Attack_Heavy_Charged_1H_Melee_Axe`, in the runner's numbers.
        const ATTACK: u8 = 9;
        const ATTACK_SEQUENCE: u32 = 580;
        assert_eq!(wire_state(ATTACK), body_state::ATTACK);
        let mut track = spawned();
        let rest_at = |ms: u64| play(1, UPPER_REST, None, ms);
        let stand = [play(0, STAND, Some(STAND_SEQUENCE), 0), rest_at(0)];
        let _ = tick(&mut track, &stand, FIRST);
        let _ = tick(&mut track, &stand, FIRST + 1);
        let attack = [
            play(0, ATTACK, Some(ATTACK_SEQUENCE), 2 * FRAME_MS),
            rest_at(2 * FRAME_MS),
        ];
        let restarted = tick(&mut track, &attack, FIRST + 2)
            .slots
            .expect("the rest starts again");
        assert_eq!(
            restarted.second,
            SlotChange {
                state: Some(u64::from(UPPER_REST) + CLIENT_STATE_OFFSET),
                started: Some(FIRST + 2),
                sequence: Some(CLEARED_SLOT),
            }
        );
        let _ = tick(&mut track, &attack, FIRST + 3);
        assert_eq!(
            tick(&mut track, &attack, FIRST + 4).slots,
            None,
            "the attack that goes on starts nothing"
        );
        let run = [
            play(0, RUN, Some(RUN_SEQUENCE), 5 * FRAME_MS),
            rest_at(5 * FRAME_MS),
        ];
        assert_eq!(
            tick(&mut track, &run, FIRST + 5).slots,
            None,
            "a run keeps the rest's start"
        );
    }

    #[test]
    fn the_rest_starts_again_after_a_cleared_upper_slot() {
        let mut track = spawned();
        let stand = play(0, STAND, Some(STAND_SEQUENCE), 0);
        let rest = [stand.clone(), play(1, UPPER_REST, None, 0)];
        let _ = tick(&mut track, &rest, FIRST);
        assert_eq!(
            tick(&mut track, &rest, FIRST + 1).slots,
            None,
            "the spawn's rest"
        );
        let swim = [play(0, SWIM, Some(SWIM_SEQUENCE), 2 * FRAME_MS)];
        let cleared = tick(&mut track, &swim, FIRST + 2)
            .slots
            .expect("the cleared slot");
        assert_eq!(
            cleared.second,
            SlotChange {
                state: Some(CLEARED_SLOT),
                started: Some(FIRST + 2),
                sequence: Some(CLEARED_SLOT),
            }
        );
        let _ = tick(&mut track, &swim, FIRST + 3);
        assert_eq!(
            tick(&mut track, &swim, FIRST + 4).slots,
            None,
            "the slot stays cleared"
        );
        let back = [stand.clone(), play(1, UPPER_REST, None, 5 * FRAME_MS)];
        let rested = tick(&mut track, &back, FIRST + 5)
            .slots
            .expect("the rest again");
        assert_eq!(
            rested.second,
            SlotChange {
                state: Some(u64::from(UPPER_REST) + CLIENT_STATE_OFFSET),
                started: Some(FIRST + 5),
                sequence: Some(CLEARED_SLOT),
            }
        );
        let rest_later = [stand, play(1, UPPER_REST, None, 6 * FRAME_MS)];
        let _ = tick(&mut track, &rest_later, FIRST + 6);
        assert_eq!(
            tick(&mut track, &rest_later, FIRST + 7).slots,
            None,
            "the rest that goes on starts nothing"
        );
    }

    #[test]
    fn the_jump_holds_the_floor_bit_for_its_first_records() {
        /// More records than any floor bit window holds.
        const MAX_RECORDS: u16 = 30;
        let mut track = spawned();
        let jump_state = u8::try_from(body_state::JUMP - CLIENT_STATE_OFFSET).expect("state");
        let jump = [play(0, jump_state, Some(RUN_SEQUENCE), 0)];
        let _ = tick(&mut track, &jump, FIRST);
        assert!(track.jump_holds_floor());
        assert!(!track.dodge_clears_flag());
        let records = (1..=MAX_RECORDS)
            .find(|&record| {
                let _ = tick(&mut track, &jump, FIRST + record);
                !track.jump_holds_floor()
            })
            .expect("the floor bit clears");
        let held_s = f32::from(records) * FRAME_S;
        assert!(
            held_s >= JUMP_FLOOR_S && held_s - FRAME_S < JUMP_FLOOR_S,
            "{held_s}"
        );
    }

    #[test]
    fn the_posture_and_the_accuracy_come_from_the_runner_s_tags_and_state() {
        let tags = |names: &[&str]| {
            names
                .iter()
                .map(|tag| (*tag).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(posture_of(&tags(&["Stand"])), AlcPosture::Stand);
        assert_eq!(posture_of(&tags(&["Crouch"])), AlcPosture::Crouch);
        assert_eq!(posture_of(&tags(&["prone"])), AlcPosture::Prone);
        assert_eq!(posture_of(&tags(&["Stand", "Mount"])), AlcPosture::Riding);
        assert_eq!(
            desired_posture_of(&tags(&["Stand_Desired"])),
            Posture::Stand
        );
        assert_eq!(
            desired_posture_of(&tags(&["crouch_desired"])),
            Posture::Crouch
        );
        assert_eq!(
            desired_posture_of(&tags(&["Prone_Desired"])),
            Posture::Prone
        );
        assert_eq!(
            accuracy_of(body_state::SPRINT, &tags(&["ForwardNav"])),
            Some(RUN_ACCURACY)
        );
        assert_eq!(
            accuracy_of(body_state::NAV, &tags(&["BackNav", "Run"])),
            Some(BACK_ACCURACY)
        );
        assert_eq!(
            accuracy_of(body_state::NAV, &tags(&["LeftNav"])),
            Some(WALK_ACCURACY)
        );
        assert_eq!(accuracy_of(body_state::IDLE, &[]), Some(STILL_ACCURACY));
        assert_eq!(accuracy_of(body_state::DODGE, &[]), None);
    }

    #[test]
    fn a_pull_is_a_front_hit_of_power_level_three_to_the_lists() {
        let mut track = spawned();
        track.pulled();
        let damage = track.cage_state().damage().expect("the hit");
        assert_eq!(damage.power_level, PULL_POWER_LEVEL);
        assert!(!damage.blocked);
        assert!((damage.angle_deg - PULL_ANGLE_DEG).abs() < f32::EPSILON);
    }

    /// A server that answers no test of the lists itself.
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

    /// A record of a player who stands with no weapon and no key.
    fn standing_frame(engine: &NoEngine) -> CageFrame<'_> {
        CageFrame {
            frame_us: frame_us(FRAME_S),
            inputs: Vec::new(),
            weapon_classes: Vec::new(),
            tags: Vec::new(),
            drawn: false,
            active_slot: 0,
            stick: None,
            body_turn_deg: 0.0,
            settings: UNCHANGED_CLIENT_SETTINGS,
            record_flags: 0,
            key_abilities: Vec::new(),
            engine,
        }
    }

    #[test]
    fn a_pulled_player_plays_the_lists_front_reaction_of_power_level_three() {
        const PULLED_FRAGMENT: &str = "r_R3_F";
        /// `13=04`: the reaction state of retail's grab pull.
        const PULLED_STATE: u64 = 0x04;
        let world = runner_world();
        let runner = &world.cage_runner;
        let engine = NoEngine;
        let frame = standing_frame(&engine);
        let mut track = spawned();
        for counter in FIRST..FIRST + 2 {
            let _ = track.cage_step(runner, &frame, None, (counter, FRAME_S));
            track.advance(counter, NOW_MS);
            let _ = track.take_due();
        }
        track.pulled();
        let plays = track.cage_step(runner, &frame, None, (FIRST + 2, FRAME_S));
        let body = layer_play(&plays, BODY_LAYER).expect("the body layer");
        assert_eq!(body.fragment, PULLED_FRAGMENT, "{plays:?}");
        track.advance(FIRST + 2, NOW_MS);
        let state = track.take_due().state.expect("the reaction");
        assert_eq!(state.state, Some(PULLED_STATE));
        assert_eq!(state.started, Some(FIRST + 2));
    }

    /// The free emote `Emote_Wave`, its body fitting.
    const WAVE: &str = "Emote_Wave";

    /// A standing player whose record asks for [`WAVE`].
    struct WavingEngine;

    impl CageWorld for WavingEngine {
        fn tag(&self, _tag: &str) -> bool {
            false
        }
        fn marker(&self, _marker: &str) -> bool {
            false
        }
        fn input(&self, _input: &str) -> bool {
            false
        }
        fn emote(&self) -> Option<nw_formats::mannequin::EmoteRequest> {
            Some(nw_formats::mannequin::EmoteRequest {
                id: nw_formats::objectstream::lowercase_crc32(WAVE),
                fragment: Some(WAVE.to_owned()),
            })
        }
        fn other(&self, test: &nw_formats::mannequin::EngineTest) -> bool {
            use nw_sim_core::cage_body::{BodyFacts, ControllerFits};
            BodyFacts {
                controller_fits: ControllerFits {
                    default: true,
                    crouch: true,
                    prone: true,
                    mount: true,
                },
                ..BodyFacts::default()
            }
            .answer(test)
            .unwrap_or_default()
        }
    }

    /// The record's emote plays through the game's `Emote` action, and its state goes out to
    /// the player and to the players near it as retail's: state `29` (the runner's 28) with the
    /// wave's sequence `1720` (retail capture `Emotes`, own layer 0 at 1793357541235 ms).
    #[test]
    fn the_record_emote_goes_out_as_the_retail_emote_state() {
        const EMOTE_WIRE_STATE: u64 = 29;
        const WAVE_WIRE_SEQUENCE: u64 = 1720;
        let world = runner_world();
        let runner = &world.cage_runner;
        let standing = NoEngine;
        let waving = WavingEngine;
        let mut track = spawned();
        for counter in FIRST..FIRST + 2 {
            let _ = track.cage_step(runner, &standing_frame(&standing), None, (counter, FRAME_S));
            track.advance(counter, NOW_MS);
            let _ = track.take_due();
        }
        let frame = CageFrame {
            engine: &waving,
            ..standing_frame(&standing)
        };
        let plays = track.cage_step(runner, &frame, None, (FIRST + 2, FRAME_S));
        let body = layer_play(&plays, BODY_LAYER).expect("the body layer");
        assert_eq!(body.fragment, WAVE, "{plays:?}");
        track.advance(FIRST + 2, NOW_MS);
        let state = track.take_due().state.expect("the emote");
        assert_eq!(state.state, Some(EMOTE_WIRE_STATE));
        assert_eq!(state.sequence, WAVE_WIRE_SEQUENCE);
        assert_eq!(track.remote_action(), Some(state));
    }
}

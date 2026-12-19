// SPDX-License-Identifier: AGPL-3.0-or-later
//! Expeditions, raids and soul trials in the sim (run 15 instances study, REPORT sections 2 and
//! 4): the arena calls of the client (5039, 5037, 946, 926), the dungeon interactions (71
//! `OpenDungeonMenu`, 72 `EnterDungeon`, 74 `ExitDungeon`), the player's arena state (type 2406),
//! and the instance an instance-role sim runs.
//!
//! Retail order (17 soul trials, 12 expedition and raid ledgers):
//!
//! 1. 5039 (or interaction 71 at an entrance) → 5038 with the game mode's CRC and 1.
//! 2. 5037 (or interaction 72) → the director gives the group an instance sim → 6776
//!    `Success` and the arena state `isQueuedForDungeon` (a soul trial also `m_singlePlayerInstance
//!    State` 3, its time and `m_gameModeIdx`).
//! 3. 946 → the arena state `isInArena`, the cooldown and the counters → 3951 loading
//!    screen → the empty phasing → the handoff to the instance sim, which sends the instance
//!    level (1635 with the instance phase) and the whole arena state.
//! 4. 926 or interaction 74 → 3951 → the empty phasing → the handoff back to the open-world
//!    sim of the spot the player entered from, which sends the open world's 1635 with the grid
//!    cell of that spot.

use bevy_ecs::entity::Entity;
use bevy_ecs::query::Has;
use std::collections::HashMap;

use nw_bus::{
    ArenaSeat, ConnectionRef, HandoffOffer, InstanceBeat, InstanceOpened, InstanceRefusal,
    InstanceReply, InstanceRequest, InstanceStay, PlayerArena, Point, RunningInstance, SimSlot,
    StoredPoint, WAR_GAME_MODE, WarInstance,
};
use nw_content::instances::{
    EntryCounter, InstanceCatalog, InstanceKind, InstanceMode, NO_INDEX, frame_holds,
};
use nw_content::resets::ResetCycle;
use nw_messages::{
    ActivateResponse, ArenaClientMsg, ArenaServerMsg, FacetHeader, FullList, InteractionRequest,
    LevelInfoChangedMsg, LevelSpec, PLAYER_ARENA_FACET, PlayerArenaState, ServerMessage,
    items::FIRST_VERSION,
};
use nw_sim_core::Position;
use uuid::Uuid;

use super::catacombs::{CatacombRun, open_run};
use super::dungeon_respawns::DungeonRespawns;
use super::expedition_mode::ExpeditionMode;
use super::gear::ItemReason;
use super::mutations::{FIRST_RANK, InstanceMutation, difficulty_of_request};
use super::war_fight::WarFight;
use super::{
    Body, HandoffStart, PHASING_BEFORE_HANDOFF_MS, Player, SimWorld, Vitals, gather_answer,
    handoff_offer, owner_in, quests_of, send_now, unix_ns,
};
use crate::login::phase_id;

/// Interaction kinds of the client's `InteractionUIActions` (`sheathe/interact_enum.tsv`).
pub mod kind {
    /// `EnterDungeon`: activate the entrance's expedition.
    pub use nw_messages::client_input::ENTER_DUNGEON_KIND as ENTER_DUNGEON;
    /// `ExitDungeon`: leave the instance at its exit.
    pub use nw_messages::client_input::EXIT_DUNGEON_KIND as EXIT_DUNGEON;
    /// `OpenDungeonMenu`: the menu of an expedition entrance.
    pub use nw_messages::client_input::OPEN_DUNGEON_MENU_KIND as OPEN_DUNGEON_MENU;
}

/// The 3743 status of an accepted dungeon interaction (as for the travel interactions).
const ACCEPTED: u8 = 1;
/// The shown character level less the zero-based level of the experience table.
const SHOWN_LEVEL_OFFSET: u32 = 1;
/// Nanoseconds in a millisecond.
const NS_PER_MS: u64 = 1_000_000;
/// Nanoseconds in a second.
const NS_PER_SECOND: u64 = 1_000_000_000;
/// `m_singlePlayerInstanceState` after a trial ended (retail: 0 in the state after every exit).
const SINGLE_PLAYER_ENDED: u8 = 0;

/// An instance the director gave the player: it enters it at its 946.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Reservation {
    instance: Uuid,
    sim: SimSlot,
    phase: u64,
    crc: u32,
    /// Unix nanoseconds of the activation (`m_singlePlayerDungeonTime`).
    activated_ns: u64,
    /// The mutation difficulty asked for; `None` for a normal run.
    mutation_difficulty: Option<u8>,
    /// An arena match's seat of the player and the spot it appears at; `None` for the other
    /// instances (the game mode's first teleport spot).
    arena: Option<(ArenaSeat, Position)>,
}

/// A move of the player into or out of an instance.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Transfer {
    /// The sim that takes the player; `None` when no sim owns the return spot yet.
    target: Option<SimSlot>,
    /// Where the player appears.
    position: Position,
    /// When the empty phasing went out; the handoff waits [`PHASING_BEFORE_HANDOFF_MS`].
    phasing_left_ms: Option<u64>,
}

/// How long an activation waits for the director before its client gets the 6776 `Success`
/// (Observed: retail answered a 5037 with its 6776 in 39 to 124 ms, median 46 ms, in every
/// ledger; the move after the 946 then took up to 15.1 s with no cancel, one run 61.592 s to
/// 76.738 s). Live 2026-12-08: our 6776 waited 5.7 s for a cold instance sim, and the client
/// cancelled the entry before its 946. The queued arena state goes with it
/// ([`ArenaPlayer::state`]).
const DIRECTOR_ANSWER_WAIT_MS: u64 = 124;

/// An activation that waits for the director's answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DirectorWait {
    /// When it went to the director (sim ms).
    since_ms: u64,
    /// The Unix ns at which its client got the 6776 `Success` before the director answered
    /// (the activation's `m_singlePlayerDungeonTime`); `None` before.
    answered_ns: Option<u64>,
    /// Its 946 came before the director answered: the player goes in at the grant.
    enter: bool,
}

/// A player's expedition, raid and trial state.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct ArenaPlayer {
    /// What a save, a join and a handoff keep.
    record: PlayerArena,
    /// What its client has; `None` before the first state.
    shown: Option<PlayerArenaState>,
    /// The game mode its last 5039 or menu named (CRC).
    selected: Option<u32>,
    /// The mutation difficulty its last activation asked for; `None` for a normal run.
    difficulty: Option<u8>,
    /// A request waits for the director.
    waiting: Option<DirectorWait>,
    /// The instance it may enter.
    reservation: Option<Reservation>,
    /// The move into or out of an instance that waits for its handoff.
    transfer: Option<Transfer>,
    /// `isInArena` and `isQueuedForDungeon` were set in this session: the whole states send them.
    touched: bool,
    /// The player leaves its instance (926 or interaction 74): it is no longer in the arena.
    exiting: bool,
    /// The entrance capital whose menu it opened or that it entered at last
    /// ([`super::dungeon_entrances`]).
    entrance: Option<u64>,
}

impl ArenaPlayer {
    /// Each game mode's CRC and the Unix ns from which the player may queue for it again
    /// (`queueEligibleTimesForGameModes`).
    pub(super) fn queue_eligible(&self) -> &[(u32, u64)] {
        &self.record.queue_eligible
    }

    /// The player may queue for game mode `crc` again from Unix ns `from_ns` on (a leaver's
    /// penalty, [`super::arena_match`]).
    pub(super) fn bar_queue(&mut self, crc: u32, from_ns: u64) {
        self.record.queue_eligible.retain(|(mode, _)| *mode != crc);
        self.record.queue_eligible.push((crc, from_ns));
    }

    /// The CRC of the expedition it waits for or may enter; `None` in no expedition queue.
    pub(super) fn queued_game_mode(&self) -> Option<u32> {
        match &self.reservation {
            Some(reservation) => Some(reservation.crc),
            None if self.waiting.is_some() => self.selected,
            None => None,
        }
    }

    /// Its rank (the highest mutation difficulty open to it) of slot `slot` of the week's
    /// mutated expeditions (`dungeonRanks`); `None` when it has none.
    pub(super) fn rank(&self, slot: usize) -> Option<u8> {
        self.record.ranks.get(slot).copied()
    }

    /// Raises its rank of slot `slot` to `rank` (a smaller rank stays); the slots before it get
    /// rank [`FIRST_RANK`].
    pub(super) fn raise_rank(&mut self, slot: usize, rank: u8) {
        let ranks = &mut self.record.ranks;
        if ranks.len() <= slot {
            ranks.resize(slot + 1, FIRST_RANK);
        }
        if let Some(current) = ranks.get_mut(slot) {
            *current = (*current).max(rank);
        }
        self.touched = true;
    }

    /// The state of a player who arrived with `record`.
    pub(super) fn of(record: PlayerArena) -> Self {
        Self {
            record,
            ..Self::default()
        }
    }

    /// What a save, a join and a handoff keep.
    pub(super) fn carried(&self) -> PlayerArena {
        self.record.clone()
    }

    /// Its way to another sim has started (an instance's entry or exit, [`Transfer`]).
    pub(super) const fn moving_on(&self) -> bool {
        self.transfer.is_some()
    }

    /// Its `isInArena` state: from the 946 on, cleared at the 926 before the level change
    /// ([`Self::state`]).
    pub(super) const fn in_arena(&self) -> bool {
        self.record.stay.is_some() && !self.exiting
    }

    /// The state its client should have; `mode` is the game mode of its reservation or stay.
    fn state(&self, mode: Option<&InstanceMode>) -> PlayerArenaState {
        let record = &self.record;
        let non_zero = |value: u64| (value != 0).then_some(value);
        let counter = |value: u32| (value != 0).then_some(value);
        let solo = mode.is_some_and(|mode| mode.kind == InstanceKind::SoloTrial);
        // Retail: `isInArena` from the 946 on, cleared at the 926 before the level change.
        let in_arena = self.in_arena();
        // Retail: the queued state with the trial's state 3, time and game mode came 7 to 61 ms
        // after each of 84 6776 `Success` answers of 78 ledgers (sweep 2026-12-17), and the 946
        // 0.89 to 6.65 s after it. An early `Success` ([`DIRECTOR_ANSWER_WAIT_MS`]) is queued
        // too: live 2026-12-15, the client got a `Success` with no queued state, cancelled, and
        // sent no 946.
        let trial_time = self
            .reservation
            .as_ref()
            .map(|reservation| reservation.activated_ns)
            .or_else(|| self.waiting.and_then(|wait| wait.answered_ns));
        let queued = trial_time.is_some() && record.stay.is_none();
        let single_player_state = if !solo {
            None
        } else if record.stay.is_some() {
            Some(nw_messages::arena::SINGLE_PLAYER_ENTERED)
        } else if queued {
            Some(nw_messages::arena::SINGLE_PLAYER_ACTIVATED)
        } else {
            None
        };
        PlayerArenaState {
            in_arena: (self.touched || in_arena).then_some(in_arena),
            queued: (self.touched || queued).then_some(queued),
            dungeon_cooldown_since_2000_ns: non_zero(record.dungeon_cooldown_since_2000_ns),
            solo_trial_cooldown_since_2000_ns: non_zero(record.solo_trial_cooldown_since_2000_ns),
            dungeon_ranks: (!record.ranks.is_empty()).then(|| FullList {
                version: Some(ranks_version(&record.ranks)),
                elements: record.ranks.clone(),
            }),
            last_dungeon: record.last_dungeon,
            last_mutated_dungeon: record.last_mutated_dungeon,
            base_entered: counter(record.base_entered),
            mutated_entered: counter(record.mutated_entered),
            group_trials_entered: counter(record.group_trials_entered),
            next_base_refresh_ns: non_zero(record.next_base_refresh_ns),
            next_mutated_refresh_ns: non_zero(record.next_mutated_refresh_ns),
            next_group_trial_refresh_ns: non_zero(record.next_group_trial_refresh_ns),
            mutation_award: record.mutation_award.then_some(true),
            single_player_state,
            single_player_time_ns: single_player_state
                .and(trial_time.or(record.stay.as_ref().map(|stay| stay.activated_ns))),
            game_mode_index: single_player_state.and(mode.map(|mode| mode.game_mode_index)),
        }
    }

    /// The change its client should get now: the children that moved since the last state, or
    /// the whole state the first time (the children with a value, as in retail's first states);
    /// `None` when nothing moved.
    fn change(&mut self, mode: Option<&InstanceMode>) -> Option<PlayerArenaState> {
        let now = self.state(mode);
        let change = match &self.shown {
            // A child that went from set to unset (the trial ended) goes with its end value.
            Some(shown) => cleared_children(shown, &now, now.changes_from(shown)),
            None => now.clone(),
        };
        let first = self.shown.is_none();
        self.shown = Some(now);
        (first || !change.is_empty()).then_some(change)
    }
}

/// The version of the rank list `ranks`. The client keeps the list it has for a list of the same
/// version (Observed for the war board lists, live 2026-11-15). Ranks only rise and slots are
/// only added ([`ArenaPlayer::raise_rank`]), so the sum of the ranks and the slot count rises
/// with each change, on every sim and over every handoff.
fn ranks_version(ranks: &[u8]) -> u64 {
    let rank_sum: u64 = ranks.iter().map(|&rank| u64::from(rank)).sum();
    FIRST_VERSION + ranks.len() as u64 + rank_sum
}

/// `change` with the children that `shown` had and `now` has not, as their end values: the
/// trial state 0, no game mode index and no cooldown (retail's state after a trial's exit).
fn cleared_children(
    shown: &PlayerArenaState,
    now: &PlayerArenaState,
    mut change: PlayerArenaState,
) -> PlayerArenaState {
    if shown.single_player_state.is_some() && now.single_player_state.is_none() {
        change.single_player_state = Some(SINGLE_PLAYER_ENDED);
        change.game_mode_index = Some(NO_INDEX);
    }
    if shown.dungeon_cooldown_since_2000_ns.is_some()
        && now.dungeon_cooldown_since_2000_ns.is_none()
    {
        change.dungeon_cooldown_since_2000_ns = Some(0);
    }
    change
}

/// The instance an instance-role sim runs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InstanceRun {
    instance: Uuid,
    game_mode: String,
    phase: u64,
    members: Vec<Uuid>,
    /// Unix milliseconds when it ends, when its game mode limits it.
    ends_at_ms: Option<u64>,
    /// Sim milliseconds when it opened.
    opened_ms: u64,
    /// Sim milliseconds since its last player left; `None` while one is in it or none came.
    empty_since_ms: Option<u64>,
    /// Whether a player came.
    visited: bool,
    /// The director ended it: its players go back, and the sim is free once they left.
    closing: bool,
    /// Its mutation, from the first player that arrived with one.
    mutation: Option<InstanceMutation>,
    /// The fight of the territory war it runs ([`super::war_fight`]); `None` for every other
    /// instance.
    war: Option<WarFight>,
    /// The catacombs run it runs ([`super::catacombs`]); `None` for every other instance.
    catacomb: Option<CatacombRun>,
    /// The game mode entity of the expedition it runs ([`super::expedition_mode`]); `None` for
    /// every other instance.
    expedition: Option<ExpeditionMode>,
    /// Its respawn points ([`super::dungeon_respawns`]); none outside an expedition level.
    pub(super) respawns: DungeonRespawns,
}

impl InstanceRun {
    /// Its mutation.
    pub(super) const fn mutation(&self) -> Option<&InstanceMutation> {
        self.mutation.as_ref()
    }

    /// Its mutation, to change.
    pub(super) const fn mutation_mut(&mut self) -> Option<&mut InstanceMutation> {
        self.mutation.as_mut()
    }

    /// Sets its mutation.
    pub(super) fn set_mutation(&mut self, mutation: InstanceMutation) {
        self.mutation = Some(mutation);
    }

    /// The fight of the war it runs.
    pub(super) const fn war_fight(&self) -> Option<&WarFight> {
        self.war.as_ref()
    }

    /// The catacombs run it runs.
    pub(super) const fn catacomb(&self) -> Option<&CatacombRun> {
        self.catacomb.as_ref()
    }

    /// The catacombs run it runs, to change.
    pub(super) const fn catacomb_mut(&mut self) -> Option<&mut CatacombRun> {
        self.catacomb.as_mut()
    }

    /// The game mode entity of the expedition it runs.
    pub(super) const fn expedition(&self) -> Option<&ExpeditionMode> {
        self.expedition.as_ref()
    }

    /// The game mode entity of the expedition it runs, to change.
    pub(super) const fn expedition_mut(&mut self) -> Option<&mut ExpeditionMode> {
        self.expedition.as_mut()
    }

    /// Sets the game mode entity of the expedition it runs.
    pub(super) fn set_expedition(&mut self, expedition: ExpeditionMode) {
        self.expedition = Some(expedition);
    }

    /// Takes the fight of its war out, to run it ([`Self::put_war_fight`] puts it back).
    pub(super) fn take_war_fight(&mut self) -> Option<WarFight> {
        self.war.take()
    }

    /// Puts the fight of its war back.
    pub(super) fn put_war_fight(&mut self, fight: WarFight) {
        self.war = Some(fight);
    }

    /// It ends at Unix ms `ends_at_ms` at the latest.
    pub(super) fn end_at(&mut self, ends_at_ms: u64) {
        self.ends_at_ms = Some(
            self.ends_at_ms
                .map_or(ends_at_ms, |end| end.min(ends_at_ms)),
        );
    }
}

impl InstanceRun {
    /// The instance.
    pub(super) const fn id(&self) -> Uuid {
        self.instance
    }

    /// Its game mode id.
    pub(super) fn game_mode(&self) -> &str {
        &self.game_mode
    }

    /// The instance's id.
    pub(super) const fn instance(&self) -> Uuid {
        self.instance
    }

    /// Its phase id.
    pub(super) const fn phase(&self) -> u64 {
        self.phase
    }

    /// Unix ms when it ends, when its game mode limits it.
    pub(super) const fn ends_at_ms(&self) -> Option<u64> {
        self.ends_at_ms
    }
}

/// The level of each map of each game mode of `catalog`, by the mode's CRC and the map's
/// folder (each is built once: its strings live for the rest of the process).
pub(crate) fn instance_levels(catalog: &InstanceCatalog) -> HashMap<(u32, String), LevelSpec> {
    catalog
        .modes()
        .flat_map(|mode| {
            mode.maps().map(|map| {
                (
                    (mode.crc, map.folder.clone()),
                    LevelSpec::instance(&map.folder, &map.map_name, &map.coatlicue_path, map.frame),
                )
            })
        })
        .collect()
}

/// The 6776 response of a refusal of the director (Inferred: the closest
/// `eDungeonActivateResponse`).
const fn response_of(refusal: InstanceRefusal) -> ActivateResponse {
    match refusal {
        InstanceRefusal::NotEnoughMembers => ActivateResponse::NotEnoughMembers,
        InstanceRefusal::TooManyMembers => ActivateResponse::TooManyMembers,
        InstanceRefusal::GroupInOtherInstance => ActivateResponse::GroupAlreadyInDungeon,
        InstanceRefusal::NoInstanceSim => ActivateResponse::EntranceBusy,
        InstanceRefusal::GroupTimeout => ActivateResponse::GroupTimeout,
        InstanceRefusal::OpenFailed => ActivateResponse::EntranceActivationFailure,
    }
}

impl SimWorld {
    /// The header of a call to `number`'s `PlayerArenaComponent`.
    fn arena_header(number: u64) -> FacetHeader {
        FacetHeader::of(PLAYER_ARENA_FACET, number)
    }

    /// The kind of the game mode this instance sim runs; `None` for an open world sim or a mode
    /// the catalog does not hold.
    pub(super) fn instance_kind(&self) -> Option<InstanceKind> {
        self.instance_run
            .as_ref()
            .and_then(|run| self.content.instances.by_id(run.game_mode()))
            .map(|mode| mode.kind)
    }

    /// The level a player arrives in: the framed level of the running war, or the level of the
    /// running instance's game mode on this sim's map (its own frame) on an instance sim, else
    /// the sim's level.
    pub(super) fn arrival_level(&self) -> LevelSpec {
        if let Some(fight) = self.war_fight() {
            return fight.level();
        }
        if let Some(run) = self.catacomb_run() {
            return run.level();
        }
        self.instance_run
            .as_ref()
            .and_then(|run| self.content.instances.by_id(&run.game_mode))
            .and_then(|mode| {
                self.instance_levels
                    .get(&(mode.crc, self.settings.level.folder.to_owned()))
            })
            .copied()
            .unwrap_or(self.settings.level)
    }

    /// The level change of the player of `offer`, which enters this sim's level with the
    /// client-context id `client_context` at `server_time`: into the running instance (its phase),
    /// back to the open world from an instance (the grid cell of the return spot, as retail), or
    /// from the tutorial.
    pub(super) fn entry_level_info(
        &self,
        offer: &HandoffOffer,
        client_context: u8,
        server_time: u64,
    ) -> Result<LevelInfoChangedMsg, getrandom::Error> {
        let level = self.arrival_level();
        if !level.private && offer.progression.arena.stay.is_some() {
            let point = offer.position;
            return Ok(LevelInfoChangedMsg::open_world_at(
                client_context,
                server_time,
                phase_id(level)?,
                [point.x, point.y],
            ));
        }
        Ok(LevelInfoChangedMsg::of_level(
            level,
            client_context,
            server_time,
            self.entry_phase(level)?,
        ))
    }

    /// The phase of a player entering this sim's level: the instance's on an instance sim, else
    /// [`phase_id`].
    pub(super) fn entry_phase(&self, level: LevelSpec) -> Result<u64, getrandom::Error> {
        match &self.instance_run {
            Some(run) => Ok(run.phase),
            None => phase_id(level),
        }
    }

    /// Whether `character` may be in this sim: every character outside an instance sim, and the
    /// members of the instance an instance sim runs.
    pub(super) fn may_enter(&self, character: Uuid) -> bool {
        if !self.instance_sim {
            return true;
        }
        self.instance_run
            .as_ref()
            .is_some_and(|run| run.members.contains(&character))
    }

    /// An arena call of the client of `connection` at `now_ms`.
    pub fn arena_call(&mut self, connection: &ConnectionRef, call: ArenaClientMsg, now_ms: u64) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        match call {
            ArenaClientMsg::RequestRemoteInteract { game_mode, .. } => {
                self.offer_game_mode(entity, game_mode, true);
            }
            ArenaClientMsg::RequestRemoteEnterDungeon { flag, .. } => {
                if let Some(mut player) = self.world.get_mut::<Player>(entity)
                    && player.arena.waiting.is_none()
                    && player.arena.reservation.is_none()
                {
                    player.arena.difficulty = difficulty_of_request(flag);
                }
                self.activate(entity, true);
            }
            ArenaClientMsg::TeleportIntoDungeon { .. } => {
                tracing::debug!(?entity, "teleport into the instance asked (946)");
                if let Some(mut player) = self.world.get_mut::<Player>(entity)
                    && let Some(wait) = &mut player.arena.waiting
                {
                    wait.enter = true;
                    return;
                }
                self.teleport_in(entity, now_ms);
            }
            ArenaClientMsg::ForfeitArena { .. } => self.exit_instance(entity),
        }
    }

    /// The dungeon interactions; `false` for another kind.
    pub(super) fn instance_interaction(
        &mut self,
        entity: Entity,
        number: u64,
        request: InteractionRequest,
        name: &[u8],
    ) -> bool {
        match request.kind {
            // Retail: the 5038 first, the 3743 in the same millisecond.
            kind::OPEN_DUNGEON_MENU => {
                if let Some(crc) = self.entrance_at(request.target_entity) {
                    self.offer_game_mode(entity, crc, false);
                    if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                        player.arena.entrance = Some(request.target_entity);
                    }
                }
                let accepted = gather_answer(number, request, ACCEPTED, name);
                self.send_to(entity, &[accepted]);
            }
            kind::ENTER_DUNGEON => {
                let accepted = gather_answer(number, request, ACCEPTED, name);
                self.send_to(entity, &[accepted]);
                if let Some(crc) = self.entrance_at(request.target_entity) {
                    if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                        player.arena.selected = Some(crc);
                        player.arena.difficulty = None;
                        player.arena.entrance = Some(request.target_entity);
                    }
                    self.activate(entity, false);
                }
            }
            // Retail: the loading screen (3951), then the 3743.
            kind::EXIT_DUNGEON => {
                self.exit_instance(entity);
                let accepted = gather_answer(number, request, ACCEPTED, name);
                self.send_to(entity, &[accepted]);
            }
            _ => return false,
        }
        true
    }

    /// The game mode of the expedition entrance whose capital is the facet entity `entity`.
    fn entrance_at(&self, entity: u64) -> Option<u32> {
        let door = self.content.entrances.get(&entity)?;
        door.mode(self.content.instances.modes())
            .map(|mode| mode.crc)
    }

    /// Whether player `entity` may enter `mode` (from afar when `remote`): the game mode allows
    /// it, the player has the level and the achievement it needs and an item of a class it
    /// needs.
    fn may_activate(&self, entity: Entity, mode: &InstanceMode, remote: bool) -> bool {
        let Some(player) = self.world.get::<Player>(entity) else {
            return false;
        };
        // An arena or an Outpost Rush match is entered by the matchmaking queue only
        // ([`super::queue`]).
        if (remote && !mode.remote_entry) || mode.kind.is_matched() {
            return false;
        }
        // `RequiredLevel` is the character level the client shows: one above the zero-based
        // level of the experience table.
        let level = self
            .content
            .progression
            .level_of(player.experience)
            .saturating_add(SHOWN_LEVEL_OFFSET);
        if mode.required_level.is_some_and(|required| level < required) {
            return false;
        }
        if let Some(achievement) = &mode.entry_achievement
            && !player
                .flow
                .has_achievement(&self.achievement_rules, achievement)
        {
            return false;
        }
        mode.required_item_classes.is_empty()
            || player.gear.as_ref().is_some_and(|gear| {
                gear.carried().iter().any(|item| {
                    self.content
                        .instances
                        .item_has_class(&item.item_id, &mode.required_item_classes)
                })
            })
    }

    /// Answers a 5039 or a dungeon menu: may the player use `crc`'s game mode.
    fn offer_game_mode(&mut self, entity: Entity, crc: u32, remote: bool) {
        self.open_soul_trial(entity, crc);
        let content = std::sync::Arc::clone(&self.content);
        let allowed = content
            .instances
            .by_crc(crc)
            .is_some_and(|mode| self.may_activate(entity, mode, remote));
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if allowed {
            player.arena.selected = Some(crc);
        }
        let answer = ServerMessage::Arena(ArenaServerMsg::RemoteInteractResult {
            header: Self::arena_header(player.number),
            game_mode: crc,
            allowed,
        });
        let connection = player.connection.clone();
        send_now(&mut self.combat_messages, &connection, &[answer]);
    }

    /// Asks the director for the instance of the selected game mode (5037 or interaction 72).
    ///
    /// A press at the door (interaction 72) of the game mode of a held reservation answers the
    /// activation again: the client goes on to its 946 (retail: the 946 came 2.4 s after the
    /// 6776). Live 2026-12-08: mobs hit a player at the `QuestGawain` door in those seconds, no
    /// 946 came, and every later press found the reservation and did nothing until relog.
    fn activate(&mut self, entity: Entity, remote: bool) {
        let content = std::sync::Arc::clone(&self.content);
        let Some(player) = self.world.get::<Player>(entity) else {
            return;
        };
        if player.arena.waiting.is_some() || self.instance_sim {
            return;
        }
        if let Some(reservation) = &player.arena.reservation {
            // The 5037 that comes with the 946 finds the instance given.
            let again = !remote
                && player.arena.transfer.is_none()
                && player.arena.selected == Some(reservation.crc);
            if again {
                let number = player.number;
                self.answer_activation(entity, number, ActivateResponse::Success);
                self.push_arena_change(entity);
            }
            return;
        }
        let Some(mode) = player
            .arena
            .selected
            .and_then(|crc| content.instances.by_crc(crc))
        else {
            return;
        };
        let (number, character, connection) =
            (player.number, player.character, player.connection.clone());
        // The catacombs answer a 5039 (retail: 5038 allowed) but are entered by the queue only.
        if mode.kind.is_queued() || !self.may_activate(entity, mode, remote) {
            self.answer_activation(entity, number, ActivateResponse::EntranceActivationFailure);
            return;
        }
        // A trial group the operator closed (`closed_queues`). Inferred: the client's answer for
        // a mode that does not run now; retail's answer for a closed mode is Unknown.
        if self
            .settings
            .closed_queues
            .holds(mode.kind, content.instances.trial_group(mode.crc))
        {
            self.answer_activation(entity, number, ActivateResponse::ScheduledNotAvailable);
            return;
        }
        let shown_level = content
            .progression
            .level_of(player.experience)
            .saturating_add(SHOWN_LEVEL_OFFSET);
        if let Some(refusal) = player
            .arena
            .difficulty
            .and_then(|difficulty| self.mutation_refusal(player, mode, difficulty, shown_level))
        {
            self.answer_activation(entity, number, refusal);
            return;
        }
        let since_ms = self.last_now_ms;
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.arena.waiting = Some(DirectorWait {
                since_ms,
                ..DirectorWait::default()
            });
        }
        self.instance_requests.push((
            connection,
            InstanceRequest {
                game_mode: mode.id.clone(),
                level: mode.map.folder.clone(),
                requester: character,
                capacity: mode.capacity,
                min_group: mode.min_group,
                timeout_seconds: mode.timeout_seconds,
            },
        ));
    }

    fn answer_activation(&mut self, entity: Entity, number: u64, response: ActivateResponse) {
        let answer = ServerMessage::Arena(ArenaServerMsg::ActivateResult {
            header: Self::arena_header(number),
            response,
        });
        self.send_to(entity, &[answer]);
    }

    /// The activations that waited [`DIRECTOR_ANSWER_WAIT_MS`] for the director at `now_ms`: their
    /// clients get the 6776 `Success` and the queued arena state now, as retail's, and the
    /// player goes in when the director grants the instance ([`SimWorld::instance_reply`]).
    pub(super) fn answer_slow_activations(&mut self, now_ms: u64) {
        let answered_ns = unix_ns(self.server_ms);
        let mut query = self.world.query::<(Entity, &mut Player)>();
        let mut slow = Vec::new();
        for (entity, mut player) in query.iter_mut(&mut self.world) {
            let number = player.number;
            if let Some(wait) = &mut player.arena.waiting
                && wait.answered_ns.is_none()
                && now_ms.saturating_sub(wait.since_ms) >= DIRECTOR_ANSWER_WAIT_MS
            {
                wait.answered_ns = Some(answered_ns);
                player.arena.touched = true;
                slow.push((entity, number));
            }
        }
        for (entity, number) in slow {
            self.answer_activation(entity, number, ActivateResponse::Success);
            self.push_arena_change(entity);
        }
    }

    /// The requests for the director since the last call.
    pub fn take_instance_requests(&mut self) -> Vec<(ConnectionRef, InstanceRequest)> {
        std::mem::take(&mut self.instance_requests)
    }

    /// The director's answer to the request of `connection`'s player; `Err` when it did not
    /// answer.
    pub fn instance_reply(
        &mut self,
        connection: &ConnectionRef,
        reply: Result<InstanceReply, String>,
    ) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        let activated_ns = unix_ns(self.server_ms);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let wait = player.arena.waiting.take().unwrap_or_default();
        let number = player.number;
        let response = match reply {
            Ok(InstanceReply::Granted {
                instance,
                sim,
                phase,
                opened,
                ..
            }) => {
                let Some(crc) = player.arena.selected else {
                    return;
                };
                let mutation_difficulty = player.arena.difficulty;
                player.arena.reservation = Some(Reservation {
                    instance,
                    sim,
                    phase,
                    crc,
                    // The time its client got with an early `Success` stays (retail: the
                    // queued state's time is the one inside, Lost Legacy 135.343 and 138.690 s).
                    activated_ns: wait.answered_ns.unwrap_or(activated_ns),
                    mutation_difficulty,
                    arena: None,
                });
                player.arena.touched = true;
                let entrance = player.arena.entrance;
                if opened {
                    self.entrance_run_started(entity, crc, entrance, instance);
                }
                ActivateResponse::Success
            }
            Ok(InstanceReply::Refused { reason }) => response_of(reason),
            Err(error) => {
                tracing::warn!(player = number, %error, "no instance answer");
                ActivateResponse::EntranceActivationFailure
            }
        };
        // A client that got its `Success` early gets a refusal (Inferred: retail's answer to a
        // later failure is Unknown) and the arena state without the queue.
        if wait.answered_ns.is_none() || response != ActivateResponse::Success {
            self.answer_activation(entity, number, response);
        }
        self.push_arena_change(entity);
        if wait.enter && response == ActivateResponse::Success {
            let now_ms = self.last_now_ms;
            self.teleport_in(entity, now_ms);
        }
    }

    /// The match the director opened for player `entity`: it goes there at once (its client
    /// confirmed the matchmaking login, 5450) at the spot of its seat, both in `arena` (arena
    /// flow study: retail moved the player right after the 5450, with no 946 between). A match
    /// without an arena seat (a random expedition) takes the player to the game mode's own spot.
    ///
    /// Bug, game VM 2026-11-28 and PC: a random expedition match gave every player an arena
    /// seat. In the expedition's instance each player joined an arena match that does not
    /// exist, not the expedition: its participant state named no expedition and the run could
    /// not be played.
    pub(super) fn enter_match(
        &mut self,
        entity: Entity,
        (instance, sim, phase): (Uuid, SimSlot, u64),
        crc: u32,
        arena: Option<(ArenaSeat, Position)>,
        now_ms: u64,
    ) {
        let activated_ns = unix_ns(self.server_ms);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        player.arena.reservation = Some(Reservation {
            instance,
            sim,
            phase,
            crc,
            activated_ns,
            mutation_difficulty: None,
            arena,
        });
        self.teleport_in(entity, now_ms);
    }

    /// 946: the player goes into its reserved instance.
    fn teleport_in(&mut self, entity: Entity, now_ms: u64) {
        let content = std::sync::Arc::clone(&self.content);
        let since_2000_ns = self.server_ms.saturating_mul(NS_PER_MS);
        let now_ns = unix_ns(self.server_ms);
        let clock = content.loot_limits.as_ref().map(|rules| rules.clock);
        let level = self.settings.level.folder.to_owned();
        let Some(position) = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
        else {
            return;
        };
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let Some(reservation) = player.arena.reservation.clone() else {
            return;
        };
        if player.arena.transfer.is_some() {
            return;
        }
        let Some(mode) = content.instances.by_crc(reservation.crc) else {
            return;
        };
        let record = &mut player.arena.record;
        if let Some(clock) = clock {
            refresh(record, clock, now_ns);
        }
        let mutated = reservation.mutation_difficulty.is_some();
        record.last_dungeon_mutated = mutated;
        if mutated {
            record.mutated_entered = record.mutated_entered.saturating_add(1);
            record.last_mutated_dungeon = Some(*reservation.instance.as_bytes());
        }
        match mode.counter {
            _ if mutated => {}
            EntryCounter::BaseDungeon => {
                record.base_entered = record.base_entered.saturating_add(1);
            }
            EntryCounter::GroupTrial => {
                record.group_trials_entered = record.group_trials_entered.saturating_add(1);
            }
            EntryCounter::Uncounted => {}
        }
        let cooldown_ns = mode.cooldown_seconds().saturating_mul(NS_PER_SECOND);
        record.dungeon_cooldown_since_2000_ns = since_2000_ns.saturating_add(cooldown_ns);
        if mode.kind == InstanceKind::SoloTrial {
            record.solo_trial_cooldown_since_2000_ns = since_2000_ns;
        }
        record.last_dungeon = Some(*reservation.instance.as_bytes());
        let stay = InstanceStay {
            instance: reservation.instance,
            game_mode: mode.id.clone(),
            phase: reservation.phase,
            return_level: level,
            return_position: StoredPoint::of(Point::from(position)),
            activated_ns: reservation.activated_ns,
            mutation_difficulty: reservation.mutation_difficulty,
            seat: reservation.arena.map(|(seat, _)| seat),
        };
        let position = reservation.arena.map_or_else(
            || {
                let [x, y, z] = mode
                    .map
                    .teleports
                    .first()
                    .map(|teleport| teleport.position)
                    .unwrap_or_default();
                Position { x, y, z }
            },
            |(_, spot)| spot,
        );
        tracing::info!(
            player = player.number,
            instance = %reservation.instance,
            game_mode = %mode.id,
            now_ms,
            "player enters an instance"
        );
        self.move_into_instance(entity, stay, reservation.sim, position);
    }

    /// Player `entity` goes to the instance of its `stay` on sim `target`, where it appears at
    /// `position`: the loading screen now, the handoff after its empty phasing
    /// ([`Self::instance_transfers`]).
    fn move_into_instance(
        &mut self,
        entity: Entity,
        stay: InstanceStay,
        target: SimSlot,
        position: Position,
    ) {
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        player.arena.record.stay = Some(stay);
        player.arena.transfer = Some(Transfer {
            target: Some(target),
            position,
            phasing_left_ms: None,
        });
        player.arena.touched = true;
        let loading = player.flow.leave();
        let connection = player.connection.clone();
        send_now(&mut self.combat_messages, &connection, &loading);
        self.push_arena_change(entity);
    }

    /// Player `entity` of a war's roster goes to the war's instance `(instance, sim, phase)` and
    /// appears at `arrival` ([`super::war_fight`]); a player in a move or an instance stays.
    pub(super) fn enter_war_instance(
        &mut self,
        entity: Entity,
        (instance, sim, phase): (Uuid, SimSlot, u64),
        arrival: Position,
    ) {
        let level = self.settings.level.folder.to_owned();
        let activated_ns = unix_ns(self.server_ms);
        let Some(position) = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
        else {
            return;
        };
        let Some(player) = self.world.get::<Player>(entity) else {
            return;
        };
        if player.arena.transfer.is_some() || player.arena.record.stay.is_some() {
            return;
        }
        tracing::info!(player = player.number, %instance, "player enters its war instance");
        let stay = InstanceStay {
            instance,
            game_mode: WAR_GAME_MODE.to_owned(),
            phase,
            return_level: level,
            return_position: StoredPoint::of(Point::from(position)),
            activated_ns,
            mutation_difficulty: None,
            seat: None,
        };
        self.move_into_instance(entity, stay, sim, arrival);
        self.join_war_raid(entity);
    }

    /// 926, 3309 or interaction 74: a player in this instance sim goes back to where it entered
    /// from.
    pub(super) fn exit_instance(&mut self, entity: Entity) {
        if !self.instance_sim {
            return;
        }
        let table = self.applied_table.clone();
        let Some(player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if player.arena.transfer.is_some() {
            return;
        }
        let Some(stay) = player.arena.record.stay.clone() else {
            return;
        };
        // The game mode takes back its items (`ItemClassesToRemoveOnExit`).
        self.remove_instance_items(entity);
        self.leave_expedition_mode(entity);
        self.war_exit(entity);
        self.leave_raid(entity);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let position = Position::from(stay.return_position.point());
        let target = table.as_ref().and_then(|table| owner_in(table, position));
        player.arena.transfer = Some(Transfer {
            target,
            position,
            phasing_left_ms: None,
        });
        player.arena.exiting = true;
        let loading = player.flow.leave();
        let connection = player.connection.clone();
        send_now(&mut self.combat_messages, &connection, &loading);
        self.push_arena_change(entity);
    }

    /// The handoffs of the players whose transfer waited long enough after its empty phasing
    /// (as the tutorial exit: retail sends the empty phasing first, the level change after it).
    pub(super) fn instance_transfers(&mut self, now_ms: u64) -> Vec<HandoffStart> {
        let table = self.applied_table.clone();
        let quests = &self.quests;
        let mut query = self
            .world
            .query::<(&mut Player, &Body, &Vitals, Has<super::admin::GodMode>)>();
        let mut starts = Vec::new();
        for (mut player, body, vitals, god_mode) in query.iter_mut(&mut self.world) {
            if player.frozen || now_ms < player.no_handoff_before_ms || vitals.health.is_dead() {
                continue;
            }
            let Some(transfer) = player.arena.transfer.clone() else {
                continue;
            };
            let left_ms = match transfer.phasing_left_ms {
                None => {
                    let left = player.flow.left();
                    let connection = player.connection.clone();
                    send_now(&mut self.combat_messages, &connection, &[left]);
                    if let Some(transfer) = player.arena.transfer.as_mut() {
                        transfer.phasing_left_ms = Some(now_ms);
                    }
                    continue;
                }
                Some(left_ms) => left_ms,
            };
            if now_ms < left_ms.saturating_add(PHASING_BEFORE_HANDOFF_MS) {
                continue;
            }
            // The open-world sim of the return spot, once a table names one.
            let target = transfer.target.clone().or_else(|| {
                table
                    .as_ref()
                    .and_then(|table| owner_in(table, transfer.position))
            });
            let Some(target) = target else {
                continue;
            };
            player.frozen = true;
            let carried = quests_of(quests, now_ms, &player);
            starts.push(HandoffStart {
                target,
                offer: handoff_offer(
                    &player,
                    body,
                    vitals,
                    now_ms,
                    Some(transfer.position),
                    carried,
                    god_mode,
                ),
            });
        }
        starts
    }

    /// Sets the arena state of player `number` that just arrived (a join or a handoff) at
    /// `now_ms`: a new character's refresh times, the end of a stay in an instance that is not
    /// here, the instance it is in; then its whole state goes out.
    pub(super) fn arena_arrived(&mut self, number: u64) {
        let content = std::sync::Arc::clone(&self.content);
        let now_ns = unix_ns(self.server_ms);
        let clock = content.loot_limits.as_ref().map(|rules| rules.clock);
        let here = self.instance_run.as_ref().map(|run| run.instance);
        let instance_sim = self.instance_sim;
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let arena = &mut player.arena;
        if let Some(clock) = clock {
            refresh(&mut arena.record, clock, now_ns);
        }
        let stayed = arena.record.stay.as_ref().map(|stay| stay.instance);
        let from_match = !instance_sim
            && arena
                .record
                .stay
                .as_ref()
                .is_some_and(|stay| stay.seat.is_some());
        match (instance_sim, stayed) {
            // Back from an instance (or it ended): no stay, and a trial's state and cooldown end
            // (retail: both cleared in the first state after every soul trial's exit).
            (false, Some(_)) => {
                let solo = arena.record.stay.as_ref().is_some_and(|stay| {
                    content
                        .instances
                        .by_id(&stay.game_mode)
                        .is_some_and(|mode| mode.kind == InstanceKind::SoloTrial)
                });
                if solo {
                    arena.record.dungeon_cooldown_since_2000_ns = 0;
                }
                arena.record.stay = None;
                arena.reservation = None;
                arena.touched = true;
            }
            (true, Some(stayed)) if Some(stayed) == here => arena.touched = true,
            _ => {}
        }
        arena.transfer = None;
        arena.exiting = false;
        let stay = arena
            .record
            .stay
            .clone()
            .filter(|stay| instance_sim && Some(stay.instance) == here);
        if let Some(run) = self.instance_run.as_mut() {
            run.visited = true;
            run.empty_since_ms = None;
        }
        if let Some(stay) = stay {
            self.adopt_mutation(&stay, number);
            if let Some(seat) = stay.seat {
                self.join_arena_match(entity, seat);
                self.join_match_raid(entity);
            } else {
                self.join_run_raid(entity);
                self.join_expedition_mode(entity);
            }
            self.war_arrived(entity);
        }
        if !instance_sim {
            self.queue_arrived(entity, number, from_match);
        }
        self.push_arena_change(entity);
    }

    /// The instance `instance` ended: a player who holds a reservation of it and did not go in
    /// loses it, so its next activation asks the director again.
    pub(super) fn reservations_ended(&mut self, instance: Uuid) {
        let mut query = self.world.query::<(Entity, &mut Player)>();
        let ended: Vec<Entity> = query
            .iter_mut(&mut self.world)
            .filter_map(|(entity, mut player)| {
                let arena = &mut player.arena;
                let held = arena.transfer.is_none()
                    && arena.record.stay.is_none()
                    && arena
                        .reservation
                        .as_ref()
                        .is_some_and(|reservation| reservation.instance == instance);
                held.then(|| {
                    arena.reservation = None;
                    entity
                })
            })
            .collect();
        for entity in ended {
            self.push_arena_change(entity);
        }
    }

    /// Puts the change of `entity`'s arena state in its next bundle.
    pub(super) fn push_arena_change(&mut self, entity: Entity) {
        let content = std::sync::Arc::clone(&self.content);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let mode = match (&player.arena.reservation, &player.arena.record.stay) {
            (_, Some(stay)) => content.instances.by_id(&stay.game_mode),
            (Some(reservation), None) => content.instances.by_crc(reservation.crc),
            (None, None) => player
                .arena
                .queued_game_mode()
                .and_then(|crc| content.instances.by_crc(crc)),
        };
        let Some(change) = player.arena.change(mode) else {
            return;
        };
        match change.member() {
            Ok(member) => player.extra_members.push(member),
            Err(error) => tracing::warn!(player = player.number, %error, "arena state not sent"),
        }
    }

    /// Runs the instance `instance` of `game_mode` (the director's opening).
    pub fn open_instance(
        &mut self,
        instance: Uuid,
        game_mode: &str,
        phase: u64,
        members: Vec<Uuid>,
        ends_at_ms: Option<u64>,
        now_ms: u64,
    ) -> InstanceOpened {
        if !self.instance_sim {
            return InstanceOpened::Refused {
                reason: "this sim has no instance role".to_owned(),
            };
        }
        if let Some(run) = &self.instance_run
            && run.instance != instance
        {
            return InstanceOpened::Refused {
                reason: format!("this sim runs instance {}", run.instance),
            };
        }
        let Some(mode) = self.content.instances.by_id(game_mode) else {
            return InstanceOpened::Refused {
                reason: format!("unknown game mode {game_mode}"),
            };
        };
        if mode.map_of(self.settings.level.folder).is_none() {
            return InstanceOpened::Refused {
                reason: format!("game mode {game_mode} is not on this level"),
            };
        }
        let level = self
            .instance_levels
            .get(&(mode.crc, self.settings.level.folder.to_owned()))
            .copied()
            .unwrap_or(self.settings.level);
        let catacomb = open_run(&self.content, mode, level, instance);
        if mode.generated && catacomb.is_none() {
            return InstanceOpened::Refused {
                reason: format!("game mode {game_mode} has no layout"),
            };
        }
        let respawns = self.respawns_of(mode, instance);
        self.end_instance_run();
        self.instance_run = Some(InstanceRun {
            instance,
            game_mode: game_mode.to_owned(),
            phase,
            members,
            ends_at_ms,
            opened_ms: now_ms,
            empty_since_ms: None,
            visited: false,
            closing: false,
            mutation: None,
            war: None,
            catacomb,
            expedition: None,
            respawns,
        });
        self.spawn_instance_mobs(true);
        self.place_catacomb_tiles();
        self.place_expedition_mode();
        tracing::info!(%instance, game_mode, "instance opened");
        InstanceOpened::Opened
    }

    /// The frame (x, y, width, height) whose spawns the running instance owns: the fort's frame
    /// of a war, or the `WorldBounds` of a matched map that is a part of the open world level
    /// (the Outpost Rush island, Observed: only the island's own mobs, the `OR_` point spawns of
    /// its layout, were in the retail island matches, `OPR---ISLAND-2` and `OPR_TEST3`); `None`
    /// for an instance whose level is its own, and with no instance.
    pub(super) fn instance_frame(&self) -> Option<[f32; 4]> {
        if let Some(fight) = self.war_fight() {
            return Some(fight.fort().frame);
        }
        let open_world = nw_messages::level_info::OPEN_WORLD_LEVEL.folder;
        if self.settings.level.folder != open_world {
            return None;
        }
        let run = self.instance_run.as_ref()?;
        let mode = self.content.instances.by_id(&run.game_mode)?;
        mode.map_of(open_world).map(|map| map.frame)
    }

    /// Spawns the mobs whose spawns the running instance owns ([`Self::instance_frame`]) and
    /// removes the others; `fresh` first removes every mob (a new instance: its mobs spawn
    /// again).
    pub(super) fn spawn_instance_mobs(&mut self, fresh: bool) {
        if fresh {
            self.mob_changes.add(self.mobs.set_cells(|_| false));
        }
        let frame = self.instance_frame();
        self.mob_changes.add(
            self.mobs
                .set_cells(|at| frame.is_none_or(|frame| frame_holds(frame, at.x, at.y))),
        );
        self.recheck_timed_spawns();
    }

    /// Frees this sim of its instance: the tile entities of a catacombs run and the game mode
    /// entity of an expedition go away.
    fn end_instance_run(&mut self) {
        let Some(mut run) = self.instance_run.take() else {
            return;
        };
        if let Some(catacomb) = run.catacomb_mut() {
            self.remove_catacomb_tiles(catacomb);
        }
        if let Some(expedition) = run.expedition() {
            self.stations.remove_camp(expedition.entity());
        }
    }

    /// Runs the instance `instance` of the territory war `war` (the director's opening): the
    /// open world level cut to the frame of the war's fort, with only the mobs whose spawns lie
    /// in the frame ([`super::war_fight`]).
    pub fn open_war_instance(
        &mut self,
        instance: Uuid,
        phase: u64,
        (members, ends_at_ms): (Vec<Uuid>, Option<u64>),
        war: WarInstance,
        now_ms: u64,
    ) -> InstanceOpened {
        if !self.instance_sim {
            return InstanceOpened::Refused {
                reason: "this sim has no instance role".to_owned(),
            };
        }
        if let Some(run) = &self.instance_run
            && run.instance != instance
        {
            return InstanceOpened::Refused {
                reason: format!("this sim runs instance {}", run.instance),
            };
        }
        let content = std::sync::Arc::clone(&self.content);
        let (Some(fort), Some(level)) = (
            content.war_forts.fort(war.territory),
            self.war_levels.get(&war.territory).copied(),
        ) else {
            return InstanceOpened::Refused {
                reason: format!("no capture shows the fort of territory {}", war.territory),
            };
        };
        if self.settings.level.folder != nw_messages::level_info::OPEN_WORLD_LEVEL.folder {
            return InstanceOpened::Refused {
                reason: "a war instance runs on the open world level".to_owned(),
            };
        }
        let fight = WarFight::new(war, fort.clone(), level);
        self.mob_changes.add(self.mobs.set_cells(|_| false));
        self.mob_changes
            .add(self.mobs.set_cells(|at| fight.frames(at.x, at.y)));
        self.recheck_timed_spawns();
        self.instance_run = Some(InstanceRun {
            instance,
            game_mode: WAR_GAME_MODE.to_owned(),
            phase,
            members,
            ends_at_ms,
            opened_ms: now_ms,
            empty_since_ms: None,
            visited: false,
            closing: false,
            mutation: None,
            war: Some(fight),
            catacomb: None,
            expedition: None,
            respawns: DungeonRespawns::default(),
        });
        tracing::info!(%instance, war = %war.war, territory = war.territory, "war instance opened");
        InstanceOpened::Opened
    }

    /// `character` joined the group after the opening and may enter.
    pub fn add_instance_member(&mut self, instance: Uuid, character: Uuid) {
        if let Some(run) = self.instance_run.as_mut()
            && run.instance == instance
            && !run.members.contains(&character)
        {
            run.members.push(character);
        }
    }

    /// Ends the instance `instance`: every player in it goes back; the sim is free once the
    /// last one left.
    pub fn close_instance(&mut self, instance: Uuid) {
        if self
            .instance_run
            .as_ref()
            .is_none_or(|run| run.instance != instance)
        {
            return;
        }
        let players: Vec<Entity> = self.by_connection.values().copied().collect();
        for entity in &players {
            self.exit_instance(*entity);
        }
        if players.is_empty() {
            tracing::info!(%instance, "instance closed");
            self.end_instance_run();
        } else if let Some(run) = self.instance_run.as_mut() {
            // No one may come in again; the last exit frees the sim.
            run.members.clear();
            run.closing = true;
        }
    }

    /// The instance part of the heartbeat at sim time `now_ms`; `None` without the instance role.
    pub fn instance_beat(&mut self, now_ms: u64) -> Option<InstanceBeat> {
        if !self.instance_sim {
            return None;
        }
        // Its game mode's time is over: it ends here too, with or without the director.
        let unix_ms = unix_ns(self.server_ms) / NS_PER_MS;
        let ended = self
            .instance_run
            .as_ref()
            .filter(|run| !run.closing && run.ends_at_ms.is_some_and(|end| unix_ms >= end))
            .map(|run| run.instance);
        if let Some(instance) = ended {
            self.close_instance(instance);
        }
        // Mobs that spawned or respawned since the last beat get the instance's mutation.
        self.mutate_live_mobs();
        let players = u32::try_from(self.by_connection.len()).unwrap_or(u32::MAX);
        // A free instance sim still reports its role.
        let Some(run) = self.instance_run.as_mut() else {
            return Some(InstanceBeat { running: None });
        };
        if players == 0 && run.visited && run.empty_since_ms.is_none() {
            run.empty_since_ms = Some(now_ms);
        }
        // Closed and empty: free again.
        if players == 0 && run.closing {
            tracing::info!(instance = %run.instance, "instance closed");
            self.end_instance_run();
            return Some(InstanceBeat { running: None });
        }
        let war = run.war.as_ref().map(WarFight::war);
        // A war's capacity is its roster.
        let capacity = match war {
            Some(_) => u32::try_from(run.members.len()).unwrap_or(u32::MAX),
            None => self
                .content
                .instances
                .by_id(&run.game_mode)
                .map_or(0, |mode| mode.capacity),
        };
        Some(InstanceBeat {
            running: Some(RunningInstance {
                instance: run.instance,
                game_mode: run.game_mode.clone(),
                members: run.members.clone(),
                players,
                empty_for_ms: run.empty_since_ms.map(|since| now_ms.saturating_sub(since)),
                open_for_ms: now_ms.saturating_sub(run.opened_ms),
                phase: run.phase,
                capacity,
                ends_at_ms: run.ends_at_ms,
                war,
            }),
        })
    }

    /// Removes the items of player `entity` whose class the game mode of its stay takes back at
    /// the exit (`ItemClassesToRemoveOnExit`, `DungeonItem` for every expedition).
    pub(super) fn remove_instance_items(&mut self, entity: Entity) {
        let content = std::sync::Arc::clone(&self.content);
        let time_ns = unix_ns(self.server_ms);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let Some(mode) = player
            .arena
            .record
            .stay
            .as_ref()
            .and_then(|stay| content.instances.by_id(&stay.game_mode))
        else {
            return;
        };
        let Some(gear) = player.gear.as_mut() else {
            return;
        };
        let removed: Vec<String> = gear
            .carried()
            .into_iter()
            .map(|item| item.item_id)
            .filter(|item| {
                content
                    .instances
                    .item_has_class(item, &mode.items_removed_on_exit)
            })
            .collect();
        for item in removed {
            gear.remove(&item, time_ns, ItemReason::Instance);
        }
    }
}

/// Starts the counters of `record` again at their refresh times, at Unix nanosecond `now_ns`:
/// the base dungeon and group trial counts each day, the mutated count each week, at the
/// server's resets (retail refresh times: daily ones on every weekday at the reset hour, the
/// mutated one on the weekly reset day; a new character gets the three times at once).
fn refresh(record: &mut PlayerArena, clock: nw_content::resets::ResetClock, now_ns: u64) {
    if now_ns >= record.next_base_refresh_ns {
        if record.next_base_refresh_ns != 0 {
            record.base_entered = 0;
        }
        record.next_base_refresh_ns = clock.end_ns(ResetCycle::Daily, now_ns);
    }
    if now_ns >= record.next_mutated_refresh_ns {
        if record.next_mutated_refresh_ns != 0 {
            record.mutated_entered = 0;
        }
        record.next_mutated_refresh_ns = clock.end_ns(ResetCycle::Weekly, now_ns);
    }
    if now_ns >= record.next_group_trial_refresh_ns {
        if record.next_group_trial_refresh_ns != 0 {
            record.group_trials_entered = 0;
        }
        record.next_group_trial_refresh_ns = clock.end_ns(ResetCycle::Daily, now_ns);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use nw_content::instances::{InstanceMap, Teleport};
    use nw_content::resets::{ResetClock, ServerRegion};

    use super::*;

    /// The CRC of every test mode: the state and the entrances do not read it.
    const TEST_CRC: u32 = 7;

    pub(in crate::world) fn mode(id: &str, map_name: &str, kind: InstanceKind) -> InstanceMode {
        InstanceMode {
            id: id.to_owned(),
            crc: TEST_CRC,
            kind,
            map: InstanceMap {
                folder: map_name.to_lowercase(),
                map_name: map_name.to_owned(),
                coatlicue_path: format!("coatlicue/{map_name}"),
                frame: [0.0, 0.0, 1.0, 1.0],
                teleports: vec![Teleport {
                    position: [1.0, 2.0, 3.0],
                    yaw_deg: 0.0,
                }],
                formation: Vec::new(),
                map_crc: TEST_CRC,
            },
            capacity: 5,
            min_group: 3,
            required_level: None,
            remote_entry: true,
            respawns: true,
            mutable: false,
            timeout_seconds: None,
            victory_delay_seconds: None,
            items_removed_on_exit: Vec::new(),
            required_item_classes: Vec::new(),
            entry_achievement: None,
            loot_tags: Vec::new(),
            container_level: None,
            counter: EntryCounter::BaseDungeon,
            game_mode_index: NO_INDEX,
            generated: false,
            rotation: Vec::new(),
            rotation_span_seconds: None,
        }
    }

    fn clock() -> ResetClock {
        ResetClock {
            region: ServerRegion::EuCentral,
        }
    }

    /// Thursday 2026-10-22 12:00:00.25 UTC, Unix nanoseconds.
    const NOW_NS: u64 = 1_792_670_400_250_000_000;
    /// Friday 2026-10-23 03:00 UTC, Unix seconds.
    const NEXT_DAILY_S: u64 = 1_792_724_400;
    /// Tuesday 2026-10-27 04:00 UTC (05:00 CET: European summer time ended on 2026-10-25),
    /// Unix seconds.
    const NEXT_WEEKLY_S: u64 = 1_793_073_600;

    #[test]
    fn each_rank_change_sends_a_newer_rank_list() {
        const SLOT: usize = 2;
        let version = |arena: &mut ArenaPlayer| {
            arena
                .change(None)
                .and_then(|state| state.dungeon_ranks)
                .and_then(|ranks| ranks.version)
        };
        let mut arena = ArenaPlayer::default();
        arena.raise_rank(SLOT, FIRST_RANK);
        let first = version(&mut arena).expect("the first ranks");
        arena.raise_rank(SLOT, FIRST_RANK + 1);
        let raised = version(&mut arena).expect("the raised ranks");
        assert!(
            raised > first,
            "the client keeps a list of the same version"
        );
        arena.raise_rank(SLOT + 1, FIRST_RANK);
        let last = version(&mut arena).expect("a new slot");
        assert!(last > raised);
        let mut taken = ArenaPlayer::of(arena.carried());
        assert_eq!(
            version(&mut taken),
            Some(last),
            "the next sim's list is as new as the last one sent, never older"
        );
    }

    #[test]
    fn a_new_record_gets_its_refresh_times_and_an_old_one_starts_again() {
        let mut record = PlayerArena::default();
        refresh(&mut record, clock(), NOW_NS);
        let sub_second = NOW_NS % NS_PER_SECOND;
        assert_eq!(
            record.next_base_refresh_ns,
            NEXT_DAILY_S * NS_PER_SECOND + sub_second
        );
        assert_eq!(
            record.next_group_trial_refresh_ns,
            record.next_base_refresh_ns
        );
        assert_eq!(
            record.next_mutated_refresh_ns,
            NEXT_WEEKLY_S * NS_PER_SECOND + sub_second
        );
        record.base_entered = 2;
        record.group_trials_entered = 1;
        refresh(&mut record, clock(), NOW_NS + NS_PER_SECOND);
        assert_eq!(record.base_entered, 2, "before the refresh");
        refresh(
            &mut record,
            clock(),
            NEXT_DAILY_S * NS_PER_SECOND + sub_second,
        );
        assert_eq!((record.base_entered, record.group_trials_entered), (0, 0));
    }

    #[test]
    fn the_state_follows_the_activation_the_teleport_and_the_exit() {
        let trial = mode(
            "TrialSeason04Q06",
            "NW_Trial_Season_04_DeviceRoom",
            InstanceKind::SoloTrial,
        );
        let trial = InstanceMode {
            game_mode_index: 48,
            ..trial
        };
        let mut arena = ArenaPlayer::default();
        refresh(&mut arena.record, clock(), NOW_NS);
        // The first state: the three refresh times only (retail newchar).
        let first = arena.change(None).expect("first");
        assert!(first.in_arena.is_none() && first.queued.is_none());
        assert!(first.next_base_refresh_ns.is_some());
        assert!(arena.change(None).is_none(), "nothing moved");
        // Activated: queued with the trial's state 3, time and index.
        arena.reservation = Some(Reservation {
            instance: Uuid::from_u128(7),
            sim: SimSlot {
                id: nw_bus::BusId::try_from("inst-1".to_owned()).expect("id"),
                generation: 1,
            },
            phase: 9,
            crc: trial.crc,
            activated_ns: NOW_NS,
            mutation_difficulty: None,
            arena: None,
        });
        arena.touched = true;
        let queued = arena.change(Some(&trial)).expect("queued");
        assert_eq!(queued.queued, Some(true));
        assert_eq!(queued.in_arena, Some(false));
        assert_eq!(
            queued.single_player_state,
            Some(nw_messages::arena::SINGLE_PLAYER_ACTIVATED)
        );
        assert_eq!(queued.game_mode_index, Some(48));
        assert_eq!(queued.single_player_time_ns, Some(NOW_NS));
        // Inside: in arena, not queued, state 4.
        arena.record.stay = Some(InstanceStay {
            instance: Uuid::from_u128(7),
            game_mode: trial.id.clone(),
            phase: 9,
            return_level: "newworld_vitaeeterna".to_owned(),
            return_position: StoredPoint::default(),
            activated_ns: NOW_NS,
            mutation_difficulty: None,
            seat: None,
        });
        arena.record.dungeon_cooldown_since_2000_ns = 5;
        let inside = arena.change(Some(&trial)).expect("inside");
        assert_eq!((inside.in_arena, inside.queued), (Some(true), Some(false)));
        assert_eq!(
            inside.single_player_state,
            Some(nw_messages::arena::SINGLE_PLAYER_ENTERED)
        );
        assert_eq!(inside.dungeon_cooldown_since_2000_ns, Some(5));
        // Back in the open world: not in arena, the trial ends with state 0 and no index, the
        // cooldown is cleared.
        arena.record.stay = None;
        arena.reservation = None;
        arena.record.dungeon_cooldown_since_2000_ns = 0;
        let out = arena.change(None).expect("out");
        assert_eq!(out.in_arena, Some(false));
        assert_eq!(out.single_player_state, Some(SINGLE_PLAYER_ENDED));
        assert_eq!(out.game_mode_index, Some(NO_INDEX));
        assert_eq!(out.dungeon_cooldown_since_2000_ns, Some(0));
    }

    #[test]
    fn refusals_answer_with_the_closest_response() {
        assert_eq!(
            response_of(InstanceRefusal::NotEnoughMembers),
            ActivateResponse::NotEnoughMembers
        );
        assert_eq!(
            response_of(InstanceRefusal::GroupInOtherInstance),
            ActivateResponse::GroupAlreadyInDungeon
        );
        assert_eq!(
            response_of(InstanceRefusal::NoInstanceSim),
            ActivateResponse::EntranceBusy
        );
    }

    /// Only the instance sim of an expedition keeps its dead world mobs dead; the open map and a
    /// trial's sim keep the respawn.
    #[test]
    fn only_an_expedition_instance_sim_keeps_its_dead_world_mobs_dead() {
        let own_crc = |mode: InstanceMode| InstanceMode {
            crc: nw_formats::objectstream::lowercase_crc32(&mode.id),
            ..mode
        };
        let catalog = InstanceCatalog::build([
            own_crc(mode(
                "ExpeditionMode",
                "ExpeditionMap",
                InstanceKind::Expedition,
            )),
            own_crc(mode("TrialMode", "TrialMap", InstanceKind::RaidTrial)),
        ]);
        let mut config = crate::config::tests::committed();
        assert!(config.world_mobs_respawn(&catalog), "the open map");
        config.role = crate::config::SimRole::Instance;
        config.level = "expeditionmap".to_owned();
        assert!(!config.world_mobs_respawn(&catalog), "an expedition");
        config.level = "trialmap".to_owned();
        assert!(config.world_mobs_respawn(&catalog), "a trial");
    }

    /// The solo trial of the end-to-end test: one player, its level and teleport spot.
    pub(in crate::world) fn trial() -> InstanceMode {
        InstanceMode {
            capacity: 1,
            min_group: 0,
            counter: EntryCounter::Uncounted,
            game_mode_index: TRIAL_INDEX,
            ..mode(
                "TrialSeason04Q06",
                "NW_Trial_Season_04_DeviceRoom",
                InstanceKind::SoloTrial,
            )
        }
    }

    /// The captured index of the trial.
    const TRIAL_INDEX: u8 = 48;
    /// The test instance's phase.
    const PHASE: u64 = 0x8b2c_bbb8_6aa9_8fd9;
    /// Where the player stands in the open world.
    const ENTRY_X: f32 = 100.0;

    fn content() -> std::sync::Arc<crate::player_content::PlayerContent> {
        std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([trial()]),
            ..crate::player_content::PlayerContent::default()
        })
    }

    fn arena_messages(world: &mut SimWorld, now: u64) -> Vec<ServerMessage> {
        let out = crate::world::tests::tick(world, now);
        crate::world::tests::messages_to(&out.messages, PLAYER)
    }

    const PLAYER: u64 = 41;

    #[test]
    fn a_player_goes_into_a_solo_trial_and_back_by_the_handoff_path() {
        trial_round_trip(|inside, who, header| {
            inside.arena_call(
                who,
                ArenaClientMsg::ForfeitArena { header, flag: 0 },
                crate::world::tests::NOW,
            );
        });
    }

    /// Retail `M1-TEMPEST-HEART` and `CATACOMBS2`: a 3309 leaves the instance as a 926 does (the
    /// loading screen, then the open world level).
    #[test]
    fn a_game_mode_leave_takes_the_player_out_of_its_instance() {
        trial_round_trip(|inside, who, header| {
            inside.game_mode_call(
                who,
                nw_messages::GameModeClientMsg::LeaveGameMode {
                    header,
                    first: [1; nw_messages::RAW_ID_LEN],
                    second: [2; nw_messages::RAW_ID_LEN],
                },
            );
        });
    }

    /// A game master's instance exit (the admin page) takes the player out as its own exit does.
    #[test]
    fn an_admin_exit_takes_the_player_out_of_its_instance() {
        trial_round_trip(|inside, _, _| {
            assert_eq!(
                inside.admin_action(
                    &nw_bus::AdminAction::ExitInstance { entity: PLAYER },
                    crate::world::tests::NOW,
                ),
                nw_bus::AdminReply::Done
            );
        });
    }

    /// A player goes into a solo trial and back by the handoff path; `exit` makes it leave the
    /// instance.
    fn trial_round_trip(exit: impl Fn(&mut SimWorld, &ConnectionRef, FacetHeader)) {
        use crate::world::tests::{NOW, SERVER_TIME, connection, join, table, world_with_spawns};

        let header = SimWorld::arena_header(PLAYER);
        let mode = trial();
        // The open world.
        let mut open = world_with_spawns(Vec::new());
        open.content = content();
        join(&mut open, PLAYER, ENTRY_X);
        let who = connection(PLAYER);
        open.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteInteract {
                header,
                game_mode: mode.crc,
            },
            NOW,
        );
        assert!(
            arena_messages(&mut open, NOW).contains(&ServerMessage::Arena(
                ArenaServerMsg::RemoteInteractResult {
                    header,
                    game_mode: mode.crc,
                    allowed: true,
                }
            ))
        );
        open.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteEnterDungeon { header, flag: 0 },
            NOW,
        );
        let requests = open.take_instance_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1.game_mode, mode.id);
        assert_eq!(requests[0].1.capacity, 1);
        let instance = Uuid::from_u128(7);
        let entity = open.player_by_number(PLAYER).expect("player");
        let character = open.world.get::<Player>(entity).expect("player").character;
        open.instance_reply(
            &who,
            Ok(InstanceReply::Granted {
                instance,
                sim: crate::world::tests::slot("inst-1"),
                phase: PHASE,
                members: vec![character],
                opened: true,
            }),
        );
        assert!(
            arena_messages(&mut open, NOW).contains(&ServerMessage::Arena(
                ArenaServerMsg::ActivateResult {
                    header,
                    response: ActivateResponse::Success,
                }
            ))
        );
        // The 946: the loading screen, then the empty phasing, then the handoff.
        open.arena_call(&who, ArenaClientMsg::TeleportIntoDungeon { header }, NOW);
        let first = crate::world::tests::tick(&mut open, NOW + 1);
        assert!(first.handoffs.is_empty(), "the empty phasing goes first");
        let later = crate::world::tests::tick(&mut open, NOW + 1 + PHASING_BEFORE_HANDOFF_MS);
        assert_eq!(later.handoffs.len(), 1);
        let start = later.handoffs[0].clone();
        assert_eq!(start.target, crate::world::tests::slot("inst-1"));
        assert!(start.offer.enter_level);
        assert_eq!(
            start.offer.position,
            Point {
                x: 1.0,
                y: 2.0,
                z: 3.0
            }
        );
        let stay = start.offer.progression.arena.stay.clone().expect("stay");
        assert_eq!((stay.instance, stay.phase), (instance, PHASE));
        assert_eq!(stay.return_position.point().x, ENTRY_X);
        assert_ne!(
            start
                .offer
                .progression
                .arena
                .solo_trial_cooldown_since_2000_ns,
            0
        );
        assert_eq!(
            open.handoff_done(
                &who,
                Some(&start.target.id),
                NOW + 2 + PHASING_BEFORE_HANDOFF_MS
            ),
            super::super::HandoffEnd::Moved
        );
        // The instance sim.
        let map = &mode.map;
        let mut settings = crate::world::tests::settings(MANY_PLAYERS, MANY_PLAYERS as u32);
        settings.instance_role = true;
        settings.level =
            LevelSpec::instance(&map.folder, &map.map_name, &map.coatlicue_path, map.frame);
        let mut inside = SimWorld::new(
            settings,
            crate::login::WorldIds::random(0).expect("ids"),
            std::sync::Arc::new(nw_sim_core::test_support::NoGround),
            crate::world::tests::slot("inst-1"),
            crate::combat::tests::test_combat(),
            content(),
        );
        assert_eq!(
            inside.open_instance(instance, &mode.id, PHASE, vec![character], None, NOW),
            InstanceOpened::Opened
        );
        let level_change = inside
            .take(&start.offer, NOW, SERVER_TIME)
            .expect("take")
            .expect("level change");
        let level_info = level_change
            .envelopes
            .iter()
            .map(|bytes| nw_reflect::Envelope::decode(bytes).expect("envelope"))
            .find(|envelope| {
                envelope.type_index() == Some(nw_messages::LEVEL_INFO_CHANGED_MSG_TYPE_INDEX)
            })
            .expect("level info");
        let body = &level_info.body;
        assert_eq!(&body[1..1 + map.map_name.len()], map.map_name.as_bytes());
        assert!(
            body.windows(8).any(|window| window == PHASE.to_be_bytes()),
            "the instance phase"
        );
        let beat = inside.instance_beat(NOW).expect("instance role");
        let running = beat.running.expect("running");
        assert_eq!((running.instance, running.players), (instance, 1));
        // The exit: back to the open-world sim of the return spot.
        inside.set_table(&table(&["sim-a"])).expect("table");
        exit(&mut inside, &who, header);
        // After the taker's retry wait of the handoff that brought the player in.
        let exit_ms = NOW + AFTER_RETRY_MS;
        assert!(
            crate::world::tests::tick(&mut inside, exit_ms)
                .handoffs
                .is_empty()
        );
        let back = crate::world::tests::tick(&mut inside, exit_ms + PHASING_BEFORE_HANDOFF_MS);
        assert_eq!(back.handoffs.len(), 1);
        let home = back.handoffs[0].clone();
        assert_eq!(home.target, crate::world::tests::slot("sim-a"));
        assert_eq!(home.offer.position.x, ENTRY_X);
        // The open world takes it back with its grid cell and no stay.
        let returned = open
            .take(&home.offer, exit_ms + AFTER_RETRY_MS, SERVER_TIME)
            .expect("take back")
            .expect("level change");
        let level_info = returned
            .envelopes
            .iter()
            .map(|bytes| nw_reflect::Envelope::decode(bytes).expect("envelope"))
            .find_map(|envelope| match ServerMessage::from_envelope(&envelope) {
                Some(Ok(ServerMessage::LevelInfoChanged(level_info))) => Some(level_info),
                _ => None,
            })
            .expect("open world level info");
        assert_eq!(level_info.phasing.len(), 1);
        let entity = open.player_by_number(PLAYER).expect("player");
        let player = open.world.get::<Player>(entity).expect("player");
        assert!(player.arena.carried().stay.is_none());
    }

    /// Players a test sim takes.
    const MANY_PLAYERS: usize = 10;
    /// Past the retry wait of a taken handoff in the test settings.
    const AFTER_RETRY_MS: u64 = 60_000;

    /// The facet entity of the test trial's door.
    const DOOR: u64 = 0x0a81_3ad3_d0ab_769b;
    /// The test instance of the door tests.
    const DOOR_INSTANCE: Uuid = Uuid::from_u128(9);

    /// An open world whose level has the test trial's door, with the player in it.
    fn world_with_door() -> SimWorld {
        let mut open = crate::world::tests::world_with_spawns(Vec::new());
        open.content = std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([trial()]),
            entrances: HashMap::from([(
                DOOR,
                nw_content::dungeon_entrances::EntranceDoor {
                    slice: "Dungeon/Entrance/DungeonEntrance_Trial".to_owned(),
                    area_mode: Some(trial().id),
                },
            )]),
            ..crate::player_content::PlayerContent::default()
        });
        crate::world::tests::join(&mut open, PLAYER, ENTRY_X);
        open
    }

    /// The player presses `Enter` at the door (interaction 72).
    fn press_enter(open: &mut SimWorld) {
        let entity = open.player_by_number(PLAYER).expect("player");
        let request = InteractionRequest {
            target: [0; nw_messages::RAW_ID_LEN],
            target_entity: DOOR,
            interaction: 1,
            kind: kind::ENTER_DUNGEON,
            gatherable: None,
        };
        assert!(open.instance_interaction(entity, PLAYER, request, b""));
    }

    /// The director grants the door's instance to the player.
    fn grant(open: &mut SimWorld) {
        let entity = open.player_by_number(PLAYER).expect("player");
        let character = open.world.get::<Player>(entity).expect("player").character;
        open.instance_reply(
            &crate::world::tests::connection(PLAYER),
            Ok(InstanceReply::Granted {
                instance: DOOR_INSTANCE,
                sim: crate::world::tests::slot("inst-1"),
                phase: PHASE,
                members: vec![character],
                opened: true,
            }),
        );
    }

    fn activated(messages: &[ServerMessage]) -> bool {
        messages.contains(&ServerMessage::Arena(ArenaServerMsg::ActivateResult {
            header: SimWorld::arena_header(PLAYER),
            response: ActivateResponse::Success,
        }))
    }

    /// Live 2026-12-08 (`QuestGawain`): the player was granted its trial but no 946 came (mobs
    /// hit it in the seconds before the teleport), and every later press did nothing. A press
    /// at the door of a held reservation answers the activation again, with no new request,
    /// and the 946 that follows takes the player in.
    #[test]
    fn a_second_press_at_the_door_of_a_held_trial_answers_again_and_the_946_enters() {
        use crate::world::tests::NOW;
        let mut open = world_with_door();
        press_enter(&mut open);
        assert_eq!(open.take_instance_requests().len(), 1);
        grant(&mut open);
        assert!(activated(&arena_messages(&mut open, NOW)));
        // No 946: the client cancelled its teleport. The next press answers again.
        press_enter(&mut open);
        assert!(open.take_instance_requests().is_empty());
        assert!(activated(&arena_messages(&mut open, NOW + 1)));
        let header = SimWorld::arena_header(PLAYER);
        let who = crate::world::tests::connection(PLAYER);
        open.arena_call(
            &who,
            ArenaClientMsg::TeleportIntoDungeon { header },
            NOW + 1,
        );
        crate::world::tests::tick(&mut open, NOW + 2);
        let entered = crate::world::tests::tick(&mut open, NOW + 2 + PHASING_BEFORE_HANDOFF_MS);
        assert_eq!(entered.handoffs.len(), 1);
        let stay = entered.handoffs[0]
            .offer
            .progression
            .arena
            .stay
            .clone()
            .expect("stay");
        assert_eq!(stay.instance, DOOR_INSTANCE);
    }

    /// The arena state the client of `PLAYER` has.
    fn shown_arena(open: &mut SimWorld) -> PlayerArenaState {
        let entity = open.player_by_number(PLAYER).expect("player");
        let player = open.world.get::<Player>(entity).expect("player");
        player.arena.shown.clone().expect("a state went out")
    }

    /// A director that answers slowly (a cold instance sim): the client gets its `Success` after
    /// [`DIRECTOR_ANSWER_WAIT_MS`], as retail's, with the queued state of the trial (state 3, its
    /// time and game mode), its 946 waits, and the grant takes the player in with no second
    /// `Success` and the same trial time. Live 2026-12-15 (`QuestGawain`): the early `Success`
    /// came with no queued state, and the client sent no 946.
    #[test]
    fn a_slow_director_answer_activates_at_once_and_the_grant_takes_the_waiting_946_in() {
        use crate::world::tests::NOW;
        let mut open = world_with_door();
        crate::world::tests::tick(&mut open, NOW);
        press_enter(&mut open);
        assert_eq!(open.take_instance_requests().len(), 1);
        let early = NOW + DIRECTOR_ANSWER_WAIT_MS - 1;
        assert!(!activated(&arena_messages(&mut open, early)));
        let answered = NOW + DIRECTOR_ANSWER_WAIT_MS;
        assert!(activated(&arena_messages(&mut open, answered)));
        let queued = shown_arena(&mut open);
        assert_eq!(queued.queued, Some(true));
        assert_eq!(
            queued.single_player_state,
            Some(nw_messages::arena::SINGLE_PLAYER_ACTIVATED)
        );
        assert_eq!(queued.game_mode_index, Some(TRIAL_INDEX));
        let trial_time = queued.single_player_time_ns;
        assert!(trial_time.is_some(), "{queued:?}");
        let header = SimWorld::arena_header(PLAYER);
        let who = crate::world::tests::connection(PLAYER);
        open.arena_call(
            &who,
            ArenaClientMsg::TeleportIntoDungeon { header },
            answered,
        );
        let waiting = crate::world::tests::tick(&mut open, answered + PHASING_BEFORE_HANDOFF_MS);
        assert!(waiting.handoffs.is_empty(), "no instance yet");
        grant(&mut open);
        let granted = answered + PHASING_BEFORE_HANDOFF_MS + 1;
        assert!(
            !activated(&arena_messages(&mut open, granted)),
            "one Success only"
        );
        let entity = open.player_by_number(PLAYER).expect("player");
        let reserved = open
            .world
            .get::<Player>(entity)
            .expect("player")
            .arena
            .reservation
            .clone();
        assert_eq!(
            reserved.map(|reservation| reservation.activated_ns),
            trial_time,
            "the grant keeps the trial time"
        );
        let entered = crate::world::tests::tick(&mut open, granted + PHASING_BEFORE_HANDOFF_MS);
        assert_eq!(entered.handoffs.len(), 1);
    }

    /// A refusal after the early `Success` reaches the client, and the player stays.
    #[test]
    fn a_refusal_after_the_early_answer_reaches_the_client() {
        use crate::world::tests::NOW;
        let mut open = world_with_door();
        crate::world::tests::tick(&mut open, NOW);
        press_enter(&mut open);
        open.take_instance_requests();
        let answered = NOW + DIRECTOR_ANSWER_WAIT_MS;
        assert!(activated(&arena_messages(&mut open, answered)));
        open.instance_reply(
            &crate::world::tests::connection(PLAYER),
            Ok(InstanceReply::Refused {
                reason: InstanceRefusal::NoInstanceSim,
            }),
        );
        assert!(
            arena_messages(&mut open, answered + 1).contains(&ServerMessage::Arena(
                ArenaServerMsg::ActivateResult {
                    header: SimWorld::arena_header(PLAYER),
                    response: ActivateResponse::EntranceBusy,
                }
            ))
        );
        let entity = open.player_by_number(PLAYER).expect("player");
        let player = open.world.get::<Player>(entity).expect("player");
        assert!(player.arena.waiting.is_none() && player.arena.reservation.is_none());
        assert_eq!(
            shown_arena(&mut open).queued,
            Some(false),
            "the queue the early answer showed ends"
        );
    }

    /// A door of a trial group the operator closed answers `ScheduledNotAvailable` and asks the
    /// director for nothing; the open door of the same world asks as before.
    #[test]
    fn a_closed_trial_group_answers_not_available_at_its_door() {
        use crate::world::tests::NOW;
        let mut closed = world_with_door();
        closed.settings.closed_queues =
            crate::config::ClosedQueues::of(&[crate::config::ClosableMode::SoulTrials]);
        press_enter(&mut closed);
        assert!(closed.take_instance_requests().is_empty());
        assert!(
            arena_messages(&mut closed, NOW).contains(&ServerMessage::Arena(
                ArenaServerMsg::ActivateResult {
                    header: SimWorld::arena_header(PLAYER),
                    response: ActivateResponse::ScheduledNotAvailable,
                }
            ))
        );
        let mut open = world_with_door();
        open.settings.closed_queues =
            crate::config::ClosedQueues::of(&[crate::config::ClosableMode::RaidTrials]);
        press_enter(&mut open);
        assert_eq!(open.take_instance_requests().len(), 1);
    }

    /// A reservation of an instance that ends before the player went in goes with it: the
    /// next press at the door asks the director again.
    #[test]
    fn the_end_of_a_held_instance_frees_the_door_for_a_new_request() {
        use crate::world::tests::NOW;
        let mut open = world_with_door();
        press_enter(&mut open);
        assert_eq!(open.take_instance_requests().len(), 1);
        grant(&mut open);
        arena_messages(&mut open, NOW);
        open.entrance_news(nw_bus::EntranceRunNews::Ended {
            instance: DOOR_INSTANCE,
        });
        press_enter(&mut open);
        assert_eq!(open.take_instance_requests().len(), 1);
        assert!(!activated(&arena_messages(&mut open, NOW + 1)));
    }
}

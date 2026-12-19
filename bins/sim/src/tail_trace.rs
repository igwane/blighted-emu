// SPDX-License-Identifier: AGPL-3.0-or-later
//! What is inside the ticks that run late, and the parts of every tick.
//!
//! The parts inside a tick: the mob tick's steps ([`MobPart`]), the gameplay groups
//! ([`PlayGroup`]), the wait of the loop thread for the tick threads ([`JoinSite`]), the awake
//! mobs and the path answers given. The tick code adds to them; the server loop takes them after
//! each tick ([`take_inside`]) for its metrics and for the trace.
//!
//! The trace: with the config key `tail_trace = "<file>"` (in the environment
//! `NW_SIM_TAIL_TRACE=<file>`) the loop writes one line for each late or long
//! tick, the ticks just before it ([`RING`]), and one in [`SAMPLE_EVERY`] of the others. A line
//! holds the gap since the last tick and the loop's work in it by part, the tick's parts, the loop
//! thread's CPU and run-queue wait ([`crate::loop_clock::THREAD_SCHEDSTAT`]) and the counts that
//! explain them. Without the key nothing is written; the counters cost an atomic add each.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[cfg(unix)]
use crate::loop_clock::schedstat;
use crate::loop_clock::{LoopPart, LoopTally, Sched, THREAD_SCHEDSTAT};

/// Ticks kept to write before a late one (our choice: about 0.2 s of ticks).
const RING: usize = 6;
/// One in this many ticks is written when nothing is late (our choice).
const SAMPLE_EVERY: u64 = 100;
/// A trace file this large is renamed to `<file>.1` and a new one starts (our choice).
const ROTATE_BYTES: u64 = 100 * 1024 * 1024;
/// A tick whose own work is longer than this is written: three quarters of the 33.3 ms tick
/// (our choice), microseconds.
const LONG_WORK_US: u64 = 25_000;
/// A tick that starts this late is written: half a tick (our choice), microseconds.
const LATE_START_US: u64 = 16_667;
const NANOS_PER_MICRO: u64 = 1_000;
/// Bytes read of a `schedstat` line.
#[cfg(unix)]
const SCHEDSTAT_BYTES: usize = 96;
/// The usual length of a trace line, bytes.
const LINE_BYTES: usize = 900;

/// A step of the mob tick (`Mobs::tick`), in the order it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobPart {
    /// Respawns due.
    Respawn,
    /// Mobs woken by players near them.
    Wake,
    /// Path search answers given to the mobs.
    Answers,
    /// The choice of the mobs that think this tick.
    Select,
    /// The trees of the mobs (on the tick threads).
    Think,
    /// The steps of the trees put into the world.
    Apply,
    /// Aggro shared with the mobs near a mob that found a target.
    Aggro,
    /// The chasing mobs.
    Chase,
}

impl MobPart {
    /// Every part, in [`Self::index`] order.
    pub const ALL: [Self; 8] = [
        Self::Respawn,
        Self::Wake,
        Self::Answers,
        Self::Select,
        Self::Think,
        Self::Apply,
        Self::Aggro,
        Self::Chase,
    ];

    /// The place of the part in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The metric label and trace key.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Respawn => "respawn",
            Self::Wake => "wake",
            Self::Answers => "answers",
            Self::Select => "select",
            Self::Think => "think",
            Self::Apply => "apply",
            Self::Aggro => "aggro",
            Self::Chase => "chase",
        }
    }
}

/// A group of the gameplay part of the world tick, in the order it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayGroup {
    /// The mob trails.
    Trails,
    /// Player swings due.
    Swings,
    /// Tutorials, quests, quest objects and events.
    Quests,
    /// Boss fights, linked bosses and boss phases.
    Bosses,
    /// Dungeon scripts, puzzles and level scripts.
    Dungeon,
    /// Drinks, item effects, stamina, jail and the day phase.
    Effects,
    /// PvP flags, duels, arenas, game modes, effect areas, afflictions, wars, control points,
    /// town stations, seasonal spawns, invasions, turrets and the queue.
    Modes,
    /// AFK, health, status effects, death's door, falls, mounts, courses, hands and pushes.
    Players,
    /// Gathers, corpses, loot bags, loot rights, crafts, fishing and music.
    Gathering,
    /// Abilities and their spell area hits.
    Abilities,
    /// Meta achievements, seasons, travel and phasing.
    Misc,
}

impl PlayGroup {
    /// Every group, in [`Self::index`] order.
    pub const ALL: [Self; 11] = [
        Self::Trails,
        Self::Swings,
        Self::Quests,
        Self::Bosses,
        Self::Dungeon,
        Self::Effects,
        Self::Modes,
        Self::Players,
        Self::Gathering,
        Self::Abilities,
        Self::Misc,
    ];

    /// The place of the group in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The metric label and trace key.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Trails => "trails",
            Self::Swings => "swings",
            Self::Quests => "quests",
            Self::Bosses => "bosses",
            Self::Dungeon => "dungeon",
            Self::Effects => "effects",
            Self::Modes => "modes",
            Self::Players => "players",
            Self::Gathering => "gathering",
            Self::Abilities => "abilities",
            Self::Misc => "misc",
        }
    }
}

/// A part of the loop's work on the client messages and departures of the players (the
/// `inputs` loop part, [`LoopPart`]), between two ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputPart {
    /// Interaction requests and their end.
    Interaction,
    /// Travel keys.
    Travel,
    /// Mount keys.
    Mount,
    /// The body move by the input's keys and actions, with [`Self::Bodies`] inside it.
    Move,
    /// The search for the character bodies near the moving player (a part of [`Self::Move`]).
    Bodies,
    /// The action lists of each record ([`crate::world`]'s `cage::step`, a part of
    /// [`Self::Move`]).
    MoveActions,
    /// The body physics of each record (a part of [`Self::Move`]).
    MoveBody,
    /// The check of the new place and its footing (a part of [`Self::Move`]).
    MovePlace,
    /// The action list checks of the record loop after the action step (a part of
    /// [`Self::Move`]).
    MoveChecks,
    /// The level probes of the action step: the floor under the feet, the capsule fit and the
    /// traversal ahead (a part of [`Self::MoveActions`]).
    ActionGround,
    /// The other facts and the frame of the action step (a part of [`Self::MoveActions`]).
    ActionFacts,
    /// The action list runner of the action step (a part of [`Self::MoveActions`]).
    ActionRunner,
    /// The move markers of the action step (a part of [`Self::MoveActions`]).
    ActionMarkers,
    /// The hand, ability and status effect changes of the action step (a part of
    /// [`Self::MoveActions`]).
    ActionEffects,
    /// Swings at quest objects.
    QuestSwings,
    /// Fishing and music keys.
    Fishing,
    /// Attacks and their results.
    Attack,
    /// Every client message that is not an input (calls, lookups, requests).
    Other,
    /// Departures.
    Leave,
}

impl InputPart {
    /// Every part, in [`Self::index`] order.
    pub const ALL: [Self; 19] = [
        Self::Interaction,
        Self::Travel,
        Self::Mount,
        Self::Move,
        Self::Bodies,
        Self::MoveActions,
        Self::MoveBody,
        Self::MovePlace,
        Self::MoveChecks,
        Self::ActionGround,
        Self::ActionFacts,
        Self::ActionRunner,
        Self::ActionMarkers,
        Self::ActionEffects,
        Self::QuestSwings,
        Self::Fishing,
        Self::Attack,
        Self::Other,
        Self::Leave,
    ];

    /// The place of the part in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The metric label and trace key.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Interaction => "interaction",
            Self::Travel => "travel",
            Self::Mount => "mount",
            Self::Move => "move",
            Self::Bodies => "bodies",
            Self::MoveActions => "move_actions",
            Self::MoveBody => "move_body",
            Self::MovePlace => "move_place",
            Self::MoveChecks => "move_checks",
            Self::ActionGround => "act_ground",
            Self::ActionFacts => "act_facts",
            Self::ActionRunner => "act_runner",
            Self::ActionMarkers => "act_markers",
            Self::ActionEffects => "act_effects",
            Self::QuestSwings => "quest_swings",
            Self::Fishing => "fishing",
            Self::Attack => "attack",
            Self::Other => "other",
            Self::Leave => "leave",
        }
    }
}

/// A part of the bundle of one player ([`crate::world`]'s `bundles_of`). The tick threads add
/// their times together: the sum is thread time, not wall time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundlePart {
    /// The players and mobs in sight: the grid search and the interest update.
    Interest,
    /// The entity numbers of the bundle: the world objects near, the slots and the remote
    /// player plan.
    Numbers,
    /// The player's own card, teleport and own state groups.
    Own,
    /// The group of each entity in the bundle.
    Entities,
    /// The encoding of the bundles and the messages to send.
    Encode,
}

impl BundlePart {
    /// Every part, in [`Self::index`] order.
    pub const ALL: [Self; 5] = [
        Self::Interest,
        Self::Numbers,
        Self::Own,
        Self::Entities,
        Self::Encode,
    ];

    /// The place of the part in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The metric label and trace key.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Interest => "interest",
            Self::Numbers => "numbers",
            Self::Own => "own",
            Self::Entities => "entities",
            Self::Encode => "encode",
        }
    }
}

/// A kind of entity in [`BundlePart::Entities`]. The tick threads add their times together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleEntity {
    /// Music performances.
    Performances,
    /// Social groups.
    Social,
    /// Crafting stations and town boards.
    Stations,
    /// Loot bags.
    Bags,
    /// Gathering nodes.
    Nodes,
    /// Locked doors.
    Doors,
    /// Governance desks.
    Desks,
    /// Encounter objects.
    EncounterObjects,
    /// Encounter roots.
    EncounterRoots,
    /// Quest objects.
    QuestObjects,
    /// Level statics and assets.
    Statics,
    /// Mobs (cards).
    Mobs,
    /// Remote players.
    Players,
}

impl BundleEntity {
    /// Every kind, in [`Self::index`] order.
    pub const ALL: [Self; 13] = [
        Self::Performances,
        Self::Social,
        Self::Stations,
        Self::Bags,
        Self::Nodes,
        Self::Doors,
        Self::Desks,
        Self::EncounterObjects,
        Self::EncounterRoots,
        Self::QuestObjects,
        Self::Statics,
        Self::Mobs,
        Self::Players,
    ];

    /// The place of the kind in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The metric label and trace key.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Performances => "performances",
            Self::Social => "social",
            Self::Stations => "stations",
            Self::Bags => "bags",
            Self::Nodes => "nodes",
            Self::Doors => "doors",
            Self::Desks => "desks",
            Self::EncounterObjects => "encounter_objects",
            Self::EncounterRoots => "encounter_roots",
            Self::QuestObjects => "quest_objects",
            Self::Statics => "statics",
            Self::Mobs => "mobs",
            Self::Players => "players",
        }
    }
}

/// A place where the loop thread waits for the tick threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinSite {
    /// The mob trees.
    Think,
    /// The bundles.
    Bundles,
}

impl JoinSite {
    /// Every site, in [`Self::index`] order.
    pub const ALL: [Self; 2] = [Self::Think, Self::Bundles];

    /// The place of the site in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The metric label and trace key.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Think => "think",
            Self::Bundles => "bundles",
        }
    }
}

static MOB_PARTS_NS: [AtomicU64; MobPart::ALL.len()] =
    [const { AtomicU64::new(0) }; MobPart::ALL.len()];
static PLAY_GROUPS_NS: [AtomicU64; PlayGroup::ALL.len()] =
    [const { AtomicU64::new(0) }; PlayGroup::ALL.len()];
static JOIN_SITES_NS: [AtomicU64; JoinSite::ALL.len()] =
    [const { AtomicU64::new(0) }; JoinSite::ALL.len()];
static INPUT_PARTS_NS: [AtomicU64; InputPart::ALL.len()] =
    [const { AtomicU64::new(0) }; InputPart::ALL.len()];
static BUNDLE_PARTS_NS: [AtomicU64; BundlePart::ALL.len()] =
    [const { AtomicU64::new(0) }; BundlePart::ALL.len()];
static BUNDLE_ENTITIES_NS: [AtomicU64; BundleEntity::ALL.len()] =
    [const { AtomicU64::new(0) }; BundleEntity::ALL.len()];
static PATHS_APPLIED: AtomicU64 = AtomicU64::new(0);
static INPUT_RECORDS: AtomicU64 = AtomicU64::new(0);
static AWAKE: AtomicU64 = AtomicU64::new(0);

/// Nanoseconds since `started`.
fn nanos_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// The loop thread waited for the tick threads of `site` since `started`.
pub fn join_wait(site: JoinSite, started: Instant) {
    JOIN_SITES_NS[site.index()].fetch_add(nanos_since(started), Ordering::Relaxed);
}

/// The input part `part` ran since `started`.
pub fn input_part(part: InputPart, started: Instant) {
    INPUT_PARTS_NS[part.index()].fetch_add(nanos_since(started), Ordering::Relaxed);
}

/// The body of a player stepped one more input record.
pub fn input_record() {
    INPUT_RECORDS.fetch_add(1, Ordering::Relaxed);
}

/// `count` path search answers were given to the mobs.
pub fn paths_applied(count: u64) {
    PATHS_APPLIED.fetch_add(count, Ordering::Relaxed);
}

/// `count` mobs are awake at the mob tick.
pub fn awake(count: usize) {
    AWAKE.store(u64::try_from(count).unwrap_or(u64::MAX), Ordering::Relaxed);
}

/// Times parts that run one after another: each call ends the part since the last one.
pub struct PartClock(Instant);

impl PartClock {
    /// Starts now.
    #[must_use]
    pub fn new() -> Self {
        Self(Instant::now())
    }

    fn lap(&mut self) -> u64 {
        let now = Instant::now();
        let nanos = u64::try_from(now.duration_since(self.0).as_nanos()).unwrap_or(u64::MAX);
        self.0 = now;
        nanos
    }

    /// The mob step `part` ended now.
    pub fn mob(&mut self, part: MobPart) {
        let nanos = self.lap();
        MOB_PARTS_NS[part.index()].fetch_add(nanos, Ordering::Relaxed);
    }

    /// The gameplay group `group` ended now.
    pub fn play(&mut self, group: PlayGroup) {
        let nanos = self.lap();
        PLAY_GROUPS_NS[group.index()].fetch_add(nanos, Ordering::Relaxed);
    }

    /// The input part `part` ended now.
    pub fn input(&mut self, part: InputPart) {
        let nanos = self.lap();
        INPUT_PARTS_NS[part.index()].fetch_add(nanos, Ordering::Relaxed);
    }

    /// The bundle part `part` ended now.
    pub fn bundle(&mut self, part: BundlePart) {
        let nanos = self.lap();
        BUNDLE_PARTS_NS[part.index()].fetch_add(nanos, Ordering::Relaxed);
    }
}

/// Times the entity kinds of one bundle. The entities come in kind blocks (sorted numbers), so
/// the clock laps only when the kind changes.
pub struct EntityClock {
    kind: Option<BundleEntity>,
    since: Instant,
}

impl EntityClock {
    /// Starts now, with no kind yet.
    #[must_use]
    pub fn new() -> Self {
        Self {
            kind: None,
            since: Instant::now(),
        }
    }

    /// The next entity is of `kind`: the time since the last change goes to the kind before.
    pub fn at(&mut self, kind: BundleEntity) {
        if self.kind != Some(kind) {
            self.finish();
            self.kind = Some(kind);
        }
    }

    /// The time since the last change goes to the current kind.
    pub fn finish(&mut self) {
        let now = Instant::now();
        if let Some(kind) = self.kind {
            let nanos =
                u64::try_from(now.duration_since(self.since).as_nanos()).unwrap_or(u64::MAX);
            BUNDLE_ENTITIES_NS[kind.index()].fetch_add(nanos, Ordering::Relaxed);
        }
        self.since = now;
    }
}

impl Default for EntityClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Default for PartClock {
    fn default() -> Self {
        Self::new()
    }
}

/// The parts of one round, microseconds, and its counts: the parts inside the tick and the
/// input parts between it and the tick before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InsideTick {
    /// Mob steps, in [`MobPart::ALL`] order.
    pub mob_us: [u64; MobPart::ALL.len()],
    /// Gameplay groups, in [`PlayGroup::ALL`] order.
    pub play_us: [u64; PlayGroup::ALL.len()],
    /// Waits for the tick threads, in [`JoinSite::ALL`] order.
    pub join_us: [u64; JoinSite::ALL.len()],
    /// Input parts between the ticks, in [`InputPart::ALL`] order.
    pub input_us: [u64; InputPart::ALL.len()],
    /// Bundle parts of the tick, thread time, in [`BundlePart::ALL`] order.
    pub bundle_us: [u64; BundlePart::ALL.len()],
    /// Entity kinds of the bundles, thread time, in [`BundleEntity::ALL`] order.
    pub entity_us: [u64; BundleEntity::ALL.len()],
    /// Path answers given to the mobs.
    pub paths: u64,
    /// Input records the player bodies stepped between the ticks.
    pub records: u64,
    /// Awake mobs at the last mob tick.
    pub awake: u64,
}

fn take_micros<const N: usize>(counters: &[AtomicU64; N]) -> [u64; N] {
    std::array::from_fn(|index| counters[index].swap(0, Ordering::Relaxed) / NANOS_PER_MICRO)
}

/// The parts inside the tick since the last call; the counters start again from zero.
pub fn take_inside() -> InsideTick {
    InsideTick {
        mob_us: take_micros(&MOB_PARTS_NS),
        play_us: take_micros(&PLAY_GROUPS_NS),
        join_us: take_micros(&JOIN_SITES_NS),
        input_us: take_micros(&INPUT_PARTS_NS),
        bundle_us: take_micros(&BUNDLE_PARTS_NS),
        entity_us: take_micros(&BUNDLE_ENTITIES_NS),
        paths: PATHS_APPLIED.swap(0, Ordering::Relaxed),
        records: INPUT_RECORDS.swap(0, Ordering::Relaxed),
        awake: AWAKE.load(Ordering::Relaxed),
    }
}

/// Reads the loop thread's `schedstat`, kept open.
struct SchedFile(Option<std::fs::File>);

impl SchedFile {
    fn open() -> Self {
        Self(std::fs::File::open(THREAD_SCHEDSTAT).ok())
    }

    fn read(&self) -> Sched {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt as _;
            let Some(file) = &self.0 else {
                return Sched::default();
            };
            let mut buf = [0_u8; SCHEDSTAT_BYTES];
            let Ok(len) = file.read_at(&mut buf, 0) else {
                return Sched::default();
            };
            std::str::from_utf8(&buf[..len])
                .ok()
                .and_then(schedstat)
                .unwrap_or_default()
        }
        #[cfg(not(unix))]
        {
            let _ = &self.0;
            Sched::default()
        }
    }
}

/// What the end of a tick hands over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TickFacts {
    /// The world tick's wall time, us.
    pub world_us: u64,
    /// Its parts (ghosts, mobs, gameplay, cards, bundles), us.
    pub parts_us: [u64; 5],
    /// The parts inside it.
    pub inside: InsideTick,
    /// Players in the world.
    pub players: u64,
    /// Messages of the tick.
    pub messages: u64,
    /// Bundle members.
    pub members: u64,
    /// Handoffs offered.
    pub handoffs_out: u64,
}

/// One tick's line.
#[derive(Debug, Clone, Copy, Default)]
struct Record {
    tick: u64,
    at_ms: u64,
    unix_ms: u64,
    late_us: u64,
    missed: u64,
    gap_us: u64,
    prev_work_us: u64,
    /// Between the last tick's end and this start: wall, loop CPU and run-queue wait.
    between_us: u64,
    between_cpu_us: u64,
    between_queued_us: u64,
    /// The loop's parts in between.
    loop_parts: LoopTally,
    /// The loop rounds (`select!` turns) in between.
    rounds: u32,
    work_us: u64,
    work_cpu_us: u64,
    work_queued_us: u64,
    facts: TickFacts,
    written: bool,
}

/// The state of the start of a tick, for [`TailTrace::tick_end`].
pub struct TickMark {
    started: Instant,
    sched: Sched,
}

/// The late tick trace of the loop thread; make it on the loop thread.
pub struct TailTrace {
    out: Option<std::sync::mpsc::Sender<String>>,
    sched: SchedFile,
    ring: VecDeque<Record>,
    ticks: u64,
    last_start: Option<Instant>,
    last_end: Option<(Instant, Sched)>,
    last_work_us: u64,
    current: Record,
    rounds: u32,
}

impl TailTrace {
    /// The trace; it writes only to a `file` given (the config key `tail_trace`).
    #[must_use]
    pub fn new(file: Option<&Path>) -> Self {
        let out = file.and_then(|path| {
            let opened = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|error| tracing::warn!(%error, path = %path.display(), "tail trace off"))
                .ok()?;
            let (send, lines) = std::sync::mpsc::channel::<String>();
            let to = path.to_path_buf();
            std::thread::Builder::new()
                .name("tail-trace".to_owned())
                .spawn(move || write_lines(&to, opened, &lines))
                .map_err(|error| tracing::warn!(%error, "tail trace off"))
                .ok()?;
            tracing::info!(path = %path.display(), "tail trace on");
            Some(send)
        });
        Self {
            out,
            sched: SchedFile::open(),
            ring: VecDeque::with_capacity(RING + 1),
            ticks: 0,
            last_start: None,
            last_end: None,
            last_work_us: 0,
            current: Record::default(),
            rounds: 0,
        }
    }

    /// One more loop round.
    pub fn round(&mut self) {
        self.rounds = self.rounds.saturating_add(1);
    }

    /// A tick at `at_ms` starts now, `late_us` after its deadline, with `missed` ticks run late;
    /// `loop_parts` is the loop's work since the last tick. `None` when the trace is off.
    pub fn tick_start(
        &mut self,
        at_ms: u64,
        late_us: u64,
        missed: u64,
        loop_parts: LoopTally,
    ) -> Option<TickMark> {
        self.out.as_ref()?;
        let started = Instant::now();
        let sched = self.sched.read();
        let unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        let mut record = Record {
            tick: self.ticks,
            at_ms,
            unix_ms,
            late_us,
            missed,
            loop_parts,
            rounds: std::mem::take(&mut self.rounds),
            prev_work_us: self.last_work_us,
            ..Record::default()
        };
        if let Some(last) = self.last_start {
            record.gap_us = micros(started.duration_since(last).as_nanos());
        }
        if let Some((end, end_sched)) = self.last_end {
            record.between_us = micros(started.duration_since(end).as_nanos());
            record.between_cpu_us = sched.cpu_ns.saturating_sub(end_sched.cpu_ns) / NANOS_PER_MICRO;
            record.between_queued_us =
                sched.queued_ns.saturating_sub(end_sched.queued_ns) / NANOS_PER_MICRO;
        }
        self.ticks += 1;
        self.last_start = Some(started);
        self.current = record;
        Some(TickMark { started, sched })
    }

    /// The tick of `mark` ended now with `facts`.
    pub fn tick_end(&mut self, mark: TickMark, facts: TickFacts) {
        let Some(out) = &self.out else {
            return;
        };
        let now = Instant::now();
        let sched = self.sched.read();
        let mut record = self.current;
        record.work_us = micros(now.duration_since(mark.started).as_nanos());
        record.work_cpu_us = sched.cpu_ns.saturating_sub(mark.sched.cpu_ns) / NANOS_PER_MICRO;
        record.work_queued_us =
            sched.queued_ns.saturating_sub(mark.sched.queued_ns) / NANOS_PER_MICRO;
        record.facts = facts;
        self.last_work_us = record.work_us;
        self.last_end = Some((now, sched));
        let flagged =
            record.missed > 0 || record.work_us > LONG_WORK_US || record.late_us > LATE_START_US;
        let sampled = record.tick.is_multiple_of(SAMPLE_EVERY);
        if flagged {
            // The ticks before it, not yet written, show the chain that led here.
            for earlier in self.ring.iter_mut().filter(|earlier| !earlier.written) {
                earlier.written = true;
                let _ = out.send(line(earlier, "pre"));
            }
        }
        if flagged || sampled {
            record.written = true;
            let _ = out.send(line(&record, if flagged { "late" } else { "sample" }));
        }
        self.ring.push_back(record);
        if self.ring.len() > RING {
            self.ring.pop_front();
        }
    }
}

/// Writes the lines to `path`; past [`ROTATE_BYTES`] the file becomes `<path>.1` (the older
/// `.1` goes) and a new one starts, so the trace holds at most about twice that.
/// The name a full trace file takes before a new one starts: `<file>.1`.
fn rolled_name(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

fn write_lines(path: &Path, file: std::fs::File, lines: &std::sync::mpsc::Receiver<String>) {
    let mut size = file.metadata().map_or(0, |meta| meta.len());
    let mut file = std::io::BufWriter::new(file);
    while let Ok(first) = lines.recv() {
        let mut next = Some(first);
        while let Some(line) = next {
            size += u64::try_from(line.len()).unwrap_or(u64::MAX);
            if let Err(error) = file.write_all(line.as_bytes()) {
                tracing::warn!(%error, "tail trace line not written");
            }
            next = lines.try_recv().ok();
        }
        if let Err(error) = file.flush() {
            tracing::warn!(%error, "tail trace not flushed");
        }
        if size >= ROTATE_BYTES {
            if let Err(error) = std::fs::rename(path, rolled_name(path)) {
                tracing::warn!(%error, "tail trace not rotated");
            }
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                Ok(fresh) => {
                    file = std::io::BufWriter::new(fresh);
                    size = 0;
                }
                Err(error) => {
                    tracing::warn!(%error, "tail trace stopped");
                    return;
                }
            }
        }
    }
}

fn micros(nanos: u128) -> u64 {
    u64::try_from(nanos / u128::from(NANOS_PER_MICRO)).unwrap_or(u64::MAX)
}

/// One line: `kind n=.. key=value ...`, times in microseconds.
fn line(record: &Record, kind: &str) -> String {
    let mut text = String::with_capacity(LINE_BYTES);
    let r = record;
    let _ = write!(
        text,
        "{kind} n={} t={} u={} late={} missed={} gap={} prev={} btw={} btw_cpu={} btw_q={} rounds={}",
        r.tick,
        r.at_ms,
        r.unix_ms,
        r.late_us,
        r.missed,
        r.gap_us,
        r.prev_work_us,
        r.between_us,
        r.between_cpu_us,
        r.between_queued_us,
        r.rounds
    );
    for part in LoopPart::ALL {
        let index = part.index();
        let _ = write!(
            text,
            " l_{}={}/{}",
            part.label(),
            r.loop_parts.busy_us[index],
            r.loop_parts.calls[index]
        );
    }
    let facts = &r.facts;
    let _ = write!(
        text,
        " work={} world={} cpu={} q={}",
        r.work_us, facts.world_us, r.work_cpu_us, r.work_queued_us
    );
    for site in JoinSite::ALL {
        let _ = write!(
            text,
            " j_{}={}",
            site.label(),
            facts.inside.join_us[site.index()]
        );
    }
    for (name, value) in ["p_ghost", "p_mob", "p_play", "p_card", "p_bundle"]
        .iter()
        .zip(facts.parts_us)
    {
        let _ = write!(text, " {name}={value}");
    }
    for part in MobPart::ALL {
        let _ = write!(
            text,
            " m_{}={}",
            part.label(),
            facts.inside.mob_us[part.index()]
        );
    }
    for group in PlayGroup::ALL {
        let _ = write!(
            text,
            " g_{}={}",
            group.label(),
            facts.inside.play_us[group.index()]
        );
    }
    for part in InputPart::ALL {
        let _ = write!(
            text,
            " i_{}={}",
            part.label(),
            facts.inside.input_us[part.index()]
        );
    }
    for part in BundlePart::ALL {
        let _ = write!(
            text,
            " b_{}={}",
            part.label(),
            facts.inside.bundle_us[part.index()]
        );
    }
    for kind in BundleEntity::ALL {
        let _ = write!(
            text,
            " e_{}={}",
            kind.label(),
            facts.inside.entity_us[kind.index()]
        );
    }
    let _ = writeln!(
        text,
        " players={} awake={} paths={} records={} msgs={} members={} hand_out={}",
        facts.players,
        facts.inside.awake,
        facts.inside.paths,
        facts.inside.records,
        facts.messages,
        facts.members,
        facts.handoffs_out
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_holds_every_part() {
        let text = line(&Record::default(), "late");
        assert!(text.starts_with("late n=0 "));
        for part in LoopPart::ALL {
            assert!(text.contains(&format!(" l_{}=0/0", part.label())), "{text}");
        }
        assert!(text.contains(" m_think=0 ") && text.contains(" g_misc=0 "));
        assert!(text.contains(" j_think=0 ") && text.contains(" j_bundles=0 "));
        for part in InputPart::ALL {
            assert!(text.contains(&format!(" i_{}=0 ", part.label())), "{text}");
        }
        assert!(text.contains(" records=0 "), "{text}");
        assert!(text.contains(" b_entities=0 "), "{text}");
        assert!(text.contains(" e_mobs=0 "), "{text}");
        assert!(text.ends_with(" hand_out=0\n"));
    }

    #[test]
    fn every_inside_part_has_its_own_label_and_place() {
        let mut labels: Vec<&str> = MobPart::ALL.iter().map(|part| part.label()).collect();
        labels.extend(PlayGroup::ALL.iter().map(|group| group.label()));
        let count = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), count);
        assert!(
            MobPart::ALL
                .iter()
                .enumerate()
                .all(|(at, part)| part.index() == at)
        );
        assert!(
            PlayGroup::ALL
                .iter()
                .enumerate()
                .all(|(at, group)| group.index() == at)
        );
        assert!(
            JoinSite::ALL
                .iter()
                .enumerate()
                .all(|(at, site)| site.index() == at)
        );
        assert!(
            InputPart::ALL
                .iter()
                .enumerate()
                .all(|(at, part)| part.index() == at)
        );
        let mut input_labels: Vec<&str> = InputPart::ALL.iter().map(|part| part.label()).collect();
        input_labels.sort_unstable();
        input_labels.dedup();
        assert_eq!(input_labels.len(), InputPart::ALL.len());
    }

    #[test]
    fn a_trace_without_a_file_writes_nothing_and_marks_no_tick() {
        let mut trace = TailTrace::new(None);
        assert!(trace.tick_start(0, 0, 0, LoopTally::default()).is_none());
    }

    #[test]
    fn a_full_trace_file_rolls_over_to_a_name_with_one_more_part() {
        let path = Path::new("/var/log/load test/sim-1.trace");
        assert_eq!(
            rolled_name(path),
            Path::new("/var/log/load test/sim-1.trace.1")
        );
    }
}

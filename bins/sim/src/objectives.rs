// SPDX-License-Identifier: AGPL-3.0-or-later
//! Objective task trees: the server script of a quest (live-tutorial note, section 0 and
//! appendix A).
//!
//! An objective's root task is a tree of `ObjectiveTasks` rows. A container task runs its
//! children: one after the other (`ConsecutiveTaskContainer`), all at once until one is done
//! (`PartialTaskContainer`), or all at once until all are done (`SimpleTaskContainer`). A leaf
//! task is done at once (an achievement unlock, an item removal, a game event it fires), after a
//! time (a timer), on a game event (a video, a cutscene, a kill, an area, an item, an equip, a UI
//! screen, the gather of a quest object), or while the player is so (in or out of a point of
//! interest, with an achievement). The client plays the scenes on its own when the server sets the
//! achievements of the tree.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use nw_bus::{QuestRun, QuestTask};
use nw_content::Tables;
pub use nw_content::kill_types::{KillTypes, categories_of, kills_count};
use nw_formats::objectstream::lowercase_crc32;
use nw_sim_core::Position;

use crate::player_content::requirement_met;

/// The separator of the `POITag`s of one `TaskGoToPOITag` cell.
const POI_TAG_SEPARATOR: char = ',';
/// How near a player must come to a trigger area's `OverrideLocation` when neither
/// [`TRIGGER_VOLUMES`] nor the level's quest volume file ([`TaskBook::with_volume_tags`]) holds a
/// volume of its `TP_TargetTag` (Inferred: the open-world start trigger fired with the player
/// 17.2 m from it at its spawn; the tags with no volume in the level data are those of entities
/// with no detection shape and those of other levels).
const TRIGGER_RADIUS_M: f32 = 18.0;
/// Half of a box side.
const HALF: f32 = 0.5;
/// A rotation quaternion turns by twice the angle of its (z, w) pair.
const QUATERNION_HALF_ANGLES: f32 = 2.0;

/// The shape of a quest trigger volume.
#[derive(Debug, Clone, Copy, PartialEq)]
enum VolumeShape {
    /// `SphereShapeComponent` `Radius`.
    Sphere { radius_m: f32 },
    /// `BoxShapeComponent` `Dimensions`: its full size along its own x, y and z.
    Box { size_m: [f32; 3] },
}

/// A quest trigger volume of the level: the `TriggerAreaComponent` slice whose tag component
/// names `tag`, the place and turn of its capital, and its shape.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TriggerVolume {
    tag: &'static str,
    at: Position,
    /// The z and w of the capital's rotation (its x and y are 0: a turn about z).
    turn: [f32; 2],
    shape: VolumeShape,
}

/// The boxes whose tasks retail completed in the box turned a quarter more than its capital
/// (length and width swapped). Observed (retail tutorial runs newchar 2026-09-18, newchar
/// 2026-09-12 and a community playthrough, 2026-11-17): each task completed while the player
/// stood in the quarter-turned box, before it reached the box as read; `FTUE_TF_Trigger` at the
/// foot of the cave's slope, 14 m before the box as read (live: the captain's cutscene started
/// halfway to the pool), the others 0.3 to 6 s before it. Other boxes completed as read:
/// `FTUE_EnterRuins_00_Trigger` at its edge (5.92 m of its 6 m half length), the unturned
/// `FTUE_Vista_Trigger` on its 3 m side. Why these boxes are a quarter off is Unknown.
const QUARTER_TURNED_BOXES: [&str; 7] = [
    "FTUE_TF_Trigger",
    "FTUE_Cave_Trigger",
    "FTUE_Stairs_Trigger",
    "FTUE_Cave_Midpoint_Trigger",
    "FTUE_Second_Fight_Trigger_Failsafe",
    "FTUE_Dash_Trigger",
    "FTUE_Skill_Trigger_Failsafe",
];

impl TriggerVolume {
    /// Whether `position` is in the volume. A box of [`QUARTER_TURNED_BOXES`] also holds the
    /// places of its quarter-turned box: both readings count (Inferred), so a player off the
    /// retail path, who may miss the narrow quarter-turned box, still meets the box as read.
    fn contains(&self, position: Position) -> bool {
        let (dx, dy, dz) = (
            position.x - self.at.x,
            position.y - self.at.y,
            position.z - self.at.z,
        );
        match self.shape {
            VolumeShape::Sphere { radius_m } => {
                dx.mul_add(dx, dy.mul_add(dy, dz * dz)) <= radius_m * radius_m
            }
            VolumeShape::Box {
                size_m: [length, width, height],
            } => {
                let [z, w] = self.turn;
                let (sin, cos) = (QUATERNION_HALF_ANGLES * z.atan2(w)).sin_cos();
                let along = dx.mul_add(cos, dy * sin);
                let across = dy.mul_add(cos, -dx * sin);
                let within = |long: f32, wide: f32| {
                    along.abs() <= long * HALF && across.abs() <= wide * HALF
                };
                let quarter_too = QUARTER_TURNED_BOXES.contains(&self.tag);
                dz.abs() <= height * HALF
                    && (within(length, width) || (quarter_too && within(width, length)))
            }
        }
    }
}

const fn volume(
    tag: &'static str,
    [x, y, z]: [f32; 3],
    turn: [f32; 2],
    shape: VolumeShape,
) -> TriggerVolume {
    TriggerVolume {
        tag,
        at: Position { x, y, z },
        turn,
        shape,
    }
}

/// The quest trigger volumes of the tutorial level (`ftue_v2`): the 27 `AncientIvory_Trigger`
/// slices of `quest_lore.capitals.json` (`coatgen/71abcdfc/ancientivory_trigger_*.dynamicslice`,
/// `SharedDataStrm` paks, build 25810808), each a `TriggerAreaComponent` with one sphere or box
/// shape on its root entity (identity local transform; every capital scale is 1 within 2e-6).
/// The retail tutorial player entered them in the quest's order (newchar 2026-09-12 and
/// 2026-09-18: `FTUE_First_Fight_Trigger` 4.5 m from its `OverrideLocation`).
const TRIGGER_VOLUMES: [TriggerVolume; 27] = [
    volume(
        "FTUE_Cave_Midpoint_Trigger",
        [465.319, 266.99216, 35.863567],
        [-0.13052656, 0.9914448],
        VolumeShape::Box {
            size_m: [20.0, 5.0, 7.0],
        },
    ),
    volume(
        "FTUE_Cave_Trigger",
        [479.59375, 294.95087, 36.52487],
        [-0.13052656, 0.9914448],
        VolumeShape::Box {
            size_m: [10.0, 5.0, 7.0],
        },
    ),
    volume(
        "FTUE_Chest_Discovery_Trigger",
        [663.01825, 407.27808, 27.548208],
        [0.99809176, 0.06174778],
        VolumeShape::Box {
            size_m: [18.0, 3.0, 5.0],
        },
    ),
    volume(
        "FTUE_Climb_Trigger",
        [595.99335, 385.81693, 20.533539],
        [-0.15677612, 0.9876342],
        VolumeShape::Sphere { radius_m: 15.0 },
    ),
    volume(
        "FTUE_Dash_Trigger",
        [755.5905, 342.64047, 20.0],
        [-0.819152, 0.5735765],
        VolumeShape::Box {
            size_m: [20.0, 5.0, 5.0],
        },
    ),
    volume(
        "FTUE_EnterRuins_00_Trigger",
        [714.24896, 379.6992, 24.04622],
        [-0.40252402, 0.91540945],
        VolumeShape::Box {
            size_m: [12.0, 15.0, 5.0],
        },
    ),
    volume(
        "FTUE_EnterRuins_01_Trigger",
        [701.63873, 378.4184, 24.04622],
        [-0.7933534, 0.6087614],
        VolumeShape::Box {
            size_m: [40.0, 2.0, 2.0],
        },
    ),
    volume(
        "FTUE_First_Fight_Trigger",
        [690.17737, 381.5598, 27.37356],
        [-0.7933534, 0.6087614],
        VolumeShape::Sphere { radius_m: 7.0 },
    ),
    volume(
        "FTUE_First_Fight_Trigger_Failsafe",
        [660.8932, 396.27426, 27.548208],
        [0.9812974, -0.19249813],
        VolumeShape::Box {
            size_m: [18.0, 3.0, 5.0],
        },
    ),
    volume(
        "FTUE_Intro2_Trigger",
        [479.1835, 850.0, 90.0],
        [0.0, 1.0],
        VolumeShape::Box {
            size_m: [3.0, 7.0, 3.0],
        },
    ),
    volume(
        "FTUE_Intro3_Trigger",
        [487.829, 541.0021, 89.3834],
        [0.0, 1.0],
        VolumeShape::Box {
            size_m: [1000.0, 1000.0, 1000.0],
        },
    ),
    volume(
        "FTUE_Jump_Trigger",
        [542.4708, 367.10342, 31.975632],
        [-0.7372772, 0.6755904],
        VolumeShape::Box {
            size_m: [30.0, 6.0, 13.0],
        },
    ),
    volume(
        "FTUE_Jump_Trigger_Failsafe",
        [522.6977, 368.83334, 40.202774],
        [-0.7372772, 0.6755904],
        VolumeShape::Box {
            size_m: [30.0, 6.0, 13.0],
        },
    ),
    volume(
        "FTUE_PCCM_Trigger",
        [479.2432, 850.0, 90.0],
        [0.0, 1.0],
        VolumeShape::Box {
            size_m: [3.0, 7.0, 3.0],
        },
    ),
    volume(
        "FTUE_Rez_Trigger",
        [484.23718, 220.87, 21.362934],
        [0.0, 1.0],
        VolumeShape::Sphere { radius_m: 28.0 },
    ),
    volume(
        "FTUE_RuinStairs_Trigger",
        [637.0443, 420.1288, 23.500929],
        [-0.7708795, 0.63698095],
        VolumeShape::Box {
            size_m: [20.0, 4.0, 5.0],
        },
    ),
    volume(
        "FTUE_RuinStairs_Trigger_Failsafe",
        [629.9816, 423.27362, 22.134699],
        [-0.7247116, 0.68905234],
        VolumeShape::Box {
            size_m: [20.0, 4.0, 5.0],
        },
    ),
    volume(
        "FTUE_RuinsInventory_Trigger",
        [718.30383, 369.91855, 23.163818],
        [0.9659258, -0.25881904],
        VolumeShape::Box {
            size_m: [7.0, 3.0, 3.0],
        },
    ),
    volume(
        "FTUE_S1_Trigger",
        [793.7658, 337.43307, 19.69],
        [0.0, 1.0],
        VolumeShape::Sphere { radius_m: 30.0 },
    ),
    volume(
        "FTUE_Second_Fight_Trigger_Failsafe",
        [599.5421, 401.24615, 21.760458],
        [-0.16506681, 0.98628235],
        VolumeShape::Box {
            size_m: [20.0, 4.0, 5.0],
        },
    ),
    volume(
        "FTUE_SeeCave_Trigger",
        [484.1753, 321.1511, 32.516506],
        [-0.05231581, 0.9986306],
        VolumeShape::Box {
            size_m: [10.0, 5.0, 7.0],
        },
    ),
    volume(
        "FTUE_Skill_Trigger_Failsafe",
        [564.84326, 371.00024, 26.859451],
        [-0.5185991, 0.85501754],
        VolumeShape::Box {
            size_m: [20.0, 3.0, 5.0],
        },
    ),
    volume(
        "FTUE_Stairs_Trigger",
        [487.09857, 349.11597, 38.47406],
        [-0.05576592, 0.9984439],
        VolumeShape::Box {
            size_m: [10.0, 5.0, 7.0],
        },
    ),
    volume(
        "FTUE_TF_Trigger",
        [477.72824, 232.44313, 22.363],
        [0.9659258, -0.25881904],
        VolumeShape::Box {
            size_m: [30.0, 3.0, 18.0],
        },
    ),
    volume(
        "FTUE_TR_Trigger",
        [725.4063, 358.0765, 20.0],
        [0.9659258, -0.25881904],
        VolumeShape::Box {
            size_m: [10.0, 3.0, 9.0],
        },
    ),
    volume(
        "FTUE_Third_Fight_Trigger_Failsafe",
        [569.30365, 373.3245, 26.298578],
        [-0.5185991, 0.85501754],
        VolumeShape::Box {
            size_m: [20.0, 3.0, 5.0],
        },
    ),
    volume(
        "FTUE_Vista_Trigger",
        [516.0, 371.0, 45.56475],
        [0.0, 1.0],
        VolumeShape::Box {
            size_m: [3.0, 20.0, 12.0],
        },
    ),
];

/// Open-world quest volumes whose task rows carry no `OverrideLocation`, at the retail player's
/// place when the step after them began (no pak holds these server volumes, see
/// [`TRIGGER_RADIUS_M`]). Without a place such a task never ended: live 2026-10-01, the
/// `12_demonstorm2` quest stopped before its turn-in at `TriggerVol_12_Whisper6`.
const OPEN_WORLD_AREAS: [(&str, Position); 3] = [
    // Retail `12-9_demonstorm2` (2026-09-27): the client asked for the next whisper
    // (`01_Whisper_Beach_06`, 5235) here 169.8 s in, after the cave; `POITag` `watchtower`.
    (
        "TriggerVol_12_Whisper6",
        Position {
            x: 7299.863,
            y: 2952.437,
            z: 70.25296,
        },
    ),
    // Retail `12a_msq_02_inntutorial`: the client asked for the inn whisper that follows this
    // area (5235) here 70.9 s in, at the accept by the town gate; 6.6 m from the
    // `Intro_Prydwen_IGC_Trigger` location that `12_raisealarm` gives as the other way in.
    (
        "12A_LeaveLochnir",
        Position {
            x: 7422.975,
            y: 3624.002,
            z: 104.22217,
        },
    ),
    // Retail `1126_0102_atoast`: the player took the quest 45.9 s in, came down the stairs into
    // the bar (49.9 s, 13165.6 6908.2), and turned it in to `1110_Barkeep` here 63.2 s in;
    // the `TaskGiveItem` before the area names the barkeep's place (13171.0 6902.1).
    (
        "TriggerVol_1126_Bar",
        Position {
            x: 13171.67,
            y: 6901.86,
            z: 149.73,
        },
    ),
];

/// Where a trigger area task waits for the player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TriggerArea {
    /// The tutorial level's volume of its tag.
    Volume(TriggerVolume),
    /// [`TRIGGER_RADIUS_M`] around its `OverrideLocation`, for a tag without a known volume.
    Around(Position),
}

impl TriggerArea {
    /// The area of a task of tag `tag` and `OverrideLocation` `location`, when the level's quest
    /// volume file has no volume of the tag: the tag's tutorial volume, else around the location,
    /// else around the tag's retail place ([`OPEN_WORLD_AREAS`]); `None` without any.
    fn of(tag: Option<&str>, location: Option<Position>) -> Option<Self> {
        tag.and_then(|tag| {
            TRIGGER_VOLUMES
                .iter()
                .find(|volume| volume.tag.eq_ignore_ascii_case(tag))
        })
        .map(|volume| Self::Volume(*volume))
        .or_else(|| location.map(Self::Around))
        .or_else(|| {
            tag.and_then(|tag| {
                OPEN_WORLD_AREAS
                    .iter()
                    .find(|(known, _)| known.eq_ignore_ascii_case(tag))
            })
            .map(|(_, at)| Self::Around(*at))
        })
    }

    /// A place in the area: the volume's capital, or the place it is around.
    pub(crate) fn spot(&self) -> Position {
        match self {
            Self::Volume(volume) => volume.at,
            Self::Around(at) => *at,
        }
    }

    /// Whether `position` is in the area.
    fn contains(&self, position: Position) -> bool {
        match self {
            Self::Volume(volume) => volume.contains(position),
            Self::Around(at) => at.horizontal_distance(position) <= TRIGGER_RADIUS_M,
        }
    }
}

/// Joins an NPC id to the state number in a conversation state id without its NPC
/// (`NPC_16195_State_3`).
const CONVERSATION_STATE_MARK: &str = "_State_";
/// Separates the numbers of an `OverrideLocation` cell.
const LOCATION_SEPARATOR: char = ' ';
/// The `FailOnCondition` of a `TaskTimer` that fails its branch: build 25810808 has it on two
/// timers (`09A_M15_SoulTrial_Fail`, `M_task_courier_timer_Xs`); 23 others carry "0", plain
/// timers (`01_SoleSurvivor_TaskTimer`).
const CONDITION_SET: &str = "1";
/// Milliseconds per second of a `TaskTimer` duration.
const MS_PER_SECOND: f64 = 1000.0;
/// The chance of a quest drop when its task names none, in percent.
const ALWAYS_PERCENT: u32 = 100;
/// The lowercase `StayActive` cells of a task that runs on when done (the sheets write `1` or
/// `true`).
const STAY_ACTIVE_CELLS: [&str; 2] = ["1", "true"];
/// The `TriggerAreaType` of an area task done when the player leaves its volume (retail sheets:
/// `Enter` or `Leave`; an empty cell is `Enter`).
const LEAVE_AREA_TYPE: &str = "Leave";

/// What a task waits for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TaskKind {
    /// Runs its children one after the other.
    Consecutive,
    /// Runs its children at once; done when one is done.
    Partial,
    /// Runs its children at once; done when all are done.
    Simple,
    /// Sets an achievement and is done.
    UnlockAchievement(String),
    /// Clears an achievement and is done.
    LockAchievement(String),
    /// Sets an achievement and is done; the achievement is cleared when the objective ends
    /// (`TaskTemporaryUnlockAchievement`; client: "unlocks an achievement when task is added, and
    /// locks it when the task is removed (progress begins completed, nothing progresses this
    /// task)").
    TemporaryUnlock(String),
    /// Done when the player's achievements meet the `ItemName` expression: one name, or names
    /// joined by `&&` and `||` with `!` (90 retail tasks, `95_s01_05_CROW_CanonAndCoin`,
    /// `Objective_Artifact_*`; [`crate::player_content::requirement_met`]).
    HasAchievement(String),
    /// Removes `TargetQty` of an item from the player and is done (all 104 `TaskRemoveItem`
    /// rows of build 25810808 carry a `TargetQty` of 1 to 7; the four
    /// `13A_SQ_28_BearUrine_Gift_BearPee*` tasks each take one of the same item).
    RemoveItem { item: String, count: u32 },
    /// Done after a time.
    Timer { duration_ms: u64 },
    /// A `TaskTimer` with `FailOnCondition`: at its end its branch fails, so it is never done.
    /// Retail `09A_M15_SoulTrial_Fail` (1 s, `FailOnCondition` 1) ends
    /// `09A_M15_Container_Trial_Fail_Check`, the branch beside the trial fight
    /// `09A_M15_Container_03` that fails the step of a player at the lighthouse who holds
    /// `09A_M15_Inside_SoulTrial` outside the trial. This sim has no task failure; Inferred: the
    /// branch never succeeds, so its partial container waits for the fight (live 2026-11-22
    /// 16:52:28: the timer ended the container and the quest went on without the trial).
    FailTimer,
    /// Done when the cinematic video of this id starts.
    CinematicStart(u32),
    /// Done when the cinematic video of this id ends.
    CinematicComplete(u32),
    /// Done when the in-game cutscene of this id ends.
    CutsceneComplete(u32),
    /// Done when the player comes into the area, or goes out of it when it waits for a
    /// `leave`; without an area, never.
    TriggerArea {
        /// The area of a tag with no volume in the level's quest volume file ([`TriggerArea::of`]).
        area: Option<TriggerArea>,
        /// It waits for the player to leave the volume (`TriggerAreaType` Leave).
        leave: bool,
        /// A place the player is in while in the area: the `TP_TargetTag` when the level's quest
        /// volume file holds a volume of it (the player's body is in such a volume); else, for
        /// a row with no `OverrideLocation` and no tutorial volume, its `POITag`, else its tag
        /// (a trigger area of a dungeon script by that name).
        place: Option<String>,
    },
    /// Done after `count` kills of mobs of the type; with a `place` (a `POITag`), only kills
    /// while the player is in it count (`EnforceLocationRequirement`); with a `game_mode` (its
    /// `GameModeId`, the perk tasks of the artifact objectives: `DungeonGreatCleave00`,
    /// `OutpostRush`), only kills in an instance of that game mode count (Inferred from the
    /// column: no capture shows a kill of such a task).
    KillContribution {
        enemy: String,
        count: u32,
        place: Option<String>,
        game_mode: Option<String>,
    },
    /// Done when the player gets the item (a tutorial weapon take's drop id, its
    /// `FailOnCondition`); without one, when it loots a container.
    HaveItem(Option<String>),
    /// Done when the player holds `count` of the item, in the bag or worn (`TaskHaveItems`, and
    /// a `TaskHaveAndReturnItems` with an `ItemName`); `returned`: the items go back at the
    /// turn-in. While it waits, `drop` drops the item into the loot bag of a kill or from a
    /// quest object ([`QuestDrop`]), and a container the player opens in its `chest`'s place
    /// drops it at the chest's chance.
    HaveItems {
        item: String,
        count: u32,
        returned: bool,
        drop: Option<QuestDrop>,
        chest: Option<ChestDrop>,
    },
    /// Done after the player gathered `count` of the item; a corpse of `drop`'s enemy that the
    /// player skins, or a quest object of `drop`'s gatherable that it gathers, drops it while it
    /// waits (`TaskGatherItems`), and so does a container it opens in its `chest`'s place at the
    /// chest's chance (retail Stone Cold Secrets and Swamp Perfume, 2026-10-03: each count came
    /// 10 to 40 ms after a loot container's gather). The turn-in takes a `returned` item back
    /// (`TaskGatherAndReturnItems`).
    GatherItems {
        item: String,
        count: u32,
        drop: Option<QuestDrop>,
        chest: Option<ChestDrop>,
        returned: bool,
    },
    /// Done when the player crafts the recipe of this id (`TaskCraftRecipe`).
    CraftRecipe(String),
    /// Done after `count` crafts of any of these recipe ids (`TASKCRAFTMULTIPLERECIPES`: its
    /// `ItemDropVC` lists them, the season 8 boxes `WeaponsBoxT4,ArmorBoxT4,...`). Each craft
    /// counts once; whether a batch counts its quantity is Unknown.
    CraftAnyRecipe { recipes: Vec<String>, count: u32 },
    /// Never done: a `TaskGameEvent` with no game event (`KillEnemyType`), which nothing fires.
    /// Designers use it as a map pin or a never-true wait beside the real step in a partial
    /// container (`95A_S02_T1_RiseoftheBeast_PinTask`, `99F_MSQ_ER_ReuniteFamily_UsePortal_IMPOSSIBLE`;
    /// beach-quests note: the slice-swap timer branch of `12_skinningknife` waits on
    /// `neverbetrue`, so the knife ends its partial container).
    Never,
    /// Done when the player equips the item.
    EquipItem(String),
    /// Done when the client opens the UI screen of this id.
    OpenUiScreen(u32),
    /// Done when the client finishes the conversation topic of this id (`TaskConversationTopic`:
    /// the `UIScreenTag` is the topic's `ConversationTopicID`, else the `TaskID` is; retail
    /// completes it at the 5397 that names it, conversation-notify note section 1.3). Observed:
    /// the tag is a `ConversationTopicID` in 418 of the 433 rows, the `TaskID` in 2; the live
    /// client's 5397 for `12_demonstorm_02_TalkTo_Grace` named `0308314e`, the CRC-32 of its tag
    /// `01_Grace_Goodbye_MB` (login-world-entry-01).
    ConversationTopic(u32),
    /// Done while the player is in a point of interest of one of these `POITag`s
    /// (`TaskGoToPOITag`; the cell can list several, `,`-separated: `95A_S02_VoicesoftheDesert`
    /// names six crow's nests).
    GoToPoi(Vec<String>),
    /// Done while the player is out of every point of interest of this `POITag`
    /// (`TaskExitPOITag`).
    ExitPoi(String),
    /// Fires the game event of this id and is done (`TaskTriggerGameEvent`: its whisper plays on
    /// the client).
    TriggerGameEvent(String),
    /// Done after `count` game events of this id (`TaskGameEvent` with a `KillEnemyType`: the
    /// gathers of a quest object).
    GameEvent { event: String, count: u32 },
    /// Done after `count` interacts with an object whose interact tag is `tag` (`TaskInteract`;
    /// client: "When a player performs interact that has an InteractTag that matches this
    /// string, we will increment progress"). Retail: the vault step of `12A_MSQ_03` was done 49
    /// ms after the storage interaction ended (vault capture 2026-09-27, 57.548 s and 57.597 s).
    Interact { tag: String, count: u32 },
    /// Done after the player gathered `count` of the item from gatherables (`TaskRequireGatherItems`;
    /// client: "only increments progress when the player actually gathers something, not just
    /// when they already have the items in their inventory").
    RequireGather { item: String, count: u32 },
    /// Done after `count` gathers of the cyclic gatherable `cyclic` (a `VariantID`) in its state
    /// `state` (`TaskGatherCyclicState`, `ItemDropProbability` the state; client: "increments
    /// progress when the player gathers the specified cyclic gatherable state"). Retail
    /// (`09a_m13_attunestaff`): the gather of `09A_M13_ArcaneRitual_0` (state 0) began at
    /// 159.051 s and its step was done at 160.135 s, the gather of state 1 at 166.851 s and its
    /// step at 167.919 s.
    CyclicState {
        cyclic: String,
        state: u32,
        count: u32,
    },
    /// Done after `count` uses of this item (`TaskUseItems`; client: "The player needs to use the
    /// specific item"): a quest potion (`09A_S0_SporeElixir`).
    UseItems { item: String, count: u32 },
    /// Starts the objective of this id and is done when it ends (`TaskObjective`; client: "adds
    /// an additional objective to the player, and tracks it through until completion"): the
    /// steps of the weapon quest chains and the faction hand-offs.
    Objective(String),
    /// Done while the player is in territory `territory` (`TaskGoToTerritory`; client: "Variant
    /// of TaskGoTo that sends a player to a territory"), and in the point of interest `poi` when
    /// it has one (`TaskGoToPOITagOnTerritory`: "a poi on a specific territory").
    GoToTerritory { territory: u32, poi: Option<String> },
    /// Done when the player starts a talk with NPC `npc` (`TaskConversationState`; client: "Task
    /// that completes when the player enters a particular conversation state"). Retail
    /// (`12a_side_07_forgering`): the talk with `@12_JeongIseul` started at 220.660 s, the server
    /// accepted it at 220.684 s and the step was done at 220.696 s.
    ConversationState(String),
    /// Done while the player's level is at least `target` (`TaskHaveLevel`; client: "Succeeds if
    /// player is/achieves target level. If ItemName is provided for target Categorical
    /// Progression Id, then target level within that progression succeeds"): the character's
    /// level without a `progression`, else that progression's rank, or its points with
    /// `points` (`ShouldCheckPoints`).
    HaveLevel {
        progression: Option<String>,
        target: u32,
        points: bool,
    },
    /// Done once the player stayed `duration_ms` in its `POITag` (`PatrolTask`; client: "Variant of
    /// TaskGoTo that completes once the player is in the location of a given duration"). A
    /// leave starts the stay again (Inferred: "is in the location" for the whole time).
    Patrol { place: String, duration_ms: u64 },
    /// Done when the player enters the game mode of this id (`TaskGameMode`; client: "Task that
    /// progresses when the player enters the target Game Mode").
    GameMode(String),
    /// Gives the player `count` of the item when it starts, and is done (`TaskGiveItem`;
    /// client: "Gives the player an item and may remove it"). `taken`: the item goes back when
    /// the quest ends (`TaskGiveAndTakeItem`; client: "Is removed upon completion"; Inferred: at
    /// the quest's end, since the task itself ends when it gives).
    GiveItem {
        item: String,
        count: u32,
        taken: bool,
    },
    /// Done after `count` of this step of fishing (`TaskFishingEquip`, `TaskFishingCast`,
    /// `TaskFishingHook`, `TaskFishingReel`: the steps the fishing tutorial quests teach).
    Fishing { step: FishingStep, count: u32 },
    /// Done after `count` catches that [`FishCatchRule`] takes (`TaskFishingCatchFish`,
    /// `TaskFishingCatchAnyFish`, `TaskFishingCatchLength`, `TaskFishingCatchWeight`,
    /// `TaskFishingHotspotAny`).
    CatchFish { rule: FishCatchRule, count: u32 },
    /// Done after the player salvaged `count` of the item (`TaskSalvageItem`).
    Salvage { item: String, count: u32 },
    /// Done after `count` crafts of an item of this family (`TaskCraftWeaponFamily`: its
    /// `CraftingRecipeID` names the weapon mastery, `SwordAbilityTable`, of any sword).
    CraftFamily {
        family: String,
        /// The task's `ItemName`: the item a player makes for it (`1hSwordT2`).
        item: Option<String>,
        count: u32,
    },
    /// Done while the player holds `count` items of this family (`TaskHaveItemsWithWeaponFamily`:
    /// a weapon mastery; `TaskHaveItemsWithItemFamily`: an `ItemClass` tag, `FishingTreasure`).
    HaveFamily { family: String, count: u32 },
    /// Done after `count` finished performances of this song (`TaskPerformSong`: its
    /// `ItemName` is the `SongId`, `WaltzEasy`), near its `OverrideLocation` when it has one
    /// (`13_Summer_09_PlayWithBand_playLocation1`).
    PerformSong {
        song: String,
        near: Option<TriggerArea>,
        count: u32,
    },
    /// Done when the player finishes an instance of this game mode (`TaskCompleteDungeon`:
    /// `DungeonGreatCleave00`): every encounter of its script done.
    CompleteGameMode(String),
    /// Counts the sections of this quick course the player passes and is done at its finish
    /// (`TaskQuickCourse`: its `ItemName` is the `QuickCourseId`, `EF_Tour_0`; retail
    /// `ef_tour_0-Hermit-s-Rally` ended the course with 6065 at the finish node).
    QuickCourse(String),
    /// Done when the player passes section `section` of this quick course
    /// (`TASKQUICKCOURSECHECKPOINT`: hidden, its `MinGearScore` the section, Inferred: 8 and 7
    /// on `17ZQ_QuickCourse_Silkfoot_Aster` of 9 sections, 9 on `MarAmar_Werewolf` of 10).
    QuickCourseSection { course: String, section: u32 },
    /// Done while the decoration score of the player's best house is at least `target`
    /// (`TaskHouseScore`: `1225_0201_d_01_PurchaseHouse`, target 1, client text
    /// `1225_0201_majorpurchase_purchase_house` "Buy a house and raise your decoration score
    /// above 1"; the decoration score is the housing state's (2768), the `RankingPoints` of the
    /// placed furniture, 1.68 to 3.36 in the retail housing ledgers, 0 for a new or overdue
    /// house). Inferred: the target is met at the score itself, as every other `TargetQty` is;
    /// no captured character had the quest.
    HouseScore(u32),
    /// Done when the player picks a faction (`TaskChooseFaction`: its `ItemName` is the faction
    /// representative, `9814_Beyza`, whose `Faction_Selection` service sends the pick; retail
    /// `Hive_join_yellow_faction_quest` completed the objective in the bundle after the 3161).
    ChooseFaction,
    /// Done after the player dies `count` times (`TaskDie`).
    Die { count: u32 },
    /// Done after the player's faction took `count` faction control points of territory
    /// `territory` (any territory without one) with the player in the capture
    /// (`TaskControlPoint`; client: "Task that tracks the state of a faction's territory
    /// possession"; its mission text is "Capture a Faction Control Point in {TerritoryID} for
    /// the Marauders", and `TerritoryIDOverride` of the mission row names the territory).
    /// Inferred: the step counts a take, and only for the players that took the point; no
    /// retail capture holds this step.
    ControlPoint { territory: Option<u32>, count: u32 },
    /// A task whose row names nothing to wait for (an empty cell its type needs: the item of
    /// `01_SoleSurvivor_GiveItem1`, the place of ten `TaskGoToPOITag` rows): done at once, as
    /// retail runs `01_SoleSurvivor_GiveItem1` (the real tutorial run test below).
    Empty,
    /// A puzzle of a server slayer script (`TaskSlayerScript`, the script in `ItemName`, such
    /// as `PuzzleMSQGong`): done when the sim solves that puzzle for the player
    /// ([`Event::PuzzleSolved`], `crate::world::puzzles`).
    SlayerScript(String),
    /// A task type this server does not run yet (emotes): never done, so
    /// its quest waits and pays no reward; its start logs it.
    NotRun(String),
}

impl TaskKind {
    /// Whether a task of the kind is done at its start ([`ObjectiveRun::activate`]): it sets or
    /// clears an achievement, removes or gives an item, fires a game event, or waits for
    /// nothing.
    pub(crate) fn ends_at_start(&self) -> bool {
        matches!(
            self,
            Self::UnlockAchievement(_)
                | Self::LockAchievement(_)
                | Self::TemporaryUnlock(_)
                | Self::RemoveItem { .. }
                | Self::GiveItem { .. }
                | Self::TriggerGameEvent(_)
                | Self::Empty
        )
    }

    /// The name of the kind (`KillContribution`), without what it waits for.
    pub(crate) fn name(&self) -> String {
        format!("{self:?}")
            .split(|letter: char| !letter.is_alphanumeric())
            .next()
            .unwrap_or_default()
            .to_owned()
    }
}

/// A step of fishing that a fishing task counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FishingStep {
    /// The pole came out (`FishingEquipped`).
    Equip,
    /// The bobber landed in water (`CastHitWater`).
    Cast,
    /// The hook was set on a fish (`HookHit`).
    Hook,
    /// The player reeled a hooked fish in (`ReelingActive`).
    Reel,
}

/// Which catches a fishing catch task counts.
#[derive(Debug, Clone, PartialEq)]
pub struct FishCatchRule {
    /// The item caught; `None`: any fish.
    pub(crate) item: Option<String>,
    /// The least length and weight (`TargetThreshold`).
    pub(crate) min_length: Option<f32>,
    pub(crate) min_weight: Option<f32>,
    /// Only catches at a hotspot count.
    pub(crate) hotspot: bool,
    /// The quest fish the task's item is: it bites while the task waits.
    drop: Option<FishDrop>,
}

impl FishCatchRule {
    /// Any fish anywhere.
    const ANY: Self = Self {
        item: None,
        min_length: None,
        min_weight: None,
        hotspot: false,
        drop: None,
    };

    /// The water loot tag in which its quest fish bites; `None`: any water, or no quest fish.
    pub(crate) fn water(&self) -> Option<&str> {
        self.drop.as_ref()?.water.as_deref()
    }

    /// The territory in which its quest fish bites; `None`: any, or no quest fish.
    pub(crate) fn territory(&self) -> Option<u32> {
        self.drop.as_ref()?.territory
    }

    /// Whether it takes `catch`.
    fn takes(&self, catch: &FishCaught<'_>) -> bool {
        self.item
            .as_deref()
            .is_none_or(|item| item.eq_ignore_ascii_case(catch.item))
            && self.min_length.is_none_or(|least| catch.length >= least)
            && self.min_weight.is_none_or(|least| catch.weight >= least)
            && (!self.hotspot || catch.hotspot)
    }
}

/// The quest fish of a catch task: a bite in its water and territory is the task's item at its
/// chance (`ItemDropProbability`). Quest fish (`0223_0101_HookedSquid`, `16_Side_11_TastyFish`)
/// have `FishingCatchables` rows and no loot table row: only the task makes them bite.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FishDrop {
    percent: u32,
    /// The water tag (`LootTag`); `None`: any water.
    water: Option<String>,
    /// The territory (`TerritoryID`); `None`: any.
    territory: Option<u32>,
    /// `GuranteedDropAttempts`: the bites without the quest fish after which the next bite is it
    /// (Observed: retail `16_side_11_feedifrit`, `GuranteedDropAttempts` 5 at 35 %: five catches
    /// of other fish, 132.6 s to 239.9 s, then the quest fish at the sixth, 272.1 s).
    guaranteed_after: Option<u32>,
}

/// The item a mission task adds when the player opens a container (a loot crate) in its place
/// (`ChestDropProbability`, a mission's `TaskHaveAndReturnChestDropProbabilityOverride`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChestDrop {
    /// Its chance in percent.
    pub(crate) percent: u32,
    /// The `POITag` the container must be in; `None`: anywhere.
    pub(crate) place: Option<String>,
}

/// The item a task adds when the player kills or skins one of its enemies or gathers one of its
/// quest objects.
///
/// **Observed** (retail side quest captures, 2026-10-02 to 2026-10-03): a have-and-return task
/// drops its item into the loot bag of the enemy it names, also for skinnable mobs (white wolves
/// of `0332_0103_d_02_Task_KillCollect`, boars of `13A_SQ_18_KillBoar_Task_KillToken`, the
/// grizzly of `02A_Side06_02_GetRing`: the task counted 30 to 50 ms after each loot bag use);
/// a gather-and-return task drops it at the skinning of the corpse (the pig of
/// `1127_0102_GatherMeat1`: after a gather of the corpse); both drop it at the gather of a quest
/// object (`12A_Side_09_CollectGlass_CollectGlass`, the cactus list of
/// `16_Side_25_01_01_Have_7_CactusFlower`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuestDrop {
    /// `ItemDropVC`: the enemy types, as a kill task names one, or the `GatherableID`s of quest
    /// objects (`MSQ_Treasure_A`); the cell is a comma list (`AngryEarth,Blighted`, five cactus
    /// sizes).
    pub(crate) sources: Vec<String>,
    /// `ItemDropProbability`, in percent.
    pub(crate) percent: u32,
    /// The `POITag` the player must be in (`EnforceLocationRequirement`), as a kill task's place.
    pub(crate) place: Option<String>,
}

/// Where a quest drop comes from ([`QuestDrop`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropFrom {
    /// The skinning of a corpse: a gather task's drop.
    Skin,
    /// The loot bag of a kill: an item task's drop.
    LootBag,
    /// The gather of a quest object: the drop of both.
    QuestObject,
}

impl QuestDrop {
    /// Whether a mob of `vitals_id`, `categories` and spawn categories `spawn_categories` is one
    /// of its enemies ([`kills_count`]).
    fn names_mob(&self, vitals_id: &str, categories: &[String], spawn_categories: &[u32]) -> bool {
        self.sources
            .iter()
            .any(|enemy| kills_count(enemy, vitals_id, categories, spawn_categories))
    }

    /// Whether gatherable `gatherable` is one of its quest objects.
    fn names_gatherable(&self, gatherable: &str) -> bool {
        self.sources
            .iter()
            .any(|source| source.eq_ignore_ascii_case(gatherable))
    }
}

/// One task of a tree.
#[derive(Debug, Clone, PartialEq)]
struct Task {
    id: String,
    kind: TaskKind,
    /// Its row's `InteractTag`, of any task type: while the task is active, the interacts with
    /// this tag that are only on quest are open to the player ([`ObjectiveRun::enables_interact`]).
    interact_tag: Option<String>,
    /// Its row's `GameModeID`, of any task type: the instance game mode it is played in
    /// (`99F_MSQ_ER_FightLiang_KillLiang` a game event, `09A_M15_TriggerArea_TrialEnter` a
    /// trigger area), which a player enters first ([`ObjectiveRun::task_game_mode`]).
    game_mode: Option<String>,
    stay_active: bool,
    parent: Option<usize>,
    children: Vec<usize>,
}

/// The task tree of one objective, built from the content.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectiveTree {
    /// Depth first; the root is task 0.
    tasks: Vec<Task>,
    /// Each task's number on the wire: its place when the tree is walked children first
    /// (objectives-state note, section 4: the root is last).
    wire_index: Vec<u8>,
}

/// The `ObjectiveTasks` fields one task needs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskRow {
    /// `TaskID`.
    pub task_id: String,
    /// `Type`.
    pub kind: String,
    /// `ItemName`.
    pub item_name: Option<String>,
    /// `TargetQty`.
    pub target_qty: Option<i64>,
    /// `Duration` in seconds.
    pub duration: Option<f64>,
    /// `OverrideLocation`: "x y z".
    pub override_location: Option<String>,
    /// `KillEnemyType`.
    pub kill_enemy_type: Option<String>,
    /// `UIScreenTag`.
    pub ui_screen_tag: Option<String>,
    /// `SubTask` ids in order.
    pub sub_tasks: Vec<String>,
    /// `TP_TargetTag`: the trigger volume of an area task.
    pub target_tag: Option<String>,
    /// `CraftingRecipeID`.
    pub crafting_recipe_id: Option<String>,
    /// `ItemDropVC`.
    pub item_drop_vc: Option<String>,
    /// `ItemDropProbability`.
    pub item_drop_probability: Option<i64>,
    /// `POITag`: the point of interest of a go-to or exit task.
    pub poi_tag: Option<String>,
    /// `TriggerAreaType`: `Enter` or `Leave` for an area task.
    pub trigger_area_type: Option<String>,
    /// `FailOnCondition`. On a `TaskHaveAndReturnItems` with no `ItemName`, this is the weapon
    /// drop the task belongs to (`2hGreatSwordDropT2` on the greatsword take).
    pub fail_on_condition: Option<String>,
    /// `InteractTag`.
    pub interact_tag: Option<String>,
    /// `GameModeId`.
    pub game_mode_id: Option<String>,
    /// `ShouldCheckPoints`.
    pub should_check_points: bool,
    /// `ChestDropProbability`.
    pub chest_drop_probability: Option<i64>,
    /// `EnforceLocationRequirement`: the task counts only in its `POITag`.
    pub enforce_location: bool,
    /// `StayActive`: the task runs on when it is done.
    pub stay_active: bool,
    /// `TerritoryID`: the territory of a go-to-territory task (`0` names none).
    pub territory_id: Option<u32>,
    /// `LootTag`: the water (`Fresh` or `Salt`) a fishing task's quest fish bites in.
    pub loot_tag: Option<String>,
    /// `TargetThreshold`: the least length or weight of a fish a fishing task counts.
    pub target_threshold: Option<f64>,
    /// `MinGearScore`: of a quick course checkpoint task, the section it waits for.
    pub min_gear_score: Option<i64>,
    /// `GuranteedDropAttempts`: of a catch task, the bites without its quest fish after which
    /// the next bite is the quest fish.
    pub guaranteed_drop_attempts: Option<i64>,
}

/// Every task row with an index by lowercase task id, made once for the trees of many
/// objectives.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskBook {
    rows: Vec<TaskRow>,
    by_id: HashMap<String, usize>,
    /// The lowercase tags of the level's quest volumes ([`Self::with_volume_tags`]).
    volume_tags: HashSet<String>,
}

/// The lowercase `Type` of a task that starts and tracks another objective (`TaskObjective`).
const OBJECTIVE_TASK_KIND: &str = "taskobjective";

impl TaskBook {
    /// Whether a `TaskObjective` row names objective `objective` (any case): such a task
    /// starts it.
    pub(crate) fn tracks_objective(&self, objective: &str) -> bool {
        self.rows.iter().any(|row| {
            row.kind.eq_ignore_ascii_case(OBJECTIVE_TASK_KIND)
                && row
                    .item_name
                    .as_deref()
                    .is_some_and(|tracked| tracked.eq_ignore_ascii_case(objective))
        })
    }

    /// The book of `rows`.
    pub fn new(rows: Vec<TaskRow>) -> Self {
        let by_id = rows
            .iter()
            .enumerate()
            .map(|(index, row)| (row.task_id.to_lowercase(), index))
            .collect();
        Self {
            rows,
            by_id,
            volume_tags: HashSet::new(),
        }
    }

    /// The same book for a level whose quest volume file holds volumes of the tags
    /// `volume_tags` (lowercase): a `TaskTriggerArea` of such a tag waits for the player in the
    /// tag's volumes, not around its `OverrideLocation` ([`TaskKind::TriggerArea`]).
    #[must_use]
    pub fn with_volume_tags(mut self, volume_tags: HashSet<String>) -> Self {
        self.volume_tags = volume_tags;
        self
    }

    /// The tree under task `root`, as [`ObjectiveTree::build`].
    pub fn tree(&self, root: &str) -> Option<ObjectiveTree> {
        self.tree_with(root, |_| None)
    }

    fn row(&self, id: &str) -> Option<&TaskRow> {
        self.by_id
            .get(&id.to_lowercase())
            .and_then(|index| self.rows.get(*index))
    }

    /// The tree under task `root` with each row that `changed` gives a new value for replaced
    /// by it (a mission's overrides of its objective template).
    pub fn tree_with(
        &self,
        root: &str,
        changed: impl Fn(&TaskRow) -> Option<TaskRow>,
    ) -> Option<ObjectiveTree> {
        let mut replaced = HashMap::new();
        let mut pending = vec![root.to_lowercase()];
        while let Some(id) = pending.pop() {
            let Some(row) = self.row(&id) else {
                continue;
            };
            if replaced.contains_key(&id) {
                continue;
            }
            pending.extend(row.sub_tasks.iter().map(|child| child.to_lowercase()));
            replaced.insert(id, changed(row));
        }
        ObjectiveTree::build_with(
            &|id| {
                let id = id.to_lowercase();
                match replaced.get(&id) {
                    Some(Some(row)) => Some(row),
                    _ => self.row(&id),
                }
            },
            root,
            &self.volume_tags,
        )
    }
}

/// The task rows of `tables`.
pub fn task_rows(tables: &Tables) -> Vec<TaskRow> {
    tables
        .objective_tasks
        .iter()
        .flat_map(|table| &table.rows)
        .map(|row| TaskRow {
            task_id: row.task_id.clone(),
            kind: row.r#type.clone(),
            item_name: row.item_name.clone(),
            target_qty: row.target_qty,
            duration: row.duration,
            override_location: row.override_location.clone(),
            kill_enemy_type: row.kill_enemy_type.clone(),
            ui_screen_tag: row.ui_screen_tag.clone(),
            sub_tasks: row.sub_task.values().cloned().collect(),
            target_tag: row.tp_target_tag.clone(),
            crafting_recipe_id: row.crafting_recipe_id.clone(),
            item_drop_vc: row.item_drop_vc.clone(),
            item_drop_probability: row.item_drop_probability,
            poi_tag: row.poi_tag.clone(),
            trigger_area_type: row.trigger_area_type.clone(),
            fail_on_condition: row.fail_on_condition.clone(),
            interact_tag: row.interact_tag.clone(),
            game_mode_id: row.game_mode_id.clone(),
            should_check_points: row.should_check_points.unwrap_or_default(),
            chest_drop_probability: row.chest_drop_probability,
            enforce_location: row.enforce_location_requirement.unwrap_or_default(),
            territory_id: row
                .territory_id
                .as_deref()
                .and_then(|cell| cell.trim().parse().ok())
                .filter(|territory| *territory != 0),
            stay_active: row
                .stay_active
                .as_deref()
                .is_some_and(|cell| STAY_ACTIVE_CELLS.contains(&cell.to_lowercase().as_str())),
            loot_tag: row.loot_tag.clone(),
            target_threshold: row.target_threshold,
            min_gear_score: row.min_gear_score,
            guaranteed_drop_attempts: row.guranteed_drop_attempts,
        })
        .collect()
}

/// The game events (lowercase ids) that a `TaskGameEvent` of `rows` counts.
pub fn counted_game_events(rows: &[TaskRow]) -> HashSet<String> {
    rows.iter()
        .filter_map(|row| match kind_of(row, &HashSet::new()) {
            TaskKind::GameEvent { event, .. } => Some(event.to_lowercase()),
            _ => None,
        })
        .collect()
}

/// The sources (lowercase ids) that the item tasks of `rows` drop from (`ItemDropVC`): the
/// gatherables of their quest objects among them ([`ObjectiveRun::gather_drops`]).
pub fn quest_drop_sources(rows: &[TaskRow]) -> HashSet<String> {
    rows.iter()
        .filter_map(|row| match kind_of(row, &HashSet::new()) {
            TaskKind::GatherItems {
                drop: Some(drop), ..
            }
            | TaskKind::HaveItems {
                drop: Some(drop), ..
            } => Some(drop.sources),
            _ => None,
        })
        .flatten()
        .map(|source| source.to_lowercase())
        .collect()
}

/// A location cell "x y z"; `None` when it is not three numbers.
fn location_of(cell: &str) -> Option<Position> {
    let mut numbers = cell
        .split(LOCATION_SEPARATOR)
        .filter(|part| !part.is_empty())
        .map(str::parse::<f32>);
    let position = Position {
        x: numbers.next()?.ok()?,
        y: numbers.next()?.ok()?,
        z: numbers.next()?.ok()?,
    };
    numbers.next().is_none().then_some(position)
}

/// The mark before a weapon id in an archetype item (`SwordsmanArchetype_2hGreatsword`).
const ARCHETYPE_MARK: &str = "archetype_";
/// A one-handed weapon id starts with this (`1hRapierDropT2`).
const ONE_HAND_MARK: &str = "1h";
/// A two-handed weapon id starts with this (`2hGreatSwordDropT2`).
const TWO_HAND_MARK: &str = "2h";
/// The drop-tier tail of a weapon take's `FailOnCondition` (`DropT2`).
const DROP_TIER_MARK: &str = "dropt";
/// The lost-tier tail of the same kind of id (`LostT2`).
const LOST_TIER_MARK: &str = "lostt";

/// The weapon family of `id`, without hand, archetype, or tier (`greatsword` from
/// `SwordsmanArchetype_2hGreatsword` and from `2hGreatSwordDropT2`). `None` when `id` is not a
/// handed weapon id.
fn weapon_family(id: &str) -> Option<String> {
    let lower = id.to_ascii_lowercase();
    let core = lower
        .rsplit_once(ARCHETYPE_MARK)
        .map_or(lower.as_str(), |(_, rest)| rest);
    let core = core.trim_end_matches(|letter: char| letter.is_ascii_digit());
    let core = core
        .strip_suffix(DROP_TIER_MARK)
        .or_else(|| core.strip_suffix(LOST_TIER_MARK))
        .unwrap_or(core);
    let family = core
        .strip_prefix(ONE_HAND_MARK)
        .or_else(|| core.strip_prefix(TWO_HAND_MARK))?;
    let family = family.trim_matches('_');
    (!family.is_empty()).then(|| family.to_owned())
}

/// Whether `task` is a simple container whose children are all weapon takes.
fn weapon_take_group(tree: &ObjectiveTree, task: &Task) -> bool {
    !task.children.is_empty()
        && task
            .children
            .iter()
            .all(|child| have_family(tree, *child).is_some())
}

/// The weapon family of a have-item task.
fn have_family(tree: &ObjectiveTree, index: usize) -> Option<String> {
    match &tree.tasks.get(index)?.kind {
        TaskKind::HaveItem(Some(id)) => weapon_family(id),
        _ => None,
    }
}

/// The kind of `row`. The type cell's case varies (Observed: `TASKUNLOCKACHIEVEMENT` and
/// `TasklockAchievement` in the objective task sheets), so it is matched without case.
/// The kind of the task of `row` in a level whose quest volume file holds volumes of the
/// lowercase tags `volume_tags`.
fn kind_of(row: &TaskRow, volume_tags: &HashSet<String>) -> TaskKind {
    let item = || row.item_name.clone().unwrap_or_default();
    let crc = || lowercase_crc32(&item());
    let count = row
        .target_qty
        .and_then(|qty| u32::try_from(qty).ok())
        .unwrap_or(1)
        .max(1);
    let filled = |cell: &Option<String>| cell.clone().filter(|text| !text.is_empty());
    let place = || row.enforce_location.then(|| filled(&row.poi_tag)).flatten();
    // A drop with no `ItemDropVC` comes from the objects of its `InteractTag` (retail
    // `04a_side04_06_getflowers`: each gather of `04A_Side04_01_Flowers`, whose variant sets
    // `IO_04A_Side04_01_Flowers`, raised `04A_Side04_06_02_Task_RetrieveFlowersFromIO` by one).
    let drop = || {
        let mut sources = categories_of(row.item_drop_vc.as_deref().unwrap_or_default());
        if sources.is_empty()
            && row.item_drop_probability.is_some_and(|percent| percent > 0)
            && let Some(tag) = filled(&row.interact_tag)
        {
            sources.push(tag);
        }
        (!sources.is_empty()).then(|| QuestDrop {
            sources,
            percent: row
                .item_drop_probability
                .and_then(|percent| u32::try_from(percent).ok())
                .unwrap_or(ALWAYS_PERCENT),
            place: place(),
        })
    };
    let chest = || {
        row.chest_drop_probability
            .and_then(|percent| u32::try_from(percent).ok())
            .filter(|percent| *percent > 0)
            .map(|percent| ChestDrop {
                percent,
                place: place(),
            })
    };
    // A gather row that names no item waits for nothing (`Quest_28004_Task_4` and
    // `Quest_28005_Task_3`: no `ItemName`, `TargetQty` 0). Observed, retail `quest_28004` and
    // `quest_28005`: the client completed both quests (1,160.958 s and 1,036.608 s), so the row
    // did not hold them. Inferred: it is done at once, as the other rows with nothing to wait
    // for.
    let gather = |returned| match filled(&row.item_name) {
        Some(item) => TaskKind::GatherItems {
            item,
            count,
            drop: drop(),
            chest: chest(),
            returned,
        },
        None => TaskKind::Empty,
    };
    let fishing = |step| TaskKind::Fishing { step, count };
    let catch = |rule| TaskKind::CatchFish { rule, count };
    // Lengths and weights are a few tens: the cast loses nothing.
    let threshold = || row.target_threshold.map(|threshold| threshold as f32);
    match row.kind.to_ascii_lowercase().as_str() {
        "consecutivetaskcontainer" => TaskKind::Consecutive,
        "partialtaskcontainer" => TaskKind::Partial,
        "simpletaskcontainer" => TaskKind::Simple,
        "taskunlockachievement" => TaskKind::UnlockAchievement(item()),
        "tasklockachievement" => TaskKind::LockAchievement(item()),
        "tasktemporaryunlockachievement" => TaskKind::TemporaryUnlock(item()),
        "taskachievement" => TaskKind::HasAchievement(item()),
        "taskslayerscript" => filled(&row.item_name).map_or_else(
            || TaskKind::NotRun(row.kind.clone()),
            TaskKind::SlayerScript,
        ),
        "taskremoveitem" => TaskKind::RemoveItem {
            item: item(),
            count,
        },
        "tasktimer" if row.fail_on_condition.as_deref().map(str::trim) == Some(CONDITION_SET) => {
            TaskKind::FailTimer
        }
        "tasktimer" => TaskKind::Timer {
            // Durations are a few seconds: the cast cannot overflow.
            duration_ms: (row.duration.unwrap_or_default().max(0.0) * MS_PER_SECOND) as u64,
        },
        "taskcinematicstart" => TaskKind::CinematicStart(crc()),
        "taskcinematiccomplete" => TaskKind::CinematicComplete(crc()),
        "taskcutscenecomplete" => TaskKind::CutsceneComplete(crc()),
        "tasktriggerarea" => {
            let location = row.override_location.as_deref().and_then(location_of);
            let tag = filled(&row.target_tag);
            let area = TriggerArea::of(tag.as_deref(), location);
            let leave = row
                .trigger_area_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case(LEAVE_AREA_TYPE));
            let tutorial_volume = matches!(area, Some(TriggerArea::Volume(_)));
            // The level's own volume of the tag is the area, whatever the row's location (the
            // map marker) and POI: the sim counts the player in a tag while its body is in a
            // volume of it ([`nw_world::collision::QuestVolume::holds_body`]).
            let level_volume = !tutorial_volume
                && tag
                    .as_ref()
                    .is_some_and(|tag| volume_tags.contains(&tag.to_lowercase()));
            // Without a location or a volume, the area is its POI, else its tag as a place (a
            // trigger area of a dungeon script by that name).
            let poi = (!leave).then(|| filled(&row.poi_tag)).flatten();
            let place = if level_volume {
                tag
            } else if location.is_none() && !tutorial_volume {
                poi.or(tag)
            } else {
                None
            };
            TaskKind::TriggerArea {
                area: area.filter(|_| !level_volume),
                leave,
                place,
            }
        }
        "taskkillcontribution" => TaskKind::KillContribution {
            enemy: row.kill_enemy_type.clone().unwrap_or_default(),
            count,
            place: place(),
            game_mode: filled(&row.game_mode_id),
        },
        // Retail takes the items back at the turn-in, for a quest as for a mission (the two
        // `MI_Alkahest` of `02A_Side02_02_02_02_Task_Fetch` left bag slot 175 at the turn-in of
        // Earth Will Provide, 2026-10-02; board capture 2026-06-13: two item changes 31 to 35 ms
        // after each 2461 turn-in). Its container chance adds to the container's own loot: the
        // tutorial chest's table gives one `PotionHealthT1`, and retail's bag got two at its open
        // (newchar-retail-2026-09-18, 216.9 s; `01_SoleSurvivor2_Tutorial_TakeChestLoot`, 100).
        "taskhaveandreturnitems" => match filled(&row.item_name) {
            Some(item) => TaskKind::HaveItems {
                item,
                count,
                returned: true,
                drop: drop(),
                chest: chest(),
            },
            // A row with only `FailOnCondition` watches that drop id (the seven tutorial weapon
            // takes); a row with neither is done by any container loot.
            None => TaskKind::HaveItem(filled(&row.fail_on_condition)),
        },
        // Retail `13a_sq_21_swampperfume`: five loot containers of `haunted_town_50216` (255.2 to
        // 304.0 s) gave the five laudanum of `13A_SQ_21_SwampPerfume_Task_Loot_Chests_Laudanum`
        // (`ChestDropProbability` 100); `1625_0502_scourgeaeonmadness` looted the bag of its
        // `Alligator_Black_62` (127.9 s) for the teeth of an `ItemDropVC` row.
        "taskhaveitems" => TaskKind::HaveItems {
            item: item(),
            count,
            returned: false,
            drop: drop(),
            chest: chest(),
        },
        "taskgatheritems" => gather(false),
        "taskgatherandreturnitems" => gather(true),
        "taskcraftrecipe" => {
            TaskKind::CraftRecipe(row.crafting_recipe_id.clone().unwrap_or_default())
        }
        "taskcraftmultiplerecipes" => {
            let recipes = categories_of(row.item_drop_vc.as_deref().unwrap_or_default());
            if recipes.is_empty() {
                TaskKind::Empty
            } else {
                TaskKind::CraftAnyRecipe { recipes, count }
            }
        }
        "taskgameevent" => filled(&row.kill_enemy_type).map_or(TaskKind::Never, |event| {
            TaskKind::GameEvent { event, count }
        }),
        "tasktriggergameevent" => {
            filled(&row.kill_enemy_type).map_or(TaskKind::Empty, TaskKind::TriggerGameEvent)
        }
        // A go-to with only a location (`03_SQ_04_WulfstanGlyphs_GoToKazu`) is done near it.
        "taskgotopoitag" => match (
            filled(&row.poi_tag),
            row.override_location.as_deref().and_then(location_of),
        ) {
            (Some(poi), _) => TaskKind::GoToPoi(
                poi.split(POI_TAG_SEPARATOR)
                    .map(str::trim)
                    .filter(|tag| !tag.is_empty())
                    .map(str::to_owned)
                    .collect(),
            ),
            (None, Some(location)) => TaskKind::TriggerArea {
                area: Some(TriggerArea::Around(location)),
                leave: false,
                place: None,
            },
            (None, None) => TaskKind::Empty,
        },
        "taskexitpoitag" => filled(&row.poi_tag).map_or(TaskKind::Empty, TaskKind::ExitPoi),
        "taskequipitem" => TaskKind::EquipItem(item()),
        "taskgamemode" => filled(&row.game_mode_id).map_or(TaskKind::Empty, TaskKind::GameMode),
        "taskconversationstate" => filled(&row.item_name)
            .or_else(|| {
                filled(&row.ui_screen_tag).and_then(|state| {
                    state
                        .rsplit_once(CONVERSATION_STATE_MARK)
                        .map(|(npc, _)| npc.to_owned())
                })
            })
            .map_or(TaskKind::Empty, TaskKind::ConversationState),
        "taskgototerritory" => {
            row.territory_id
                .map_or(TaskKind::Empty, |territory| TaskKind::GoToTerritory {
                    territory,
                    poi: None,
                })
        }
        "taskgotopoitagonterritory" => match (row.territory_id, filled(&row.poi_tag)) {
            (Some(territory), Some(poi)) => TaskKind::GoToTerritory {
                territory,
                poi: Some(poi),
            },
            _ => TaskKind::Empty,
        },
        "taskuseitems" => filled(&row.item_name)
            .map_or(TaskKind::Empty, |item| TaskKind::UseItems { item, count }),
        OBJECTIVE_TASK_KIND => filled(&row.item_name).map_or(TaskKind::Empty, TaskKind::Objective),
        "taskrequiregatheritems" => TaskKind::RequireGather {
            item: item(),
            count,
        },
        "taskgathercyclicstate" => {
            filled(&row.item_name).map_or(TaskKind::Empty, |cyclic| TaskKind::CyclicState {
                cyclic,
                state: row
                    .item_drop_probability
                    .and_then(|state| u32::try_from(state).ok())
                    .unwrap_or_default(),
                count,
            })
        }
        "taskhavelevel" => TaskKind::HaveLevel {
            progression: filled(&row.item_name),
            target: row
                .target_qty
                .and_then(|target| u32::try_from(target).ok())
                .unwrap_or_default(),
            points: row.should_check_points,
        },
        // A patrol without its place is a PvP mission template (`PVP_task_patrol`): not run.
        "patroltask" => filled(&row.poi_tag).map_or(TaskKind::NotRun(row.kind.clone()), |place| {
            TaskKind::Patrol {
                place,
                // Durations are whole minutes or less: the cast cannot overflow.
                duration_ms: (row.duration.unwrap_or_default().max(0.0) * MS_PER_SECOND) as u64,
            }
        }),
        // A give with an interact tag and no item (`12A_MSQ_24_DefeatGawain_CollectCrownItem`)
        // is done by the interact with its object.
        "taskgiveitem" => match (filled(&row.item_name), filled(&row.interact_tag)) {
            (Some(item), _) => TaskKind::GiveItem {
                item,
                count,
                taken: false,
            },
            (None, Some(tag)) => TaskKind::Interact { tag, count },
            (None, None) => TaskKind::Empty,
        },
        // The carried item is given at the task's start, also for a row with a
        // `ChestDropProbability`, and goes back when the quest ends. Observed in 21 retail
        // captures of such rows (`factionintro_marauders_vector`, `c91_fq_03_vector`,
        // `04a_side04_03_tohuntsman`, `1605_0501_miraclesmadness` and others): the task never
        // showed as active; it was complete in the same record as its start (the accept, or
        // the end of the sibling before it), with no container opened.
        "taskgiveandtakeitem" => match filled(&row.item_name) {
            None => TaskKind::Empty,
            Some(item) => TaskKind::GiveItem {
                item,
                count,
                taken: true,
            },
        },
        "taskinteract" => filled(&row.interact_tag)
            .map_or(TaskKind::Empty, |tag| TaskKind::Interact { tag, count }),
        "taskconversationtopic" => {
            let topic = filled(&row.ui_screen_tag).unwrap_or_else(|| row.task_id.clone());
            TaskKind::ConversationTopic(lowercase_crc32(&topic))
        }
        "taskopenuiscreen" => {
            TaskKind::OpenUiScreen(lowercase_crc32(row.ui_screen_tag.as_deref().unwrap_or("")))
        }
        "taskfishingequip" => fishing(FishingStep::Equip),
        "taskfishingcast" => fishing(FishingStep::Cast),
        "taskfishinghook" => fishing(FishingStep::Hook),
        "taskfishingreel" => fishing(FishingStep::Reel),
        "taskfishingcatchfish" => catch(FishCatchRule {
            item: filled(&row.item_name),
            drop: filled(&row.item_name)
                .and(row.item_drop_probability)
                .and_then(|percent| u32::try_from(percent).ok())
                .filter(|percent| *percent > 0)
                .map(|percent| FishDrop {
                    percent,
                    water: filled(&row.loot_tag),
                    territory: row.territory_id,
                    guaranteed_after: row
                        .guaranteed_drop_attempts
                        .and_then(|attempts| u32::try_from(attempts).ok())
                        .filter(|attempts| *attempts > 0),
                }),
            ..FishCatchRule::ANY
        }),
        "taskfishingcatchanyfish" => catch(FishCatchRule::ANY),
        "taskfishingcatchlength" => catch(FishCatchRule {
            min_length: threshold(),
            ..FishCatchRule::ANY
        }),
        "taskfishingcatchweight" => catch(FishCatchRule {
            min_weight: threshold(),
            ..FishCatchRule::ANY
        }),
        "taskfishinghotspotany" => catch(FishCatchRule {
            hotspot: true,
            ..FishCatchRule::ANY
        }),
        "tasksalvageitem" => {
            filled(&row.item_name).map_or(TaskKind::Empty, |item| TaskKind::Salvage { item, count })
        }
        "taskcraftweaponfamily" => {
            filled(&row.crafting_recipe_id).map_or(TaskKind::Empty, |family| {
                TaskKind::CraftFamily {
                    family,
                    item: filled(&row.item_name),
                    count,
                }
            })
        }
        "taskhaveitemswithweaponfamily" | "taskhaveitemswithitemfamily" => filled(&row.item_name)
            .map_or(TaskKind::Empty, |family| TaskKind::HaveFamily {
                family,
                count,
            }),
        "taskchoosefaction" => TaskKind::ChooseFaction,
        "taskquickcourse" => filled(&row.item_name).map_or(TaskKind::Empty, TaskKind::QuickCourse),
        "taskquickcoursecheckpoint" => match (
            filled(&row.item_name),
            row.min_gear_score
                .and_then(|section| u32::try_from(section).ok()),
        ) {
            (Some(course), Some(section)) => TaskKind::QuickCourseSection { course, section },
            _ => TaskKind::Empty,
        },
        "taskhousescore" => TaskKind::HouseScore(count),
        "taskdie" => TaskKind::Die { count },
        "taskcontrolpoint" => TaskKind::ControlPoint {
            territory: row.territory_id,
            count,
        },
        "taskcompletedungeon" => {
            filled(&row.game_mode_id).map_or(TaskKind::Empty, TaskKind::CompleteGameMode)
        }
        "taskperformsong" => {
            filled(&row.item_name).map_or(TaskKind::Empty, |song| TaskKind::PerformSong {
                song,
                near: row
                    .override_location
                    .as_deref()
                    .and_then(location_of)
                    .map(TriggerArea::Around),
                count,
            })
        }
        // A refining recipe is a crafting recipe of a refining station (`GypsumOrb` at the kiln).
        "taskrefinerecipe" => {
            filled(&row.crafting_recipe_id).map_or(TaskKind::Empty, TaskKind::CraftRecipe)
        }
        _ => TaskKind::NotRun(row.kind.clone()),
    }
}

/// The longest timer that counts as a step's fall-through, ms (**Inferred**: the timers beside
/// a monologue or a cinematic are some tens of seconds; a longer one is a time limit).
const FALL_THROUGH_TIMER_MS: u64 = 60_000;

impl ObjectiveTree {
    /// Whether task `index` is the reset branch of a step: a `TaskDie` beside another task in a
    /// `SimpleTaskContainer`. Observed (content bundle 25810808): each step of a PvP faction
    /// mission is such a container, `FM_02_PVP_Spy_Syndicate_first_ordie` with the dead drop
    /// `FM_02_PVP_Spy_Syndicate_first` and `M_task_die_reset`. Inferred from the ids (`_ordie`,
    /// `die_reset`; no retail capture of a death in such a step was read): the step ends when
    /// its other tasks are done, and a death puts them back to their start. Before, the step
    /// waited for the death too, so no PvP faction mission went past its first step (bot run
    /// 2026-11-24 06:23Z).
    pub(crate) fn resets_on_death(&self, index: usize) -> bool {
        let task = &self.tasks[index];
        matches!(task.kind, TaskKind::Die { .. })
            && task.parent.is_some_and(|parent| {
                let parent = &self.tasks[parent];
                matches!(parent.kind, TaskKind::Simple)
                    && parent
                        .children
                        .iter()
                        .any(|child| !matches!(self.tasks[*child].kind, TaskKind::Die { .. }))
            })
    }

    /// Whether a short timer ends task `index` for the player: its parent is a
    /// `PartialTaskContainer` (done with any one of its tasks) with a timer of at most
    /// [`FALL_THROUGH_TIMER_MS`] beside it. Build 25810808: `99E_MSQ_10_d_04_04_02_02a_container_monologueFallthru`
    /// holds the game event of Isabella's monologue and a timer of 35 s. Live 2026-11-25
    /// 17:48Z: the plan sent the bot to a fight for that event, the bot saw no mob for 45 s and
    /// gave the quest up, 3 s after the timer had ended the step.
    pub(crate) fn falls_through_by_timer(&self, index: usize) -> bool {
        let task = &self.tasks[index];
        !matches!(task.kind, TaskKind::Timer { .. })
            && task.parent.is_some_and(|parent| {
                let parent = &self.tasks[parent];
                matches!(parent.kind, TaskKind::Partial)
                    && parent.children.iter().any(|child| {
                        matches!(self.tasks[*child].kind, TaskKind::Timer { duration_ms }
                            if duration_ms <= FALL_THROUGH_TIMER_MS)
                    })
            })
    }

    /// Whether the server runs every task of the tree: none is of a type it does not run
    /// ([`TaskKind::NotRun`]), so the objective can end.
    pub fn runs(&self) -> bool {
        !self
            .tasks
            .iter()
            .any(|task| matches!(task.kind, TaskKind::NotRun(_)))
    }

    /// The tree under task `root` of `rows`; `None` when `root` is not a row. A sub-task that is
    /// not a row, or that is already one of its own parents, is left out.
    pub fn build(rows: &[TaskRow], root: &str) -> Option<Self> {
        let by_id: HashMap<String, &TaskRow> = rows
            .iter()
            .map(|row| (row.task_id.to_lowercase(), row))
            .collect();
        Self::build_with(
            &|id| by_id.get(&id.to_lowercase()).copied(),
            root,
            &HashSet::new(),
        )
    }

    /// The tree under task `root`, with `find` giving the row of a task id, in a level whose
    /// quest volume file holds volumes of the lowercase tags `volume_tags`.
    fn build_with<'r>(
        find: &dyn Fn(&str) -> Option<&'r TaskRow>,
        root: &str,
        volume_tags: &HashSet<String>,
    ) -> Option<Self> {
        let mut tree = Self {
            tasks: Vec::new(),
            wire_index: Vec::new(),
        };
        let mut path = Vec::new();
        tree.add(find, root, None, &mut path, volume_tags)?;
        tree.wire_index = vec![0; tree.tasks.len()];
        let mut next = 0;
        tree.number_children_first(0, &mut next);
        Some(tree)
    }

    /// Numbers task `index` after its children, from `next` on (the wire number is a `u8`; a
    /// tree of more than 256 tasks wraps).
    fn number_children_first(&mut self, index: usize, next: &mut usize) {
        for child in self.tasks[index].children.clone() {
            self.number_children_first(child, next);
        }
        self.wire_index[index] = *next as u8;
        *next += 1;
    }

    fn add<'r>(
        &mut self,
        find: &dyn Fn(&str) -> Option<&'r TaskRow>,
        id: &str,
        parent: Option<usize>,
        path: &mut Vec<String>,
        volume_tags: &HashSet<String>,
    ) -> Option<usize> {
        let key = id.to_lowercase();
        if path.contains(&key) {
            return None;
        }
        let row = find(&key)?;
        let index = self.tasks.len();
        self.tasks.push(Task {
            id: row.task_id.clone(),
            kind: kind_of(row, volume_tags),
            interact_tag: row.interact_tag.clone().filter(|tag| !tag.is_empty()),
            game_mode: row.game_mode_id.clone().filter(|mode| !mode.is_empty()),
            stay_active: row.stay_active,
            parent,
            children: Vec::new(),
        });
        path.push(key);
        let children: Vec<usize> = row
            .sub_tasks
            .iter()
            .filter_map(|child| self.add(find, child, Some(index), path, volume_tags))
            .collect();
        path.pop();
        self.tasks[index].children = children;
        Some(index)
    }

    /// Tasks in the tree.
    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    /// Whether the tree is empty.
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// The achievements its unlock tasks set, for good or until the objective ends.
    pub(crate) fn unlocks(&self) -> impl Iterator<Item = &str> {
        self.tasks.iter().filter_map(|task| match &task.kind {
            TaskKind::UnlockAchievement(achievement) | TaskKind::TemporaryUnlock(achievement) => {
                Some(achievement.as_str())
            }
            _ => None,
        })
    }

    /// The items its gather-and-return tasks take back at the turn-in, with their counts.
    pub fn returned_items(&self) -> Vec<(String, u32)> {
        self.tasks
            .iter()
            .filter_map(|task| match &task.kind {
                TaskKind::GatherItems {
                    item,
                    count,
                    returned: true,
                    ..
                }
                | TaskKind::HaveItems {
                    item,
                    count,
                    returned: true,
                    ..
                }
                | TaskKind::GiveItem {
                    item,
                    count,
                    taken: true,
                } => Some((item.clone(), *count)),
                _ => None,
            })
            .collect()
    }
}

/// A game event that can complete tasks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event<'a> {
    /// The player died.
    Died,
    /// The player's faction took a faction control point, and the player was one of the
    /// capturers.
    ControlPointTaken {
        /// The territory of the point.
        territory: u32,
    },
    /// A cinematic video started (CRC-32 of its lowercase id).
    CinematicStarted(u32),
    /// A cinematic video ended.
    CinematicEnded(u32),
    /// An in-game cutscene ended (CRC-32 of its lowercase name).
    CutsceneEnded(u32),
    /// The player killed a mob with these vitals id and categories.
    Killed {
        /// Its vitals id.
        vitals_id: &'a str,
        /// Its `VitalsCategories`.
        categories: &'a [String],
        /// Its spawner's category and that category's groups (CRC-32s of the lowercase ids).
        spawn_categories: &'a [u32],
    },
    /// The player is here.
    Moved(Position),
    /// The player got this many of this item.
    ItemGained {
        /// The item id.
        item: &'a str,
        /// How many.
        quantity: u32,
    },
    /// The player took all items of a container. `items` are the item ids that came out of it.
    ContainerLooted {
        /// The item ids.
        items: &'a [&'a str],
    },
    /// The player equipped this item.
    Equipped(&'a str),
    /// The client opened this UI screen (CRC-32 of its lowercase name).
    UiScreenOpened(u32),
    /// The client finished this conversation topic (CRC-32 of its lowercase id).
    TopicFinished(u32),
    /// The player got this achievement.
    AchievementSet(&'a str),
    /// The sim solved the puzzle of this slayer script for the player.
    PuzzleSolved(&'a str),
    /// The player crafted the recipe of this id.
    Crafted(&'a str),
    /// The game event of this id happened for the player: the gather of a quest object, or one
    /// that a task fired.
    GameEvent(&'a str),
    /// The player ended an interact with an object that has this interact tag.
    Interacted(&'a str),
    /// The player entered the game mode of this id (an instance of an expedition or a quest).
    GameModeEntered(&'a str),
    /// The player started a talk with the NPC of this id.
    Talked(&'a str),
    /// The player used one of this item.
    ItemUsed(&'a str),
    /// The player's objective of this id ended (now, or before it was asked for).
    ObjectiveDone(&'a str),
    /// The player got this many of this item from a gather.
    Gathered {
        /// The item id.
        item: &'a str,
        /// How many.
        quantity: u32,
    },
    /// The player gathered the cyclic gatherable of this variant id in this state.
    CyclicGathered {
        /// The cyclic gatherable's `VariantID`.
        cyclic: &'a str,
        /// Its state at the gather, from 0.
        state: u32,
    },
    /// The player's fishing took this step.
    Fishing(FishingStep),
    /// The player caught a fish.
    FishCaught(FishCaught<'a>),
    /// The player salvaged this many of this item.
    Salvaged {
        /// The item id.
        item: &'a str,
        /// How many.
        quantity: u32,
    },
    /// The player crafted an item of these families (its `ItemClass` tags and weapon mastery).
    CraftedFamilies(&'a [String]),
    /// The player finished an instance of the game mode of this id.
    GameModeCompleted(&'a str),
    /// The player joined or changed to this faction (`nw_content::factions`).
    FactionChosen(u8),
    /// The player passed section `section` (its index) of this quick course of `sections`; the
    /// last one is its finish.
    QuickCourseSection {
        /// The `QuickCourseId`.
        course: &'a str,
        /// The section's index.
        section: u32,
        /// The course's sections.
        sections: u32,
    },
    /// The player finished a performance of this song here.
    SongPerformed {
        /// The `SongId`.
        song: &'a str,
        /// Where the player stood.
        at: Position,
    },
}

/// A fish the player caught.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FishCaught<'a> {
    /// Its item id.
    pub item: &'a str,
    /// Its length, as its `FishingCatchables` range.
    pub length: f32,
    /// Its weight, as its `FishingCatchables` range.
    pub weight: f32,
    /// It bit at a hotspot.
    pub hotspot: bool,
}

/// Whether an item (its id) is of a family (an `ItemClass` tag or a weapon mastery).
pub type OfFamily<'a> = dyn Fn(&str, &str) -> bool + 'a;

/// The player's level of a progression id (`None`: the character), as its rank or its points.
pub type LevelOf<'a> = dyn Fn(Option<&str>, bool) -> Option<u32> + 'a;

/// What the player is now, for the tasks done while it is so.
#[derive(Clone, Copy)]
pub struct Facts<'a> {
    /// Its items: id, quantity, worn.
    pub held: &'a [(&'a str, u32, bool)],
    /// The `POITag`s of the points of interest it is in; `None` when the server does not know
    /// them, so no go-to or exit task is judged.
    pub places: Option<&'a [&'a str]>,
    /// Whether it has an achievement; `None` when the server does not know.
    pub achieved: Option<&'a dyn Fn(&str) -> bool>,
    /// Its level: the character's (counted from 1) without a progression id, else that
    /// progression's rank, or its points when asked; `None` when the server does not know it.
    pub level: Option<&'a LevelOf<'a>>,
    /// The territories (zones) it is in; `None` when the server does not know them.
    pub territories: Option<&'a [u32]>,
    /// Whether an item (its id) is of a family (an `ItemClass` tag or a weapon mastery); `None`
    /// when the server does not know, so no family task is judged.
    pub of_family: Option<&'a OfFamily<'a>>,
    /// The decoration score of its best house (0 without a house); `None` when the server does
    /// not know, so no house task is judged.
    pub house_score: Option<f32>,
}

/// Where a task the quest tracker shows stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    /// It runs.
    Running,
    /// It is done.
    Done,
    /// It is done and runs on (`StayActive`). Retail sent `CompleteActive` for each of 738 done
    /// `StayActive` tasks and `Complete` for none (40 open-world captures).
    DoneActive,
    /// It stopped undone: a branch of a partial container that another branch finished.
    Stopped,
}

/// A task the quest tracker shows: a task that is done, or that runs and has progress, or that
/// stopped after it had some (objectives-state note, section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskProgress {
    /// Its number on the wire (children first).
    pub index: u8,
    /// CRC-32 of the lowercase id.
    pub task: u32,
    /// Children done for a container; kills or items so far for a counting task; the sections of
    /// a ride; 1 for another task that is done.
    pub progress: u32,
    /// Where it stands.
    pub status: TaskStatus,
}

/// What the tree asks of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Set this achievement.
    Achievement(String),
    /// Clear this achievement.
    LockAchievement(String),
    /// Remove this many of this item from the player.
    RemoveItem(String, u32),
    /// Give the player this many of this item.
    GiveItem(String, u32),
    /// Fire this game event: its whisper plays and its reward goes to the player.
    GameEvent(String),
    /// Start the objective of this id for the player, as a chain step.
    StartObjective(String),
    /// This task is done.
    Done(String),
}

/// The state of one task in a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskState {
    /// Not started, or stopped because a partial container ended.
    Idle,
    /// Waiting: kills or items so far, and a timer's end.
    Active { progress: u32, due_ms: Option<u64> },
    /// Done.
    Done,
    /// Stopped with its progress kept: a later step of a consecutive container whose earlier
    /// stay-active equip step went back to waiting. Observed: retail sends such a task
    /// `Inactive` with its progress (`artifact_perk_unlock`, 0.603 s:
    /// `Task_Perk3_Artifact_Set3_MediumHead` progress 5, state 4, the item not worn). Inferred:
    /// it counts again from that progress when the item is worn again.
    Paused { progress: u32 },
}

/// One player's run of an objective tree.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectiveRun {
    tree: Arc<ObjectiveTree>,
    states: Vec<TaskState>,
    /// The tasks with progress, in the order they first had it (retail keeps an entry's place
    /// and adds new ones at the end).
    listed: Vec<usize>,
    /// The lowercase `POITag`s the player was in at the last [`ObjectiveRun::sync`]; `None`
    /// before one that knew them.
    places: Option<Vec<String>>,
    /// The sections of each done `TaskQuickCourse`, its tracker's last progress.
    course_sections: Vec<(usize, u32)>,
    /// The game mode of the instance the player is in ([`Event::GameModeEntered`]); `None` in
    /// the open world. A run that goes to another sim starts without one.
    game_mode: Option<String>,
    /// The player and quest of an open-world quest's run, for its progress log lines; `None`
    /// for a run that logs nothing (the tutorial's logs its own).
    owner: Option<RunOwner>,
}

/// The changes of a task its log line names.
const TASK_ACTIVE: &str = "active";
const TASK_DONE: &str = "done";

/// Whose open-world quest a run is: what its progress log lines name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOwner {
    /// The player's number.
    pub player: u64,
    /// The quest's `ObjectiveID`.
    pub quest: String,
}

impl ObjectiveRun {
    /// A run of `tree`, started at `now_ms`; the effects of its first tasks.
    pub fn start(tree: Arc<ObjectiveTree>, now_ms: u64) -> (Self, Vec<Effect>) {
        Self::begin(tree, now_ms, None)
    }

    /// [`ObjectiveRun::start`] for the open-world quest of `owner`: each task that starts or
    /// ends, and each event that a waiting task does not count, is one debug line.
    pub fn start_owned(
        tree: Arc<ObjectiveTree>,
        now_ms: u64,
        owner: RunOwner,
    ) -> (Self, Vec<Effect>) {
        Self::begin(tree, now_ms, Some(owner))
    }

    fn begin(
        tree: Arc<ObjectiveTree>,
        now_ms: u64,
        owner: Option<RunOwner>,
    ) -> (Self, Vec<Effect>) {
        let states = vec![TaskState::Idle; tree.tasks.len()];
        let mut run = Self {
            tree,
            states,
            listed: Vec::new(),
            places: None,
            course_sections: Vec::new(),
            game_mode: None,
            owner,
        };
        let mut effects = Vec::new();
        if !run.states.is_empty() {
            run.activate(0, now_ms, &mut effects);
        }
        (run, effects)
    }

    /// The run as a handoff carries it at `now_ms`.
    pub fn export(&self, now_ms: u64) -> QuestRun {
        QuestRun {
            tasks: self
                .states
                .iter()
                .map(|state| match *state {
                    TaskState::Idle => QuestTask::Idle,
                    TaskState::Active { progress, due_ms } => QuestTask::Active {
                        progress,
                        due_in_ms: due_ms.map(|due| due.saturating_sub(now_ms)),
                    },
                    TaskState::Done => QuestTask::Done,
                    TaskState::Paused { progress } => QuestTask::Paused { progress },
                })
                .collect(),
            listed: self
                .listed
                .iter()
                .filter_map(|index| u32::try_from(*index).ok())
                .collect(),
            mission: None,
        }
    }

    /// The run of `tree` that `run` carried, going on at `now_ms`; `None` when `run` does not
    /// fit `tree` (another tree or a task out of it).
    pub fn resume(tree: Arc<ObjectiveTree>, run: &QuestRun, now_ms: u64) -> Option<Self> {
        if run.tasks.len() != tree.tasks.len() {
            return None;
        }
        let listed = run
            .listed
            .iter()
            .map(|index| {
                usize::try_from(*index)
                    .ok()
                    .filter(|index| *index < tree.tasks.len())
            })
            .collect::<Option<Vec<usize>>>()?;
        let states = run
            .tasks
            .iter()
            .map(|task| match *task {
                QuestTask::Idle => TaskState::Idle,
                QuestTask::Active {
                    progress,
                    due_in_ms,
                } => TaskState::Active {
                    progress,
                    due_ms: due_in_ms.map(|left| now_ms.saturating_add(left)),
                },
                QuestTask::Done => TaskState::Done,
                QuestTask::Paused { progress } => TaskState::Paused { progress },
            })
            .collect();
        // A save keeps no ride's sections: a done ride shows 1 after a load.
        Some(Self {
            tree,
            states,
            listed,
            places: None,
            course_sections: Vec::new(),
            game_mode: None,
            owner: None,
        })
    }

    /// Starts again each waiting task of the run whose kind is done at its start
    /// ([`TaskKind::ends_at_start`]) at `now_ms`, and gives what that does. Only a run saved
    /// while such a task waited holds one: a `TaskGiveAndTakeItem` with a container chance
    /// waited for a container before it gave its item at its start (the vector note of
    /// `FactionIntro_Syndicate_Vector`, live 2026-12-16).
    pub fn start_waiting_starts(&mut self, now_ms: u64) -> Vec<Effect> {
        let waiting: Vec<usize> = self
            .tree
            .tasks
            .iter()
            .zip(&self.states)
            .enumerate()
            .filter(|(_, (task, state))| {
                matches!(state, TaskState::Active { .. }) && task.kind.ends_at_start()
            })
            .map(|(index, _)| index)
            .collect();
        let mut effects = Vec::new();
        for index in waiting {
            // An earlier start may have ended this task's container and the task with it.
            if matches!(self.states[index], TaskState::Active { .. }) {
                self.activate(index, now_ms, &mut effects);
            }
        }
        effects
    }

    /// The run of the open-world quest of `owner`: its progress log lines name it
    /// ([`ObjectiveRun::start_owned`]).
    #[must_use]
    pub fn owned_by(self, owner: RunOwner) -> Self {
        Self {
            owner: Some(owner),
            ..self
        }
    }

    /// Whether the whole tree is done.
    pub fn finished(&self) -> bool {
        self.states.first() == Some(&TaskState::Done)
    }

    /// The achievements its started temporary unlock tasks set, which its end clears.
    pub fn temporary_unlocks(&self) -> Vec<String> {
        self.tree
            .tasks
            .iter()
            .zip(&self.states)
            .filter_map(|(task, state)| match &task.kind {
                TaskKind::TemporaryUnlock(achievement) if *state == TaskState::Done => {
                    Some(achievement.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// Whether task `id` is done.
    pub fn is_done(&self, id: &str) -> bool {
        self.tree
            .tasks
            .iter()
            .zip(&self.states)
            .any(|(task, state)| *state == TaskState::Done && task.id.eq_ignore_ascii_case(id))
    }

    /// Whether a waiting task counts game event `event`.
    pub fn counts_game_event(&self, event: &str) -> bool {
        self.tree
            .tasks
            .iter()
            .zip(&self.states)
            .any(|(task, state)| {
                matches!(state, TaskState::Active { .. })
                    && matches!(&task.kind, TaskKind::GameEvent { event: wanted, .. }
                        if wanted.eq_ignore_ascii_case(event))
            })
    }

    /// The game mode (`GameModeID`) of task `task` (its id, any case); `None` for a task of
    /// none or of no such id.
    pub(crate) fn task_game_mode(&self, task: &str) -> Option<&str> {
        self.tree
            .tasks
            .iter()
            .find(|own| own.id.eq_ignore_ascii_case(task))
            .and_then(|own| own.game_mode.as_deref())
    }

    /// The waiting tasks that are no container, with what each waits for and its progress so
    /// far: what a player must do next.
    pub(crate) fn waiting_steps(&self) -> Vec<(&str, &TaskKind, u32)> {
        self.tree
            .tasks
            .iter()
            .zip(&self.states)
            .enumerate()
            .filter_map(|(index, (task, state))| match (state, &task.kind) {
                (_, TaskKind::Consecutive | TaskKind::Partial | TaskKind::Simple) => None,
                // The reset branch of a step is nothing a player does for the quest.
                _ if self.tree.resets_on_death(index) => None,
                // Nor is a step that a short timer beside it ends.
                _ if self.tree.falls_through_by_timer(index) => None,
                (TaskState::Active { progress, .. }, kind) => {
                    Some((task.id.as_str(), kind, *progress))
                }
                _ => None,
            })
            .collect()
    }

    /// Whether an active task (a container too) names interact tag `tag` (any case): an
    /// interact with that tag that is only on quest is open to the player then. Observed
    /// (client, finding 2026-11-13 "gather progress and quest interacts"): each objective task
    /// answers for its own `InteractTag` while it is active, whatever its type (646 of the 919
    /// tags a task names are on `TaskGameEvent` rows, such as `IO_0513_LighthouseLure`).
    pub fn enables_interact(&self, tag: &str) -> bool {
        self.tree
            .tasks
            .iter()
            .zip(&self.states)
            .any(|(task, state)| {
                matches!(state, TaskState::Active { .. })
                    && task
                        .interact_tag
                        .as_deref()
                        .is_some_and(|own| own.eq_ignore_ascii_case(tag))
            })
    }

    /// The interact tag of the last done task (a container too) whose fight the player still
    /// owes: the task is done, so its object is closed to the player
    /// ([`Self::enables_interact`]), while a task of the same objective still waits for a kill,
    /// for the drop of a kill or for a game event (the result of the object's event).
    ///
    /// Bug, live 2026-11-27 (`12A_MSQ_15_DefeatNavigator`): a player used the altar, which
    /// starts the event that spawns the navigator, and died before the kill. The event reset,
    /// the navigator went, and the altar stayed closed to the player: the task
    /// `12A_MSQ_15_DefeatNavigator_CollectGun` (the navigator's drop) could not end. The game
    /// client shows the altar's prompt only while its task is active, so the server starts the
    /// object's event for such a player ([`crate::world`], `use_owed_objects`). What retail
    /// does for a player in this state is Unknown: no capture shows one.
    ///
    /// Build 25810808: the tag is on the container that the object's game event ends
    /// (`12A_MSQ_15_DefeatNavigator_AltarContainer` and
    /// `1602_0401_d_03_container_headofsnake_drusilla`, both `PartialTaskContainer`), not on
    /// the game event task itself. Bug, game VM 2026-11-28: the first version read only a game
    /// event task with a tag and a place, so it found neither the altar nor the banner.
    pub(crate) fn owed_interact(&self) -> Option<&str> {
        let owes_a_fight = self.waiting().any(|kind| {
            matches!(
                kind,
                TaskKind::KillContribution { .. }
                    | TaskKind::GameEvent { .. }
                    | TaskKind::HaveItems { drop: Some(_), .. }
                    | TaskKind::GatherItems { drop: Some(_), .. }
            )
        });
        if !owes_a_fight {
            return None;
        }
        self.tree
            .tasks
            .iter()
            .zip(&self.states)
            .filter(|(_, state)| matches!(state, TaskState::Done))
            .filter_map(|(task, _)| task.interact_tag.as_deref())
            .next_back()
            .filter(|tag| !self.enables_interact(tag))
    }

    /// Whether a task of the puzzle of slayer script `script` waits ([`TaskKind::SlayerScript`]).
    pub fn runs_puzzle(&self, script: &str) -> bool {
        self.tree
            .tasks
            .iter()
            .zip(&self.states)
            .any(|(task, state)| {
                matches!(state, TaskState::Active { .. })
                    && matches!(&task.kind, TaskKind::SlayerScript(own) if own.eq_ignore_ascii_case(script))
            })
    }

    /// Whether task `id` waits.
    pub fn is_active(&self, id: &str) -> bool {
        self.tree
            .tasks
            .iter()
            .zip(&self.states)
            .any(|(task, state)| {
                matches!(state, TaskState::Active { .. }) && task.id.eq_ignore_ascii_case(id)
            })
    }

    /// The tasks the quest tracker shows, in the order they first had progress.
    pub fn progress(&self) -> Vec<TaskProgress> {
        self.listed
            .iter()
            .map(|index| {
                let task = &self.tree.tasks[*index];
                // A listed task that is idle had progress, then its partial container stopped it.
                // A done container with a done stay-active child runs on with it (Observed:
                // retail `Loadouts`, 0.371 s: `Task_ContainerEquip_Artifact_Set1_LightFeet`
                // progress 2, state 3, its equip step state 3).
                let status = match self.states[*index] {
                    TaskState::Done if task.stay_active || self.has_stay_active_child(*index) => {
                        TaskStatus::DoneActive
                    }
                    TaskState::Done => TaskStatus::Done,
                    TaskState::Active { .. } => TaskStatus::Running,
                    TaskState::Idle | TaskState::Paused { .. } => TaskStatus::Stopped,
                };
                let progress = match (&task.kind, self.states[*index]) {
                    (TaskKind::Consecutive | TaskKind::Partial | TaskKind::Simple, _) => {
                        task.children
                            .iter()
                            .filter(|child| self.states[**child] == TaskState::Done)
                            .count() as u32
                    }
                    (
                        TaskKind::KillContribution { count, .. }
                        | TaskKind::HaveItems { count, .. }
                        | TaskKind::GatherItems { count, .. }
                        | TaskKind::GameEvent { count, .. }
                        | TaskKind::Interact { count, .. }
                        | TaskKind::RequireGather { count, .. }
                        | TaskKind::CyclicState { count, .. }
                        | TaskKind::CraftAnyRecipe { count, .. }
                        | TaskKind::UseItems { count, .. }
                        | TaskKind::Die { count }
                        | TaskKind::ControlPoint { count, .. },
                        TaskState::Done,
                    ) => *count,
                    (TaskKind::QuickCourse(_), TaskState::Done) => self
                        .course_sections
                        .iter()
                        .find(|(task, _)| task == index)
                        .map_or(1, |(_, sections)| *sections),
                    (_, TaskState::Active { progress, .. } | TaskState::Paused { progress }) => {
                        progress
                    }
                    _ => 1,
                };
                TaskProgress {
                    index: self.tree.wire_index[*index],
                    task: lowercase_crc32(&task.id),
                    progress,
                    status,
                }
            })
            .collect()
    }

    /// Completes the waiting item tasks that the player's items `held` (item id, quantity,
    /// worn) already meet, as [`ObjectiveRun::sync`] with nothing else known.
    pub fn sync_held(&mut self, held: &[(&str, u32, bool)], now_ms: u64) -> Vec<Effect> {
        self.sync(
            &Facts {
                held,
                places: None,
                achieved: None,
                level: None,
                territories: None,
                of_family: None,
                house_score: None,
            },
            now_ms,
        )
    }

    /// Completes the waiting tasks that what the player is (`facts`) already meets: a have-item
    /// task by any stack of its item, a have-items task by its count of the item, an equip task
    /// by its item worn, a go-to task while the player is in its point of interest, an exit task
    /// while it is out of it, an achievement task by its achievement; a have-items task short of
    /// its count shows how many the player holds. Events count only for tasks that wait when
    /// they come; an item the player took before its task started would else never count
    /// (beach-ruins-chest note: the chest's potions taken before `ChestDiscovery`), nor would a
    /// lore note it read before.
    pub fn sync(&mut self, facts: &Facts<'_>, now_ms: u64) -> Vec<Effect> {
        if let Some(places) = facts.places {
            self.places = Some(places.iter().map(|place| place.to_lowercase()).collect());
        }
        self.sync_patrols(now_ms);
        self.sync_unworn(facts.held);
        let mut effects = Vec::new();
        for index in 0..self.states.len() {
            let TaskState::Active { progress, due_ms } = self.states[index] else {
                continue;
            };
            let holds = |item: &str| -> u32 {
                facts
                    .held
                    .iter()
                    .filter(|(id, _, _)| id.eq_ignore_ascii_case(item))
                    .map(|(_, quantity, _)| *quantity)
                    .sum()
            };
            let inside = |tag: &str| {
                facts
                    .places
                    .map(|places| places.iter().any(|place| place.eq_ignore_ascii_case(tag)))
            };
            let tree = Arc::clone(&self.tree);
            let met = match &tree.tasks[index].kind {
                TaskKind::HaveItem(Some(item)) => holds(item) > 0,
                TaskKind::HaveItems { item, count, .. } => {
                    let holding = holds(item);
                    if holding < *count && holding != progress {
                        self.states[index] = TaskState::Active {
                            progress: holding,
                            due_ms,
                        };
                        self.list(index);
                    }
                    holding >= *count
                }
                TaskKind::EquipItem(item) => facts
                    .held
                    .iter()
                    .any(|(id, _, worn)| *worn && id.eq_ignore_ascii_case(item)),
                TaskKind::GoToPoi(tags) => tags.iter().any(|tag| inside(tag) == Some(true)),
                TaskKind::GoToTerritory { territory, poi } => {
                    facts
                        .territories
                        .is_some_and(|territories| territories.contains(territory))
                        && poi.as_deref().is_none_or(|tag| inside(tag) == Some(true))
                }
                TaskKind::TriggerArea {
                    place: Some(tag),
                    leave,
                    ..
                } => inside(tag) == Some(!*leave),
                TaskKind::ExitPoi(tag) => inside(tag) == Some(false),
                TaskKind::HasAchievement(expression) => facts
                    .achieved
                    .is_some_and(|achieved| requirement_met(expression, achieved)),
                TaskKind::HouseScore(target) => facts
                    .house_score
                    .is_some_and(|score| f64::from(score) >= f64::from(*target)),
                TaskKind::HaveLevel {
                    progression,
                    target,
                    points,
                } => facts
                    .level
                    .and_then(|level| level(progression.as_deref(), *points))
                    .is_some_and(|level| level >= *target),
                TaskKind::HaveFamily { family, count } => {
                    facts.of_family.is_some_and(|of_family| {
                        let holding: u32 = facts
                            .held
                            .iter()
                            .filter(|(id, _, _)| of_family(id, family))
                            .map(|(_, quantity, _)| *quantity)
                            .sum();
                        if holding < *count && holding != progress {
                            self.states[index] = TaskState::Active {
                                progress: holding,
                                due_ms,
                            };
                            self.list(index);
                        }
                        holding >= *count
                    })
                }
                _ => false,
            };
            if met {
                self.complete(index, now_ms, &mut effects);
            }
        }
        let held: Vec<&str> = facts.held.iter().map(|(item, _, _)| *item).collect();
        self.complete_weapon_groups(&held, now_ms, &mut effects);
        effects
    }

    /// Puts each done stay-active equip task whose item `held` no longer wears back to waiting,
    /// with the containers above it, and pauses the later steps of its consecutive containers.
    /// Observed (retail `equipping_gear-items`, an armour artifact): the equip at 20.034 s sent
    /// `Task_Equip_*` progress 1 state 3 and its consecutive container progress 1; the unequip
    /// at 36.165 s sent the equip task progress 0 state 1 and the container progress 0. Only the
    /// 73 artifact equip tasks of build 25810808 are stay-active equip tasks.
    fn sync_unworn(&mut self, held: &[(&str, u32, bool)]) {
        let tree = Arc::clone(&self.tree);
        for (index, task) in tree.tasks.iter().enumerate() {
            let TaskKind::EquipItem(item) = &task.kind else {
                continue;
            };
            let worn = held
                .iter()
                .any(|(id, _, worn)| *worn && id.eq_ignore_ascii_case(item));
            if !task.stay_active || worn || self.states[index] != TaskState::Done {
                continue;
            }
            self.states[index] = TaskState::Active {
                progress: 0,
                due_ms: None,
            };
            let mut child = index;
            while let Some(parent) = tree.tasks[child].parent {
                if self.states[parent] == TaskState::Done {
                    self.states[parent] = TaskState::Active {
                        progress: 0,
                        due_ms: None,
                    };
                }
                if tree.tasks[parent].kind == TaskKind::Consecutive {
                    let later = tree.tasks[parent]
                        .children
                        .iter()
                        .skip_while(|sibling| **sibling != child)
                        .skip(1);
                    for sibling in later {
                        self.pause(*sibling);
                    }
                }
                child = parent;
            }
        }
    }

    /// Pauses task `index` and its children while they wait, keeping their progress.
    fn pause(&mut self, index: usize) {
        if let TaskState::Active { progress, .. } = self.states[index] {
            self.states[index] = TaskState::Paused { progress };
        }
        let tree = Arc::clone(&self.tree);
        for child in &tree.tasks[index].children {
            self.pause(*child);
        }
    }

    /// Lets paused task `index` and its paused children wait again from their kept progress.
    fn unpause(&mut self, index: usize) {
        if let TaskState::Paused { progress } = self.states[index] {
            self.states[index] = TaskState::Active {
                progress,
                due_ms: None,
            };
        }
        let tree = Arc::clone(&self.tree);
        for child in &tree.tasks[index].children {
            self.unpause(*child);
        }
    }

    /// Whether a child of task `index` is done and runs on: a stay-active task, or a container
    /// with such a child.
    fn has_stay_active_child(&self, index: usize) -> bool {
        self.tree.tasks[index].children.iter().any(|child| {
            self.states[*child] == TaskState::Done
                && (self.tree.tasks[*child].stay_active || self.has_stay_active_child(*child))
        })
    }

    /// The items the waiting gather tasks drop for a corpse of `vitals_id` and `categories`
    /// that the player skins: each item and its chance in percent ([`QuestDrop`]).
    pub fn quest_drops(
        &self,
        vitals_id: &str,
        categories: &[String],
        spawn_categories: &[u32],
    ) -> Vec<(String, u32)> {
        self.drops(DropFrom::Skin, |drop| {
            drop.names_mob(vitals_id, categories, spawn_categories)
        })
    }

    /// The items the waiting item tasks drop into the loot bag of a mob of `vitals_id` and
    /// `categories` that the player kills: each item and its chance in percent ([`QuestDrop`]).
    pub fn kill_drops(
        &self,
        vitals_id: &str,
        categories: &[String],
        spawn_categories: &[u32],
    ) -> Vec<(String, u32)> {
        self.drops(DropFrom::LootBag, |drop| {
            drop.names_mob(vitals_id, categories, spawn_categories)
        })
    }

    /// The items the waiting gather and item tasks drop for a quest object of gatherable
    /// `gatherable` that the player gathers: each item and its chance in percent.
    pub fn gather_drops(&self, gatherable: &str) -> Vec<(String, u32)> {
        self.drops(DropFrom::QuestObject, |drop| {
            drop.names_gatherable(gatherable)
        })
    }

    /// The items of the waiting tasks that drop `from` there, whose drop `drops` and whose place
    /// the player is in, with their chances.
    fn drops(&self, from: DropFrom, drops: impl Fn(&QuestDrop) -> bool) -> Vec<(String, u32)> {
        self.waiting()
            .filter_map(|kind| match (kind, from) {
                (
                    TaskKind::GatherItems {
                        item,
                        drop: Some(drop),
                        ..
                    },
                    DropFrom::Skin | DropFrom::QuestObject,
                )
                | (
                    TaskKind::HaveItems {
                        item,
                        drop: Some(drop),
                        ..
                    },
                    DropFrom::LootBag | DropFrom::QuestObject,
                ) if drops(drop) && self.is_in(drop.place.as_deref()) => {
                    Some((item.clone(), drop.percent))
                }
                _ => None,
            })
            .collect()
    }

    /// The quick courses the waiting course tasks ask the player to ride.
    pub fn courses(&self) -> Vec<&str> {
        self.waiting()
            .filter_map(|kind| match kind {
                TaskKind::QuickCourse(course) => Some(course.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The quest fish the waiting catch tasks make bite in water `water` (its tag) for a player
    /// in `territories`: each item, its chance in percent and the bites without it after which
    /// it bites for sure.
    pub fn fish_drops(&self, water: &str, territories: &[u32]) -> Vec<(String, u32, Option<u32>)> {
        self.waiting()
            .filter_map(|kind| match kind {
                TaskKind::CatchFish {
                    rule:
                        FishCatchRule {
                            item: Some(item),
                            drop: Some(drop),
                            ..
                        },
                    ..
                } if drop
                    .water
                    .as_deref()
                    .is_none_or(|wanted| wanted.eq_ignore_ascii_case(water))
                    && drop
                        .territory
                        .is_none_or(|territory| territories.contains(&territory)) =>
                {
                    Some((item.clone(), drop.percent, drop.guaranteed_after))
                }
                _ => None,
            })
            .collect()
    }

    /// Whether a task of the run, waiting or not, drops item `item` (any case) from the
    /// containers the player opens. Client rows of `16_Side_29_BathSalts`:
    /// `16_Side_29_BathSalts_2a_collectsalts_kill` drops its sand from the ghosts only; its
    /// sibling `16_Side_29_BathSalts_2b_collectsalts_loot` drops the same sand from containers.
    pub(crate) fn drops_from_containers(&self, item: &str) -> bool {
        self.tree.tasks.iter().any(|task| match &task.kind {
            TaskKind::HaveItems {
                item: own,
                chest: Some(_),
                ..
            }
            | TaskKind::GatherItems {
                item: own,
                chest: Some(_),
                ..
            } => own.eq_ignore_ascii_case(item),
            _ => false,
        })
    }

    /// The items the waiting item and gather tasks drop for a container the player opens (a loot
    /// crate) where it is now: each item and its chance in percent.
    pub fn chest_drops(&self) -> Vec<(String, u32)> {
        self.waiting()
            .filter_map(|kind| match kind {
                TaskKind::HaveItems {
                    item,
                    chest: Some(chest),
                    ..
                }
                | TaskKind::GatherItems {
                    item,
                    chest: Some(chest),
                    ..
                } if self.is_in(chest.place.as_deref()) => Some((item.clone(), chest.percent)),
                _ => None,
            })
            .collect()
    }

    /// Starts the stay of each running patrol task whose place the player is in, and ends it
    /// for each one it left: [`ObjectiveRun::tick`] ends a stay that lasted.
    fn sync_patrols(&mut self, now_ms: u64) {
        let tree = Arc::clone(&self.tree);
        for (index, task) in tree.tasks.iter().enumerate() {
            let TaskKind::Patrol { place, duration_ms } = &task.kind else {
                continue;
            };
            let TaskState::Active { progress, due_ms } = self.states[index] else {
                continue;
            };
            let inside = self.is_in(Some(place));
            let due_ms = match (inside, due_ms) {
                (true, None) => Some(now_ms.saturating_add(*duration_ms)),
                (true, due) => due,
                (false, _) => None,
            };
            self.states[index] = TaskState::Active { progress, due_ms };
        }
    }

    /// The kinds of the tasks that run.
    fn waiting(&self) -> impl Iterator<Item = &TaskKind> {
        self.tree
            .tasks
            .iter()
            .zip(&self.states)
            .filter(|(_, state)| matches!(state, TaskState::Active { .. }))
            .map(|(task, _)| &task.kind)
    }

    /// Whether the player is in `place` (a `POITag`; `None`: anywhere). Without a known place
    /// a place task does not count.
    fn is_in(&self, place: Option<&str>) -> bool {
        place.is_none_or(|place| {
            self.places
                .as_ref()
                .is_some_and(|places| places.iter().any(|known| known.eq_ignore_ascii_case(place)))
        })
    }

    /// The player is in an instance of `game_mode` already: a quest it starts there counts the
    /// steps of that mode, as a quest that ran at its entry does. Retail
    /// `0699_0101_Barkimedes_v2` is offered inside DungeonAmrine (its giver `0699_Barkimedes_A`
    /// stands in no open world), and its last step kills `Withered_Brute_Named_08` in
    /// DungeonAmrine only (live 2026-11-22 14:20:18: that kill was not counted). No task counts
    /// an entry by it.
    pub fn in_game_mode(&mut self, game_mode: &str) {
        self.game_mode = Some(game_mode.to_owned());
    }

    /// Whether the player is in an instance of `game_mode` (`None`: anywhere).
    fn is_in_game_mode(&self, game_mode: Option<&str>) -> bool {
        game_mode.is_none_or(|wanted| {
            self.game_mode
                .as_deref()
                .is_some_and(|mode| mode.eq_ignore_ascii_case(wanted))
        })
    }

    /// Lists task `index` in the tracker once it has progress.
    fn list(&mut self, index: usize) {
        if !self.listed.contains(&index) {
            self.listed.push(index);
        }
    }

    /// The effects of `event` at `now_ms`.
    pub fn event(&mut self, event: Event<'_>, now_ms: u64) -> Vec<Effect> {
        let mut effects = Vec::new();
        if let Event::GameModeEntered(mode) = event {
            self.game_mode = Some(mode.to_owned());
        }
        // Only tasks waiting before the event take it: a task it starts does not.
        let waiting: Vec<usize> = (0..self.states.len())
            .filter(|index| matches!(self.states[*index], TaskState::Active { .. }))
            .collect();
        for index in waiting {
            // A task may have been closed by an earlier one in this loop.
            let TaskState::Active { progress, due_ms } = self.states[index] else {
                continue;
            };
            // A ride's task counts each section passed, the finish ends it (Observed: retail
            // Hermit's Rally, `EF_Rally_0` progress 1 at the start gate to 7, then 8 and
            // Complete at the finish, each within 5 ms of the course state). A new ride counts
            // from its own start again (Inferred: no failed retail ride was captured).
            if let (
                TaskKind::QuickCourse(course),
                Event::QuickCourseSection {
                    course: seen,
                    section,
                    sections,
                },
            ) = (&self.tree.tasks[index].kind, event)
            {
                if course.eq_ignore_ascii_case(seen) {
                    let passed = section.saturating_add(1);
                    if passed >= sections {
                        self.course_sections.push((index, passed));
                        self.complete(index, now_ms, &mut effects);
                    } else {
                        self.states[index] = TaskState::Active {
                            progress: passed,
                            due_ms,
                        };
                        self.list(index);
                    }
                }
                continue;
            }
            // Whether the event counts, how many it counts and how many the task needs.
            let (matches, step, count) = match (&self.tree.tasks[index].kind, event) {
                (TaskKind::CinematicStart(id), Event::CinematicStarted(seen))
                | (TaskKind::CinematicComplete(id), Event::CinematicEnded(seen))
                | (TaskKind::CutsceneComplete(id), Event::CutsceneEnded(seen))
                | (TaskKind::OpenUiScreen(id), Event::UiScreenOpened(seen))
                | (TaskKind::ConversationTopic(id), Event::TopicFinished(seen)) => {
                    (*id == seen, 1, 1)
                }
                (
                    TaskKind::KillContribution {
                        enemy,
                        count,
                        place,
                        game_mode,
                    },
                    Event::Killed {
                        vitals_id,
                        categories,
                        spawn_categories,
                    },
                ) => (
                    kills_count(enemy, vitals_id, categories, spawn_categories)
                        && self.is_in(place.as_deref())
                        && self.is_in_game_mode(game_mode.as_deref()),
                    1,
                    *count,
                ),
                (
                    TaskKind::TriggerArea {
                        area: Some(area),
                        leave,
                        ..
                    },
                    Event::Moved(position),
                ) => (area.contains(position) != *leave, 1, 1),
                (TaskKind::HaveItem(Some(wanted)), Event::ItemGained { item, .. })
                | (TaskKind::EquipItem(wanted), Event::Equipped(item))
                | (TaskKind::CraftRecipe(wanted), Event::Crafted(item)) => {
                    (wanted.eq_ignore_ascii_case(item), 1, 1)
                }
                // An item gained counts for a have-items task as for a gather task: since the
                // take tasks became have-items tasks (c37ce1ac), only a sync of the held items
                // counted them, and the tutorial's chest step `Tutorial_TakeChestLoot` waited
                // past the second legionnaire's kill, which then closed its partial container
                // through `Combat_Corrupted_02_Failsafe` without `Tutorial_TargetLock2` (retail
                // newchar 2026-09-18 set it after that kill). A later sync corrects the count
                // by the items held.
                (
                    TaskKind::GatherItems {
                        item: wanted,
                        count,
                        ..
                    }
                    | TaskKind::HaveItems {
                        item: wanted,
                        count,
                        ..
                    },
                    Event::ItemGained { item, quantity },
                ) => (wanted.eq_ignore_ascii_case(item), quantity, *count),
                (TaskKind::HaveItem(None), Event::ContainerLooted { .. }) => (true, 1, 1),
                (TaskKind::Die { count }, Event::Died) => (true, 1, *count),
                (
                    TaskKind::ControlPoint { territory, count },
                    Event::ControlPointTaken { territory: taken },
                ) => (territory.is_none_or(|wanted| wanted == taken), 1, *count),
                (TaskKind::HasAchievement(wanted), Event::AchievementSet(set)) => {
                    (wanted.eq_ignore_ascii_case(set), 1, 1)
                }
                (TaskKind::SlayerScript(wanted), Event::PuzzleSolved(solved)) => {
                    (wanted.eq_ignore_ascii_case(solved), 1, 1)
                }
                (
                    TaskKind::GameEvent {
                        event: wanted,
                        count,
                    },
                    Event::GameEvent(seen),
                ) => (wanted.eq_ignore_ascii_case(seen), 1, *count),
                (TaskKind::Interact { tag, count }, Event::Interacted(seen)) => {
                    (tag.eq_ignore_ascii_case(seen), 1, *count)
                }
                (
                    TaskKind::RequireGather {
                        item: wanted,
                        count,
                    },
                    Event::Gathered { item, quantity },
                ) => (wanted.eq_ignore_ascii_case(item), quantity, *count),
                (
                    TaskKind::CyclicState {
                        cyclic: wanted,
                        state: wanted_state,
                        count,
                    },
                    Event::CyclicGathered { cyclic, state },
                ) => (
                    wanted.eq_ignore_ascii_case(cyclic) && *wanted_state == state,
                    1,
                    *count,
                ),
                (
                    TaskKind::UseItems {
                        item: wanted,
                        count,
                    },
                    Event::ItemUsed(item),
                ) => (wanted.eq_ignore_ascii_case(item), 1, *count),
                (TaskKind::CraftAnyRecipe { recipes, count }, Event::Crafted(recipe)) => (
                    recipes
                        .iter()
                        .any(|wanted| wanted.eq_ignore_ascii_case(recipe)),
                    1,
                    *count,
                ),
                (TaskKind::Fishing { step, count }, Event::Fishing(seen)) => {
                    (*step == seen, 1, *count)
                }
                (TaskKind::CatchFish { rule, count }, Event::FishCaught(caught)) => {
                    (rule.takes(&caught), 1, *count)
                }
                (
                    TaskKind::Salvage {
                        item: wanted,
                        count,
                    },
                    Event::Salvaged { item, quantity },
                ) => (wanted.eq_ignore_ascii_case(item), quantity, *count),
                (TaskKind::CraftFamily { family, count, .. }, Event::CraftedFamilies(families)) => {
                    (
                        families
                            .iter()
                            .any(|seen| seen.eq_ignore_ascii_case(family)),
                        1,
                        *count,
                    )
                }
                (
                    TaskKind::PerformSong { song, near, count },
                    Event::SongPerformed { song: seen, at },
                ) => (
                    song.eq_ignore_ascii_case(seen)
                        && near.as_ref().is_none_or(|area| area.contains(at)),
                    1,
                    *count,
                ),
                (TaskKind::GameMode(mode), Event::GameModeEntered(seen))
                | (TaskKind::ConversationState(mode), Event::Talked(seen))
                | (TaskKind::Objective(mode), Event::ObjectiveDone(seen))
                | (TaskKind::CompleteGameMode(mode), Event::GameModeCompleted(seen)) => {
                    (mode.eq_ignore_ascii_case(seen), 1, 1)
                }
                (TaskKind::ChooseFaction, Event::FactionChosen(_)) => (true, 1, 1),
                (
                    TaskKind::QuickCourseSection { course, section },
                    Event::QuickCourseSection {
                        course: seen,
                        section: passed,
                        ..
                    },
                ) => (
                    course.eq_ignore_ascii_case(seen) && passed >= *section,
                    1,
                    1,
                ),
                // An event of another kind is no news for the task.
                _ => continue,
            };
            if !matches {
                // A move reaches the area tasks at every tick: only other events are logged.
                if !matches!(event, Event::Moved(_)) {
                    self.log_uncounted(index, &event);
                }
                continue;
            }
            let progress = progress.saturating_add(step);
            if progress >= count {
                self.complete(index, now_ms, &mut effects);
            } else {
                self.states[index] = TaskState::Active { progress, due_ms };
                self.list(index);
            }
        }
        if let Event::ContainerLooted { items } = event {
            self.complete_weapon_groups(items, now_ms, &mut effects);
        }
        effects
    }

    /// Completes each active simple container of weapon takes when `items` (a loot, or the items
    /// the player holds) include one weapon of that container. Retail (newchar-retail-2026-09-18,
    /// objectives 3857 at 173.857 s): the swordsman bag holds `SwordsmanArchetype_2hGreatsword`,
    /// and `Weapon2_container` plus its three takes (`TakeFireStaff`, `TakeVoidGauntlet`,
    /// `TakeGreatSword`) all complete together. The other group stays open. The fire-staff and
    /// void-gauntlet takes are not items in that bag; the group completes as one when any of its
    /// drops matches a looted weapon. The held items count as a loot ([`ObjectiveRun::sync`]): a
    /// bag taken before the group started still completes it (live 2026-11-12: the beach bag
    /// taken before its trigger area left the tutorial at its weapon pick; retail crossed the
    /// trigger first).
    fn complete_weapon_groups(&mut self, items: &[&str], now_ms: u64, effects: &mut Vec<Effect>) {
        let families: Vec<String> = items
            .iter()
            .filter_map(|item| weapon_family(item))
            .collect();
        if families.is_empty() {
            return;
        }
        let tree = Arc::clone(&self.tree);
        let groups: Vec<usize> = tree
            .tasks
            .iter()
            .enumerate()
            .filter(|(index, task)| {
                matches!(self.states[*index], TaskState::Active { .. })
                    && matches!(task.kind, TaskKind::Simple)
                    && weapon_take_group(&tree, task)
                    && task.children.iter().any(|child| {
                        have_family(&tree, *child).is_some_and(|family| families.contains(&family))
                    })
            })
            .map(|(index, _)| index)
            .collect();
        for group in groups {
            let children = tree.tasks[group].children.clone();
            for child in children {
                if matches!(self.states[child], TaskState::Active { .. }) {
                    self.complete(child, now_ms, effects);
                }
            }
        }
    }

    /// The effects of the timers due at `now_ms`.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Effect> {
        let mut effects = Vec::new();
        for index in 0..self.states.len() {
            if let TaskState::Active {
                due_ms: Some(due), ..
            } = self.states[index]
                && now_ms >= due
            {
                self.complete(index, now_ms, &mut effects);
            }
        }
        effects
    }

    /// The play log line of an owned run's task `index` that `change` ("active", "done").
    fn log_task(&self, index: usize, change: &str) {
        if let Some(owner) = &self.owner {
            let task = &self.tree.tasks[index];
            tracing::info!(
                target: nw_common::logging::PLAY_TARGET,
                player = owner.player,
                quest = %owner.quest,
                task = %task.id,
                kind = ?task.kind,
                change,
                "quest task"
            );
        }
    }

    /// The debug line of an owned run's waiting task `index` that `event`, of the kind it waits
    /// for, does not count: its id, item, place or game mode is another.
    fn log_uncounted(&self, index: usize, event: &Event<'_>) {
        if let Some(owner) = &self.owner {
            tracing::debug!(
                player = owner.player,
                quest = %owner.quest,
                task = %self.tree.tasks[index].id,
                ?event,
                reason = "its id, item, place or game mode is another",
                "quest event not counted"
            );
        }
    }

    fn activate(&mut self, index: usize, now_ms: u64, effects: &mut Vec<Effect>) {
        self.log_task(index, TASK_ACTIVE);
        let task = &self.tree.tasks[index];
        let due_ms = match task.kind {
            TaskKind::Timer { duration_ms } => Some(now_ms.saturating_add(duration_ms)),
            _ => None,
        };
        self.states[index] = TaskState::Active {
            progress: 0,
            due_ms,
        };
        let tree = Arc::clone(&self.tree);
        let task = &tree.tasks[index];
        match &task.kind {
            TaskKind::Consecutive => match task.children.first() {
                Some(first) => self.activate(*first, now_ms, effects),
                None => self.complete(index, now_ms, effects),
            },
            TaskKind::Partial | TaskKind::Simple => {
                if task.children.is_empty() {
                    self.complete(index, now_ms, effects);
                }
                for child in &task.children {
                    // A partial container may be done by an earlier child already.
                    if matches!(self.states[index], TaskState::Active { .. }) {
                        self.activate(*child, now_ms, effects);
                    }
                }
            }
            TaskKind::UnlockAchievement(achievement) | TaskKind::TemporaryUnlock(achievement) => {
                effects.push(Effect::Achievement(achievement.clone()));
                self.complete(index, now_ms, effects);
            }
            TaskKind::RemoveItem { item, count } => {
                effects.push(Effect::RemoveItem(item.clone(), *count));
                self.complete(index, now_ms, effects);
            }
            TaskKind::LockAchievement(achievement) => {
                effects.push(Effect::LockAchievement(achievement.clone()));
                self.complete(index, now_ms, effects);
            }
            TaskKind::TriggerGameEvent(event) => {
                effects.push(Effect::GameEvent(event.clone()));
                self.complete(index, now_ms, effects);
            }
            TaskKind::Objective(objective) => {
                effects.push(Effect::StartObjective(objective.clone()));
            }
            TaskKind::GiveItem { item, count, .. } => {
                effects.push(Effect::GiveItem(item.clone(), *count));
                self.complete(index, now_ms, effects);
            }
            TaskKind::Empty => self.complete(index, now_ms, effects),
            TaskKind::NotRun(kind) => {
                tracing::info!(task = index, kind = %kind, "a quest waits on a task type the server does not run");
            }
            _ => {}
        }
    }

    fn complete(&mut self, index: usize, now_ms: u64, effects: &mut Vec<Effect>) {
        self.log_task(index, TASK_DONE);
        self.states[index] = TaskState::Done;
        self.list(index);
        let tree = Arc::clone(&self.tree);
        let task = &tree.tasks[index];
        effects.push(Effect::Done(task.id.clone()));
        let Some(parent) = task.parent else {
            return;
        };
        self.list(parent);
        if !matches!(self.states[parent], TaskState::Active { .. }) {
            return;
        }
        let siblings = &tree.tasks[parent].children;
        match tree.tasks[parent].kind {
            TaskKind::Consecutive => {
                // A later copy of the same task in the container is done with it: retail's two
                // entries of `04A_Side05_03_03B_GetDelivery`, which
                // `04A_Side05_03_03B_Container_DeadDrop` lists twice, went Complete in one update
                // (retail capture "It's Who You Know", 2026-09-30: task index 5 and 6, then the
                // container's progress 2 of 4). Before, the second copy waited for a second
                // parcel that the level does not have (bot run 2026-11-21).
                let twins: Vec<usize> = siblings
                    .iter()
                    .skip_while(|sibling| **sibling != index)
                    .skip(1)
                    .copied()
                    .filter(|sibling| {
                        tree.tasks[*sibling].id == task.id
                            && self.states[*sibling] != TaskState::Done
                    })
                    .collect();
                for twin in twins {
                    self.log_task(twin, TASK_DONE);
                    self.states[twin] = TaskState::Done;
                    self.list(twin);
                }
                // A later step done before goes on done, and a paused one waits again (an
                // artifact's perk steps when its item is worn again, [`ObjectiveRun::sync_unworn`]).
                let next = siblings
                    .iter()
                    .skip_while(|sibling| **sibling != index)
                    .skip(1)
                    .find(|sibling| self.states[**sibling] != TaskState::Done);
                match next {
                    Some(next) if matches!(self.states[*next], TaskState::Paused { .. }) => {
                        self.unpause(*next);
                    }
                    Some(next) => self.activate(*next, now_ms, effects),
                    None => self.complete(parent, now_ms, effects),
                }
            }
            TaskKind::Partial => {
                for sibling in siblings {
                    self.stop(*sibling);
                }
                self.complete(parent, now_ms, effects);
            }
            // The player died in a step that resets on death: the step starts again.
            TaskKind::Simple if tree.resets_on_death(index) => {
                for sibling in siblings {
                    self.reset(*sibling);
                }
                for sibling in siblings {
                    self.activate(*sibling, now_ms, effects);
                }
            }
            TaskKind::Simple
                if siblings.iter().all(|sibling| {
                    self.states[*sibling] == TaskState::Done || tree.resets_on_death(*sibling)
                }) =>
            {
                for sibling in siblings {
                    self.stop(*sibling);
                }
                self.complete(parent, now_ms, effects);
            }
            _ => {}
        }
    }

    /// Puts task `index` and its children back to before their start, done ones too.
    fn reset(&mut self, index: usize) {
        self.states[index] = TaskState::Idle;
        let tree = Arc::clone(&self.tree);
        for child in &tree.tasks[index].children {
            self.reset(*child);
        }
    }

    /// Stops task `index` and its children unless done.
    fn stop(&mut self, index: usize) {
        if self.states[index] == TaskState::Done {
            return;
        }
        self.states[index] = TaskState::Idle;
        let tree = Arc::clone(&self.tree);
        for child in &tree.tasks[index].children {
            self.stop(*child);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const NOW: u64 = 1000;
    const TIMER_S: f64 = 2.0;
    const TIMER_MS: u64 = 2000;
    const AREA: Position = Position {
        x: 755.87,
        y: 342.49,
        z: 20.9,
    };

    fn row(task_id: &str, kind: &str) -> TaskRow {
        TaskRow {
            task_id: task_id.to_owned(),
            kind: kind.to_owned(),
            ..TaskRow::default()
        }
    }

    fn with_item(task_id: &str, kind: &str, item: &str) -> TaskRow {
        TaskRow {
            item_name: Some(item.to_owned()),
            ..row(task_id, kind)
        }
    }

    fn with_condition(task_id: &str, kind: &str, condition: &str) -> TaskRow {
        TaskRow {
            fail_on_condition: Some(condition.to_owned()),
            ..row(task_id, kind)
        }
    }

    fn container(task_id: &str, kind: &str, children: &[&str]) -> TaskRow {
        TaskRow {
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..row(task_id, kind)
        }
    }

    #[test]
    fn a_game_mode_task_counts_its_entry_and_a_give_task_gives_its_item() {
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Give", "Enter"]),
            TaskRow {
                target_qty: Some(2),
                ..with_item("Give", "TaskGiveItem", "WorkOrder_T1")
            },
            TaskRow {
                game_mode_id: Some("DungeonAmrine".to_owned()),
                ..row("Enter", "TaskGameMode")
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, effects) = ObjectiveRun::start(tree, 0);
        assert!(effects.contains(&Effect::GiveItem("WorkOrder_T1".to_owned(), 2)));
        assert!(run.is_done("Give"), "a give task is done once it gave");
        run.event(Event::GameModeEntered("DungeonEbonscale00"), 0);
        assert!(!run.is_done("Enter"), "another game mode");
        run.event(Event::GameModeEntered("dungeonamrine"), 0);
        assert!(run.finished(), "entering its game mode ends it");
    }

    /// Build 25810808, `12A_MSQ_15_DefeatNavigator`: the altar's game event or the navigator's
    /// kill ends the altar step; then the navigator's blunderbuss and the altar's shard.
    #[test]
    fn a_done_object_task_is_owed_while_its_objective_waits_for_its_fight() {
        const ALTAR_TAG: &str = "IO_MB_MSQ2_DefeatNavigator_Altar";
        const ALTAR_EVENT: &str = "MB_MSQ2_DefeatNavigator_Altar_interact";
        const NAVIGATOR: &str = "Undead_Navigator_Named_12MB01d";
        const GUN: &str = "12A_MSQ_15_PirateBlunderbuss";
        let rows = vec![
            container(
                "Root",
                "ConsecutiveTaskContainer",
                &["Altar", "Gun", "After"],
            ),
            TaskRow {
                interact_tag: Some(ALTAR_TAG.to_owned()),
                ..container("Altar", "PartialTaskContainer", &["Use", "Kill"])
            },
            TaskRow {
                kill_enemy_type: Some(ALTAR_EVENT.to_owned()),
                target_qty: Some(1),
                ..row("Use", "TaskGameEvent")
            },
            TaskRow {
                kill_enemy_type: Some(NAVIGATOR.to_owned()),
                target_qty: Some(1),
                ..row("Kill", "TaskKillContribution")
            },
            TaskRow {
                item_drop_vc: Some(NAVIGATOR.to_owned()),
                item_drop_probability: Some(100),
                target_qty: Some(1),
                ..with_item("Gun", "TaskHaveAndReturnItems", GUN)
            },
            with_item("After", "TaskEquipItem", "SwordT1"),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        assert_eq!(
            run.owed_interact(),
            None,
            "the altar is open: its container waits"
        );
        run.event(Event::GameEvent(ALTAR_EVENT), 0);
        assert_eq!(
            run.owed_interact(),
            Some(ALTAR_TAG),
            "the altar is closed and the gun is not there"
        );
        run.event(
            Event::ItemGained {
                item: GUN,
                quantity: 1,
            },
            0,
        );
        assert_eq!(run.owed_interact(), None, "with the gun, no fight is owed");
    }

    #[test]
    fn an_active_task_of_any_type_opens_the_quest_interacts_of_its_tag() {
        // Build 25810808: `0511_0101_d_01_01_GameEvent_0513_LighthouseLure_interact` waits for
        // the lure's game event and names the lure's interact tag.
        const LURE_TAG: &str = "IO_0513_LighthouseLure";
        const LURE_EVENT: &str = "0513_LighthouseLure_interact";
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Lure", "After"]),
            TaskRow {
                kill_enemy_type: Some(LURE_EVENT.to_owned()),
                interact_tag: Some(LURE_TAG.to_owned()),
                target_qty: Some(1),
                ..row("Lure", "TaskGameEvent")
            },
            with_item("After", "TaskEquipItem", "SwordT1"),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        assert!(run.enables_interact(LURE_TAG));
        assert!(run.enables_interact("io_0513_lighthouselure"), "any case");
        assert!(!run.enables_interact("IO_0511_PowderkegA"));
        run.event(Event::GameEvent(LURE_EVENT), 0);
        assert!(
            !run.enables_interact(LURE_TAG),
            "a done task opens its interacts no more"
        );
    }

    #[test]
    fn a_run_names_its_waiting_steps_and_a_tree_its_unlocks() {
        let rows = vec![
            container(
                "Root",
                "ConsecutiveTaskContainer",
                &["Unlock", "Both", "Last"],
            ),
            with_item("Unlock", "TaskUnlockAchievement", "Walk_Unlock"),
            container("Both", "SimpleTaskContainer", &["Swap", "Kill"]),
            with_item("Swap", "TaskTemporaryUnlockAchievement", "Walk_Swap"),
            TaskRow {
                kill_enemy_type: Some("Boar".to_owned()),
                target_qty: Some(2),
                ..row("Kill", "TaskKillContribution")
            },
            with_item("Last", "TaskEquipItem", "SwordT1"),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        assert_eq!(
            tree.unlocks().collect::<Vec<_>>(),
            ["Walk_Unlock", "Walk_Swap"]
        );
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let waiting = |run: &ObjectiveRun| -> Vec<(String, u32)> {
            run.waiting_steps()
                .into_iter()
                .map(|(task, _, progress)| (task.to_owned(), progress))
                .collect()
        };
        assert_eq!(
            waiting(&run),
            [("Kill".to_owned(), 0)],
            "no container, no done step"
        );
        let boar = Event::Killed {
            vitals_id: "Boar",
            categories: &[],
            spawn_categories: &[],
        };
        run.event(boar, 0);
        assert_eq!(
            waiting(&run),
            [("Kill".to_owned(), 1)],
            "its progress so far"
        );
        run.event(boar, 0);
        assert_eq!(waiting(&run), [("Last".to_owned(), 0)], "the next step");
    }

    #[test]
    fn an_achievement_task_reads_its_expression() {
        /// The retail form of `95_s01_05_CROW_CanonAndCoin` (build 25810808): either of two.
        const EITHER: &str = "95_CROW_Cannon || 95_CROW_Coin";
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Either"]),
            with_item("Either", "TaskAchievement", EITHER),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let synced = |achieved: &dyn Fn(&str) -> bool| {
            let (mut run, _) = ObjectiveRun::start(Arc::clone(&tree), 0);
            run.sync(
                &Facts {
                    held: &[],
                    places: None,
                    achieved: Some(achieved),
                    level: None,
                    territories: None,
                    of_family: None,
                    house_score: None,
                },
                0,
            );
            run.is_done("Either")
        };
        assert!(!synced(&|_| false), "neither");
        assert!(synced(&|id| id == "95_CROW_Coin"), "the second one");
    }

    #[test]
    fn a_poi_task_with_a_tag_list_is_done_in_any_of_them() {
        /// Retail `95A_S02_VoicesoftheDesert` (build 25810808), the first two of its six.
        const NESTS: &str = "CrowsNest_50426,CrowsNest_30334";
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Nest"]),
            TaskRow {
                poi_tag: Some(NESTS.to_owned()),
                ..container("Nest", "TaskGoToPOITag", &[])
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let synced = |places: &[&str]| {
            let (mut run, _) = ObjectiveRun::start(Arc::clone(&tree), 0);
            run.sync(
                &Facts {
                    held: &[],
                    places: Some(places),
                    achieved: None,
                    level: None,
                    territories: None,
                    of_family: None,
                    house_score: None,
                },
                0,
            );
            run.is_done("Nest")
        };
        assert!(!synced(&["CrowsNest_99999"]), "another nest");
        assert!(synced(&["crowsnest_30334"]), "the second of the list");
    }

    #[test]
    fn a_ride_task_counts_each_section_and_ends_at_the_finish() {
        /// Retail Hermit's Rally: `EF_Tour_0`, 8 sections (start, 6 checkpoints, finish).
        const COURSE: &str = "EF_Tour_0";
        const SECTIONS: u32 = 8;
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Ride"]),
            TaskRow {
                target_qty: Some(1),
                ..with_item("Ride", "TaskQuickCourse", COURSE)
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let ride = |run: &ObjectiveRun| {
            run.progress()
                .into_iter()
                .find(|task| task.task == lowercase_crc32("Ride"))
                .map(|task| (task.progress, task.status))
        };
        let pass = |run: &mut ObjectiveRun, course: &str, section| {
            run.event(
                Event::QuickCourseSection {
                    course,
                    section,
                    sections: SECTIONS,
                },
                0,
            );
        };
        pass(&mut run, "ef_tour_0", 0);
        assert_eq!(ride(&run), Some((1, TaskStatus::Running)), "the start gate");
        pass(&mut run, COURSE, 1);
        assert_eq!(ride(&run), Some((2, TaskStatus::Running)));
        pass(&mut run, "EF_Tour_1", 2);
        assert_eq!(ride(&run), Some((2, TaskStatus::Running)), "another course");
        pass(&mut run, COURSE, 0);
        assert_eq!(ride(&run), Some((1, TaskStatus::Running)), "a new ride");
        pass(&mut run, COURSE, SECTIONS - 1);
        assert_eq!(
            ride(&run),
            Some((SECTIONS, TaskStatus::Done)),
            "retail: 8, Complete"
        );
        assert!(run.finished());
    }

    #[test]
    fn a_carried_item_is_given_at_its_start_and_goes_back_at_the_end() {
        // Retail rows of `FactionIntro_Syndicate_Vector`; the note task's
        // `ChestDropProbability` 100 does not make it wait for a container (retail
        // `factionintro_marauders_vector`: the same rows were complete at the accept).
        const NOTE: &str = "MI_SummonsNote";
        let rows = vec![
            container(
                "Root",
                "SimpleTaskContainer",
                &["TransportNote", "HaveNote"],
            ),
            TaskRow {
                chest_drop_probability: Some(100),
                enforce_location: true,
                ..with_item("TransportNote", "TaskGiveAndTakeItem", NOTE)
            },
            with_item("HaveNote", "TaskHaveAndReturnItems", NOTE),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, effects) = ObjectiveRun::start(Arc::clone(&tree), 0);
        assert!(effects.contains(&Effect::GiveItem(NOTE.to_owned(), 1)));
        assert!(run.is_done("TransportNote"), "done at its start");
        assert!(run.chest_drops().is_empty(), "no container drop");
        assert!(!run.finished(), "the note is not in the bag yet");
        run.sync_held(&[(NOTE, 1, false)], 0);
        assert!(run.finished(), "the given note is held");
        assert!(tree.returned_items().contains(&(NOTE.to_owned(), 1)));
    }

    #[test]
    fn a_resumed_run_gives_the_item_of_a_give_task_a_save_left_waiting() {
        // A save from before the give-at-start fix holds the vector note task as waiting.
        const NOTE: &str = "MI_SummonsNote";
        /// The root and its two tasks.
        const ROOT_AND_TWO_TASKS: usize = 3;
        let rows = vec![
            container(
                "Root",
                "SimpleTaskContainer",
                &["TransportNote", "HaveNote"],
            ),
            with_item("TransportNote", "TaskGiveAndTakeItem", NOTE),
            with_item("HaveNote", "TaskHaveAndReturnItems", NOTE),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let waiting = QuestTask::Active {
            progress: 0,
            due_in_ms: None,
        };
        let saved = QuestRun {
            tasks: vec![waiting; ROOT_AND_TWO_TASKS],
            listed: Vec::new(),
            mission: None,
        };
        let mut run = ObjectiveRun::resume(Arc::clone(&tree), &saved, 0).expect("fits");
        let effects = run.start_waiting_starts(0);
        assert!(effects.contains(&Effect::GiveItem(NOTE.to_owned(), 1)));
        assert!(run.is_done("TransportNote"));
        assert!(!run.is_done("HaveNote"), "a waiting item task still waits");
        assert!(
            run.start_waiting_starts(0).is_empty(),
            "a done give task gives nothing again"
        );
    }

    #[test]
    fn a_patrol_task_needs_a_whole_stay_in_its_place() {
        const STAY_MS: u64 = 90_000;
        let rows = vec![TaskRow {
            poi_tag: Some("poi_30037_factionarea".to_owned()),
            duration: Some(90.0),
            ..row("Patrol", "PatrolTask")
        }];
        let tree = Arc::new(TaskBook::new(rows).tree("Patrol").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let inside = ["poi_30037_factionarea"];
        let outside: [&str; 0] = [];
        let facts = |places| Facts {
            held: &[],
            places: Some(places),
            achieved: None,
            level: None,
            territories: None,
            of_family: None,
            house_score: None,
        };
        run.sync(&facts(&inside), 0);
        run.sync(&facts(&outside), STAY_MS / 2);
        run.tick(STAY_MS);
        assert!(!run.finished(), "a leave starts the stay again");
        run.sync(&facts(&inside), STAY_MS);
        run.tick(2 * STAY_MS - 1);
        assert!(!run.finished());
        run.tick(2 * STAY_MS);
        assert!(run.finished(), "a whole stay ends it");
    }

    #[test]
    fn an_area_of_a_level_volume_counts_inside_it_and_a_leave_outside_it() {
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Enter", "Leave"]),
            TaskRow {
                target_tag: Some("99F_StealBoat_GoToCauseway".to_owned()),
                ..row("Enter", "TaskTriggerArea")
            },
            TaskRow {
                target_tag: Some("12A_LeaveLochnir".to_owned()),
                trigger_area_type: Some(LEAVE_AREA_TYPE.to_owned()),
                ..row("Leave", "TaskTriggerArea")
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let facts = |places| Facts {
            held: &[],
            places: Some(places),
            achieved: None,
            level: None,
            territories: None,
            of_family: None,
            house_score: None,
        };
        run.sync(&facts(&["12a_leavelochnir"]), 0);
        assert!(!run.is_done("Enter"), "not in the causeway volume");
        run.sync(
            &facts(&["99F_StealBoat_GoToCauseway", "12A_LeaveLochnir"]),
            0,
        );
        assert!(run.is_done("Enter"), "in its volume");
        assert!(!run.is_done("Leave"), "still in Lochnir");
        run.sync(&facts(&[]), 0);
        assert!(run.finished(), "out of Lochnir");
    }

    #[test]
    fn a_have_level_task_waits_for_the_character_or_progression_level() {
        let rows = vec![
            container("Root", "SimpleTaskContainer", &["Level", "Fishing"]),
            TaskRow {
                target_qty: Some(25),
                ..row("Level", "TaskHaveLevel")
            },
            TaskRow {
                target_qty: Some(100),
                ..with_item("Fishing", "TaskHaveLevel", "Fishing")
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let levels = |character: u32, fishing: u32| {
            move |progression: Option<&str>, _points: bool| match progression {
                None => Some(character),
                Some(_) => Some(fishing),
            }
        };
        let low = levels(24, 100);
        let facts = Facts {
            held: &[],
            places: None,
            achieved: None,
            level: Some(&low),
            territories: None,
            of_family: None,
            house_score: None,
        };
        run.sync(&facts, 0);
        assert!(!run.is_done("Level") && run.is_done("Fishing"));
        let high = levels(25, 100);
        let facts = Facts {
            level: Some(&high),
            territories: None,
            of_family: None,
            house_score: None,
            ..facts
        };
        run.sync(&facts, 0);
        assert!(run.finished(), "level 25 is reached");
    }

    #[test]
    fn a_conversation_state_task_is_done_by_a_talk_with_its_npc() {
        let rows = vec![
            container("Root", "SimpleTaskContainer", &["Iseul", "Npc"]),
            TaskRow {
                ui_screen_tag: Some("12_01_JeongIseul".to_owned()),
                ..with_item("Iseul", "TaskConversationState", "12_JeongIseul")
            },
            TaskRow {
                ui_screen_tag: Some("NPC_16195_State_3".to_owned()),
                ..row("Npc", "TASKCONVERSATIONSTATE")
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        run.event(Event::Talked("12_Grace"), 0);
        assert!(!run.is_done("Iseul"));
        run.event(Event::Talked("12_JeongIseul"), 0);
        assert!(run.is_done("Iseul"));
        run.event(Event::Talked("NPC_16195"), 0);
        assert!(run.finished());
    }

    #[test]
    fn a_task_a_consecutive_container_lists_twice_is_done_with_its_first_copy() {
        // Build 25810808: `04A_Side05_03_03B_Container_DeadDrop` lists `03B_GetDelivery` twice,
        // then the dead drop's game event.
        const PARCEL: &str = "04aSide05_03_Delivery";
        const DROP_EVENT: &str = "04aSide05_03_Delivery";
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Get", "Get", "Drop"]),
            TaskRow {
                target_qty: Some(1),
                ..with_item("Get", "TaskGatherAndReturnItems", PARCEL)
            },
            TaskRow {
                kill_enemy_type: Some(DROP_EVENT.to_owned()),
                target_qty: Some(1),
                ..row("Drop", "TaskGameEvent")
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let waiting = |run: &ObjectiveRun| -> Vec<String> {
            run.waiting_steps()
                .into_iter()
                .map(|(id, _, _)| id.to_owned())
                .collect()
        };
        assert_eq!(waiting(&run), vec!["Get".to_owned()]);
        run.event(
            Event::ItemGained {
                item: PARCEL,
                quantity: 1,
            },
            0,
        );
        assert_eq!(
            waiting(&run),
            vec!["Drop".to_owned()],
            "the one parcel ends both copies"
        );
        run.event(Event::GameEvent(DROP_EVENT), 0);
        assert!(run.finished());
    }

    #[test]
    fn a_require_gather_task_counts_gathers_only() {
        let rows = vec![TaskRow {
            target_qty: Some(2),
            ..with_item("Herbs", "TaskRequireGatherItems", "HerbT1")
        }];
        let tree = Arc::new(TaskBook::new(rows).tree("Herbs").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        run.event(
            Event::ItemGained {
                item: "HerbT1",
                quantity: 5,
            },
            0,
        );
        assert!(!run.finished(), "a loot or a trade is no gather");
        run.event(
            Event::Gathered {
                item: "HerbT1",
                quantity: 1,
            },
            0,
        );
        assert!(!run.finished());
        run.event(
            Event::Gathered {
                item: "herbt1",
                quantity: 1,
            },
            0,
        );
        assert!(run.finished(), "two gathered");
    }

    #[test]
    fn a_temporary_unlock_sets_its_achievement_at_once_and_names_it_for_the_end() {
        // Client rows of `1225_0101a` (Truffle Fever's down payment): a slice swap, then a talk.
        const SWAP: &str = "SwapActive_1225_CampfirePropsMB_On";
        let rows = vec![
            container(
                "Root",
                "ConsecutiveTaskContainer",
                &["Swap", "Later", "Talk"],
            ),
            with_item("Swap", "TaskTemporaryUnlockAchievement", SWAP),
            with_item(
                "Later",
                "TaskTemporaryUnlockAchievement",
                "SwapActive_Later",
            ),
            with_item("Talk", "TaskConversationState", "1225_Npc"),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (run, effects) = ObjectiveRun::start(tree, 0);
        assert_eq!(
            achievements(&effects),
            [SWAP, "SwapActive_Later"],
            "set when added, done at once"
        );
        assert!(!run.finished(), "the talk waits");
        assert_eq!(run.temporary_unlocks(), [SWAP, "SwapActive_Later"]);
    }

    #[test]
    fn a_territory_task_waits_for_its_territory_and_its_point_of_interest() {
        // Client row `Quest_03190_Task_8`: Windsward's settlement on territory 12.
        const SETTLEMENT: &str = "Windsward_Settlement_01";
        let rows = vec![TaskRow {
            territory_id: Some(12),
            poi_tag: Some(SETTLEMENT.to_owned()),
            ..row("Go", "TASKGOTOPOITAGONTERRITORY")
        }];
        let tree = Arc::new(TaskBook::new(rows).tree("Go").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let mut sync = |territories: &[u32], places: &[&str]| {
            run.sync(
                &Facts {
                    held: &[],
                    places: Some(places),
                    achieved: None,
                    level: None,
                    territories: Some(territories),
                    of_family: None,
                    house_score: None,
                },
                0,
            );
            run.finished()
        };
        assert!(!sync(&[6], &[SETTLEMENT]), "another territory");
        assert!(!sync(&[12], &[]), "not at the settlement");
        assert!(sync(&[12], &[SETTLEMENT]));
    }

    #[test]
    fn a_use_items_task_counts_uses_of_its_item() {
        // Client row `09A_S0_UsePotion`.
        let rows = vec![TaskRow {
            target_qty: Some(2),
            ..with_item("Use", "TaskUseItems", "09A_S0_SporeElixir")
        }];
        let tree = Arc::new(TaskBook::new(rows).tree("Use").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        run.event(Event::ItemUsed("09A_S0_SporeElixir"), 0);
        run.event(Event::ItemUsed("FoodT1"), 0);
        assert!(!run.finished(), "food is another item");
        run.event(Event::ItemUsed("09a_s0_sporeelixir"), 0);
        assert!(run.finished(), "two uses");
    }

    #[test]
    fn fishing_step_tasks_count_their_own_step() {
        // Client rows `C91_FQ_02_01` to `C91_FQ_02_04`: equip once, then 3 casts, hooks and reels.
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Equip", "Cast"]),
            row("Equip", "TaskFishingEquip"),
            TaskRow {
                target_qty: Some(3),
                ..row("Cast", "TaskFishingCast")
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        run.event(Event::Fishing(FishingStep::Cast), 0);
        assert!(run.is_active("Equip"), "a cast before the pole is out");
        run.event(Event::Fishing(FishingStep::Equip), 0);
        assert!(run.is_done("Equip"));
        for _ in 0..2 {
            run.event(Event::Fishing(FishingStep::Cast), 0);
        }
        run.event(Event::Fishing(FishingStep::Hook), 0);
        assert!(!run.finished(), "two casts and a hook");
        run.event(Event::Fishing(FishingStep::Cast), 0);
        assert!(run.finished(), "three casts");
    }

    #[test]
    fn catch_tasks_count_the_fish_their_rule_takes() {
        // Client rows `C91_FQ_06_02` (8 fish of length 20 or more), `C91_FQ_08_02` (5 of weight
        // 30 or more), `C91_FQ_04_02` (3 at hotspots) and `C91_FQ_05_01` (15 of any).
        let rows = vec![
            container(
                "Root",
                "SimpleTaskContainer",
                &["Long", "Heavy", "Spot", "Any"],
            ),
            TaskRow {
                target_threshold: Some(20.0),
                ..row("Long", "TaskFishingCatchLength")
            },
            TaskRow {
                target_threshold: Some(30.0),
                ..row("Heavy", "TaskFishingCatchWeight")
            },
            row("Spot", "TaskFishingHotspotAny"),
            TaskRow {
                target_qty: Some(2),
                ..row("Any", "TaskFishingCatchAnyFish")
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let fish = |length, weight, hotspot| {
            Event::FishCaught(FishCaught {
                item: "FishingSalmonMediumT1",
                length,
                weight,
                hotspot,
            })
        };
        run.event(fish(19.5, 29.0, false), 0);
        assert!(run.is_active("Long") && run.is_active("Heavy") && run.is_active("Spot"));
        assert!(run.is_active("Any"), "one of two");
        run.event(fish(20.0, 31.0, true), 0);
        assert!(
            run.finished(),
            "long, heavy, at a hotspot and the second fish"
        );
    }

    #[test]
    fn a_quest_fish_bites_in_its_water_and_territory_while_its_task_waits() {
        // Client row `1323_0101_d_01_TaskFishingCatchFish`: 3 slimy boots at 50% in territory 13;
        // `C91_FQ_03_01`: a snail at 25% in fresh water.
        const BOOT: &str = "1323_0101_SlimyBoot";
        const SNAIL: &str = "FishingSnailSmallT2";
        let rows = vec![
            container(
                "Root",
                "SimpleTaskContainer",
                &["Boot", "Snail", "Sturgeon"],
            ),
            TaskRow {
                item_drop_probability: Some(50),
                territory_id: Some(13),
                target_qty: Some(3),
                guaranteed_drop_attempts: Some(5),
                ..with_item("Boot", "TaskFishingCatchFish", BOOT)
            },
            TaskRow {
                item_drop_probability: Some(25),
                loot_tag: Some("Fresh".to_owned()),
                ..with_item("Snail", "TaskFishingCatchFish", SNAIL)
            },
            with_item(
                "Sturgeon",
                "TaskFishingCatchFish",
                "FishingSummerMedleySturgeonSmallT3",
            ),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        assert_eq!(
            run.fish_drops("Salt", &[13]),
            [(BOOT.to_owned(), 50, Some(5))]
        );
        assert_eq!(
            run.fish_drops("Fresh", &[12]),
            [(SNAIL.to_owned(), 25, None)],
            "a sturgeon without a chance is no quest fish"
        );
        run.event(
            Event::FishCaught(FishCaught {
                item: SNAIL,
                length: 1.0,
                weight: 1.0,
                hotspot: false,
            }),
            0,
        );
        assert!(run.is_done("Snail"));
        assert!(
            run.fish_drops("Fresh", &[12]).is_empty(),
            "its task is done"
        );
    }

    #[test]
    fn salvage_and_family_tasks_count_their_item_and_family() {
        // Client rows `C91_FQ_03_02_TaskSalvageSnail`, `06A_TS_02_ForgeSword_craftRecipe` and
        // `06A_TS_02_ForgeSword_have_1hSwordT2`.
        const SWORD: &str = "SwordAbilityTable";
        let rows = vec![
            container(
                "Root",
                "ConsecutiveTaskContainer",
                &["Salvage", "Forge", "Have"],
            ),
            with_item("Salvage", "TaskSalvageItem", "FishingSnailSmallT2"),
            TaskRow {
                crafting_recipe_id: Some(SWORD.to_owned()),
                ..with_item("Forge", "TaskCraftWeaponFamily", "1hSwordT2")
            },
            with_item("Have", "TaskHaveItemsWithWeaponFamily", SWORD),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        run.event(
            Event::Salvaged {
                item: "fishingsnailsmallt2",
                quantity: 1,
            },
            0,
        );
        assert!(run.is_done("Salvage"));
        run.event(Event::CraftedFamilies(&["Weapon".to_owned()]), 0);
        assert!(run.is_active("Forge"), "not a sword");
        run.event(
            Event::CraftedFamilies(&["Weapon".to_owned(), SWORD.to_owned()]),
            0,
        );
        assert!(run.is_done("Forge"));
        let of_family = |item: &str, family: &str| item == "1hSword_T2" && family == SWORD;
        const HELD: [(&str, u32, bool); 1] = [("1hSword_T2", 1, false)];
        let facts = |held: &'static [(&'static str, u32, bool)]| Facts {
            held,
            places: None,
            achieved: None,
            level: None,
            territories: None,
            of_family: Some(&of_family),
            house_score: None,
        };
        run.sync(&facts(&[("IronIngotT2", 4, false)]), 0);
        assert!(run.is_active("Have"), "no sword held");
        run.sync(&facts(&HELD), 0);
        assert!(run.finished());
    }

    #[test]
    fn a_house_task_waits_for_its_decoration_score_and_a_faction_task_for_a_pick() {
        // Client rows `1225_0201_d_01_PurchaseHouse` and
        // `FactionIntro_Covenant_Recruitment_JoinFaction`; decoration scores of the retail
        // housing ledgers (a new house 0, a decorated one 1.68).
        let rows = vec![
            container("Root", "SimpleTaskContainer", &["House", "Join"]),
            TaskRow {
                target_qty: Some(1),
                ..row("House", "TaskHouseScore")
            },
            with_item("Join", "TaskChooseFaction", "9814_Beyza"),
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        const NEW_HOUSE_SCORE: f32 = 0.0;
        const UNDER_TARGET_SCORE: f32 = 0.96;
        const DECORATED_SCORE: f32 = 1.68;
        let facts = |house_score| Facts {
            held: &[],
            places: None,
            achieved: None,
            level: None,
            territories: None,
            of_family: None,
            house_score,
        };
        run.sync(&facts(None), 0);
        run.sync(&facts(Some(NEW_HOUSE_SCORE)), 0);
        assert!(run.is_active("House"), "a house bought, not decorated");
        run.sync(&facts(Some(UNDER_TARGET_SCORE)), 0);
        assert!(run.is_active("House"), "under the target");
        run.sync(&facts(Some(DECORATED_SCORE)), 0);
        assert!(!run.is_active("House"), "decorated over the target");
        assert!(run.is_active("Join"));
        run.event(Event::FactionChosen(3), 0);
        assert!(run.finished());
    }

    #[test]
    fn a_song_task_counts_its_song_near_its_place_and_a_dungeon_task_its_end() {
        // Client rows `13_Summer_09_PlayWithBand_playLocation1` and
        // `S04_GT_EXPD_RPT_04_KillIceBoss`.
        const STAGE: Position = Position {
            x: 9308.0,
            y: 2827.0,
            z: 76.0,
        };
        let rows = vec![
            container("Root", "SimpleTaskContainer", &["Play", "Boss"]),
            TaskRow {
                override_location: Some("9308 2827 76".to_owned()),
                ..with_item("Play", "TaskPerformSong", "FlourishEasy")
            },
            TaskRow {
                game_mode_id: Some("DungeonGreatCleave00".to_owned()),
                ..row("Boss", "TaskCompleteDungeon")
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let far = Position {
            x: STAGE.x + TRIGGER_RADIUS_M + 1.0,
            ..STAGE
        };
        run.event(
            Event::SongPerformed {
                song: "FlourishEasy",
                at: far,
            },
            0,
        );
        run.event(
            Event::SongPerformed {
                song: "WaltzEasy",
                at: STAGE,
            },
            0,
        );
        assert!(
            run.is_active("Play"),
            "away from the stage, or another song"
        );
        run.event(
            Event::SongPerformed {
                song: "flourisheasy",
                at: STAGE,
            },
            0,
        );
        assert!(run.is_done("Play"));
        run.event(Event::GameModeEntered("DungeonGreatCleave00"), 0);
        assert!(run.is_active("Boss"), "entered, not finished");
        run.event(Event::GameModeCompleted("DungeonGreatCleave00"), 0);
        assert!(run.finished());
    }

    #[test]
    fn a_go_to_with_only_a_location_and_a_give_with_only_an_interact_wait_for_them() {
        // Client rows `03_SQ_04_WulfstanGlyphs_GoToKazu` and
        // `12A_MSQ_24_DefeatGawain_CollectCrownItem`; a refine task is a craft of its recipe.
        const KAZU: Position = Position {
            x: 10193.93,
            y: 7940.685,
            z: 471.42,
        };
        let rows = vec![
            container("Root", "SimpleTaskContainer", &["Kazu", "Crown", "Kiln"]),
            TaskRow {
                override_location: Some("10193.929688 7940.685059 471.424255".to_owned()),
                ..row("Kazu", "TaskGoToPOITag")
            },
            TaskRow {
                interact_tag: Some("IO_MB_MSQ2_DefeatGawain_Crown".to_owned()),
                ..row("Crown", "TaskGiveItem")
            },
            TaskRow {
                crafting_recipe_id: Some("GypsumOrb".to_owned()),
                ..row("Kiln", "TaskRefineRecipe")
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (mut run, effects) = ObjectiveRun::start(tree, 0);
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::GiveItem(..))),
            "the crown task gives nothing: {effects:?}"
        );
        assert!(run.is_active("Kazu") && run.is_active("Crown") && run.is_active("Kiln"));
        run.event(Event::Moved(KAZU), 0);
        run.event(Event::Interacted("io_mb_msq2_defeatgawain_crown"), 0);
        run.event(Event::Crafted("GypsumOrb"), 0);
        assert!(run.finished());
    }

    #[test]
    fn a_multiple_recipe_task_counts_crafts_of_any_of_its_recipes() {
        // Client row `Quest_03194_Task_18`: 5 crafts of the T3 boxes.
        let rows = vec![TaskRow {
            item_drop_vc: Some("WeaponsBoxT3,ArmorBoxT3,JewelryBoxT3".to_owned()),
            target_qty: Some(2),
            ..row("Boxes", "TASKCRAFTMULTIPLERECIPES")
        }];
        let tree = Arc::new(TaskBook::new(rows).tree("Boxes").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        run.event(Event::Crafted("WeaponsBoxT3"), 0);
        run.event(Event::Crafted("IngotT3"), 0);
        assert!(!run.finished(), "an ingot is not a box");
        run.event(Event::Crafted("armorboxt3"), 0);
        assert!(run.finished(), "two boxes");
    }

    #[test]
    fn a_cyclic_state_task_counts_a_gather_in_its_state_and_stays_active() {
        // Client row `99C_MSQ_03_AncientBridge_interact_puzzle1_stone2`: state 2, StayActive.
        const STONE: &str = "Cyclic_99C_MSQ_puzzle1_stone2";
        let rows = vec![TaskRow {
            item_drop_probability: Some(2),
            stay_active: true,
            ..with_item("Stone", "TaskGatherCyclicState", STONE)
        }];
        let tree = Arc::new(TaskBook::new(rows).tree("Stone").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        for state in [0, 1] {
            run.event(
                Event::CyclicGathered {
                    cyclic: STONE,
                    state,
                },
                0,
            );
        }
        assert!(!run.finished(), "states 0 and 1 are not the target");
        run.event(
            Event::CyclicGathered {
                cyclic: "cyclic_99c_msq_puzzle1_stone2",
                state: 2,
            },
            0,
        );
        assert!(run.finished(), "the third turn is state 2");
        assert_eq!(
            run.progress().first().map(|task| task.status),
            Some(TaskStatus::DoneActive),
            "retail: CompleteActive"
        );
    }

    /// A mission's tasks at its place: a kill and an item from containers there.
    fn placed_rows() -> Vec<TaskRow> {
        const PLACE: &str = "AE_Elite_50119";
        vec![
            container("Root", "SimpleTaskContainer", &["Kill", "Items"]),
            TaskRow {
                kill_enemy_type: Some("Wolf".to_owned()),
                poi_tag: Some(PLACE.to_owned()),
                enforce_location: true,
                ..row("Kill", "TaskKillContribution")
            },
            TaskRow {
                item_name: Some("FastenersT4".to_owned()),
                poi_tag: Some(PLACE.to_owned()),
                enforce_location: true,
                chest_drop_probability: Some(100),
                ..row("Items", "TaskHaveAndReturnItems")
            },
        ]
    }

    #[test]
    fn a_placed_task_counts_only_in_its_place() {
        let book = TaskBook::new(placed_rows());
        let tree = Arc::new(book.tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        let wolf = Event::Killed {
            vitals_id: "Wolf_Grey",
            categories: &[],
            spawn_categories: &[],
        };
        let outside: [&str; 0] = [];
        let facts = |places| Facts {
            held: &[],
            places: Some(places),
            achieved: None,
            level: None,
            territories: None,
            of_family: None,
            house_score: None,
        };
        run.sync(&facts(&outside), 0);
        run.event(wolf, 0);
        assert!(
            !run.is_done("Kill"),
            "a kill outside the place does not count"
        );
        assert!(run.chest_drops().is_empty(), "no container drop outside");
        run.sync(&facts(&["ae_elite_50119"]), 0);
        assert_eq!(run.chest_drops(), [("FastenersT4".to_owned(), 100)]);
        run.event(wolf, 0);
        assert!(run.is_done("Kill"), "inside it counts");
        assert_eq!(run.tree.returned_items(), [("FastenersT4".to_owned(), 1)]);
    }

    #[test]
    fn a_have_items_task_drops_its_item_from_containers_and_from_its_kills() {
        // Client rows `13A_SQ_21_SwampPerfume_Task_Loot_Chests_Laudanum` (`TaskHaveItems`,
        // `ChestDropProbability` 100) and `1625_0502_d_04_01_02_Gather_2_AlligatorTeeth`
        // (`TaskHaveItems`, `ItemDropVC` `Alligator_Black_16BS05`).
        const LAUDANUM: &str = "1334_0201_Laudanum";
        const TEETH: &str = "1625_0502_AlligatorTeeth";
        const ALLIGATOR: &str = "Alligator_Black_16BS05";
        let rows = vec![
            container("Root", "SimpleTaskContainer", &["Chests", "Teeth"]),
            TaskRow {
                chest_drop_probability: Some(100),
                target_qty: Some(5),
                ..with_item("Chests", "TaskHaveItems", LAUDANUM)
            },
            TaskRow {
                item_drop_vc: Some(ALLIGATOR.to_owned()),
                item_drop_probability: Some(100),
                target_qty: Some(2),
                ..with_item("Teeth", "TaskHaveItems", TEETH)
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (run, _) = ObjectiveRun::start(tree, 0);
        assert_eq!(run.chest_drops(), [(LAUDANUM.to_owned(), 100)]);
        let spawner = [lowercase_crc32(ALLIGATOR)];
        assert_eq!(
            run.kill_drops("Alligator_Black_62", &[], &spawner),
            [(TEETH.to_owned(), 100)]
        );
    }

    #[test]
    fn a_gather_task_with_a_container_chance_drops_its_item_from_containers() {
        // Retail row `1126_0101_02_Investigate_Ruins` (Stone Cold Secrets): `TaskGatherItems`,
        // `ChestDropProbability` 100; retail counted it 10 ms after a loot container's gather.
        const FRAGMENT: &str = "1126_AncientKeyFragment1";
        let rows = vec![TaskRow {
            item_name: Some(FRAGMENT.to_owned()),
            chest_drop_probability: Some(100),
            enforce_location: true,
            ..row("Ruins", "TaskGatherItems")
        }];
        let tree = Arc::new(TaskBook::new(rows).tree("Ruins").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, 0);
        assert_eq!(run.chest_drops(), [(FRAGMENT.to_owned(), 100)]);
        run.event(
            Event::ItemGained {
                item: FRAGMENT,
                quantity: 1,
            },
            0,
        );
        assert!(run.is_done("Ruins"));
        assert!(run.chest_drops().is_empty(), "done: no more drops");
    }

    #[test]
    fn an_item_that_a_sibling_drops_from_containers_comes_from_containers() {
        // Client rows of `16_Side_29_BathSalts`: the kill row drops its sand from the ghosts
        // only; its hidden sibling drops the same sand from containers in the same place.
        const SAND: &str = "16_Side_29_EmbalmingSand";
        const COUNT: i64 = 5;
        const PLACE: &str = "phantomtree_30310";
        let rows = vec![
            container("Root", "SimpleTaskContainer", &["Kill", "Loot"]),
            TaskRow {
                target_qty: Some(COUNT),
                item_drop_vc: Some("Ghost_Charred_16BS03b_Minion".to_owned()),
                item_drop_probability: Some(100),
                poi_tag: Some(PLACE.to_owned()),
                enforce_location: true,
                ..with_item("Kill", "TaskHaveAndReturnItems", SAND)
            },
            TaskRow {
                target_qty: Some(COUNT),
                chest_drop_probability: Some(20),
                poi_tag: Some(PLACE.to_owned()),
                enforce_location: true,
                ..with_item("Loot", "TaskHaveAndReturnItems", SAND)
            },
        ];
        let tree = Arc::new(TaskBook::new(rows).tree("Root").expect("tree"));
        let (run, _) = ObjectiveRun::start(tree, 0);
        assert!(run.drops_from_containers(&SAND.to_lowercase()));
        assert!(!run.drops_from_containers("16_Side_29_BathSalts_2a_collectsalts_kill"));
    }

    #[test]
    fn a_quests_have_and_return_task_counts_held_items_drops_from_its_list_and_takes_them_back() {
        // Retail rows: `02A_Side02_01_01_01_02_Task_KillToken1` (Lost, in its village, 5 bone
        // dust) and the cactus sizes of `16_Side_25_01_01_Have_7_CactusFlower`, as one list.
        const VILLAGE: &str = "abandoned_village_40210";
        const DUST: &str = "02A_Side02_BoneDust";
        let rows = vec![TaskRow {
            item_name: Some(DUST.to_owned()),
            target_qty: Some(5),
            item_drop_vc: Some("Lost,Cactus_Tree_Tiny".to_owned()),
            item_drop_probability: Some(100),
            poi_tag: Some(VILLAGE.to_owned()),
            enforce_location: true,
            ..row("Dust", "TaskHaveAndReturnItems")
        }];
        let tree = Arc::new(TaskBook::new(rows).tree("Dust").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(Arc::clone(&tree), 0);
        let lost = categories_of("Lost_Brute,Lost");
        fn at<'a>(places: &'a [&'a str]) -> Facts<'a> {
            Facts {
                held: &[],
                places: Some(places),
                achieved: None,
                level: None,
                territories: None,
                of_family: None,
                house_score: None,
            }
        }
        run.sync(&at(&[]), 0);
        assert!(
            run.kill_drops("Lost_Brute", &lost, &[]).is_empty(),
            "outside its place"
        );
        run.sync(&at(&[VILLAGE]), 0);
        assert_eq!(
            run.kill_drops("Lost_Brute", &lost, &[]),
            [(DUST.to_owned(), 100)]
        );
        assert!(
            run.quest_drops("Lost_Brute", &lost, &[]).is_empty(),
            "a have-and-return item is not skinned"
        );
        assert_eq!(
            run.gather_drops("cactus_tree_tiny"),
            [(DUST.to_owned(), 100)],
            "every source of the list"
        );
        run.sync_held(&[(DUST, 4, false)], 0);
        assert!(!run.is_done("Dust"), "4 of 5");
        run.sync_held(&[(DUST, 5, false)], 0);
        assert!(run.is_done("Dust"));
        assert_eq!(tree.returned_items(), [(DUST.to_owned(), 5)]);
    }

    /// A small tree in the shape of the tutorial's start: an unlock, a video start, a timer then
    /// an unlock, a video end, two kills of a category, a weapon pick in a partial container of
    /// simple containers, an area, and a cycle that is left out.
    fn rows() -> Vec<TaskRow> {
        vec![
            container(
                "Root",
                "ConsecutiveTaskContainer",
                &[
                    "Unlock", "Start", "Wait", "End", "Kills", "Pick", "Area", "Root",
                ],
            ),
            with_item("Unlock", "TaskUnlockAchievement", "Intro_Unlock"),
            with_item("Start", "TaskCinematicStart", "FTUE_Intro2"),
            container("Wait", "ConsecutiveTaskContainer", &["Timer", "Unlock2"]),
            TaskRow {
                duration: Some(TIMER_S),
                ..row("Timer", "TaskTimer")
            },
            with_item("Unlock2", "TaskUnlockAchievement", "Crew_Unlock"),
            with_item("End", "TaskCinematicComplete", "FTUE_Intro2"),
            TaskRow {
                kill_enemy_type: Some("Legion_Legionnaire".to_owned()),
                target_qty: Some(2),
                ..row("Kills", "TaskKillContribution")
            },
            container("Pick", "PartialTaskContainer", &["Soldier", "Destroyer"]),
            container("Soldier", "SimpleTaskContainer", &["Sword", "Hatchet"]),
            with_item("Sword", "TaskEquipItem", "SoldierArchetype_1hLongsword"),
            with_item("Hatchet", "TaskEquipItem", "SoldierArchetype_1hHatchet"),
            container("Destroyer", "SimpleTaskContainer", &["Axe", "Hammer"]),
            with_item("Axe", "TaskEquipItem", "DestroyerArchetype_2hGreataxe"),
            with_item("Hammer", "TaskEquipItem", "DestroyerArchetype_2hWarhammer"),
            TaskRow {
                override_location: Some("755.87 342.49 20.90".to_owned()),
                ..row("Area", "TaskTriggerArea")
            },
        ]
    }

    fn achievements(effects: &[Effect]) -> Vec<&str> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Achievement(name) => Some(name.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_cycle_is_left_out_of_the_tree() {
        let tree = ObjectiveTree::build(&rows(), "root").expect("tree");
        assert_eq!(tree.len(), rows().len());
        assert!(ObjectiveTree::build(&rows(), "Nothing").is_none());
    }

    #[test]
    fn the_tracker_lists_tasks_with_progress_numbered_children_first() {
        let tree = Arc::new(ObjectiveTree::build(&rows(), "Root").expect("tree"));
        // Children first: Unlock 0, Start 1, Timer 2, Unlock2 3, Wait 4, End 5, Kills 6,
        // Sword 7, Hatchet 8, Soldier 9, Axe 10, Hammer 11, Destroyer 12, Pick 13, Area 14,
        // Root 15.
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        let entry = |index, task: &str, progress, done: bool| TaskProgress {
            index,
            task: lowercase_crc32(task),
            progress,
            status: if done {
                TaskStatus::Done
            } else {
                TaskStatus::Running
            },
        };
        assert_eq!(
            run.progress(),
            [entry(0, "Unlock", 1, true), entry(15, "Root", 1, false)],
            "the done unlock and its container, as the retail first card"
        );
        let categories = categories_of("Legion_Legionnaire");
        run.event(Event::CinematicStarted(lowercase_crc32("FTUE_Intro2")), NOW);
        run.tick(NOW + TIMER_MS);
        run.event(Event::CinematicEnded(lowercase_crc32("FTUE_Intro2")), NOW);
        run.event(
            Event::Killed {
                vitals_id: "Legion_Legionnaire_FTUE",
                categories: &categories,
                spawn_categories: &[],
            },
            NOW,
        );
        let progress = run.progress();
        assert!(
            progress.contains(&entry(6, "Kills", 1, false)),
            "{progress:?}"
        );
        assert!(progress.contains(&entry(4, "Wait", 2, true)));
        assert!(progress.contains(&entry(15, "Root", 4, false)));
    }

    #[test]
    fn a_task_type_is_read_in_any_case() {
        // Retail sheets: `TASKUNLOCKACHIEVEMENT` and `TasklockAchievement`.
        assert_eq!(
            kind_of(
                &with_item("Up", "TASKUNLOCKACHIEVEMENT", "Pushed"),
                &HashSet::new()
            ),
            TaskKind::UnlockAchievement("Pushed".to_owned())
        );
        assert_eq!(
            kind_of(
                &with_item("Down", "TasklockAchievement", "Pushed"),
                &HashSet::new()
            ),
            TaskKind::LockAchievement("Pushed".to_owned())
        );
    }

    #[test]
    fn a_lock_clears_an_achievement_and_a_wait_ends_when_one_is_set() {
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Lock", "Wait"]),
            with_item(
                "Lock",
                "TaskLockAchievement",
                "SwapActive_01_CaveCorruption",
            ),
            with_item("Wait", "TaskAchievement", "Watched_IGC_Aelstrom_MB"),
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, effects) = ObjectiveRun::start(tree, NOW);
        assert!(effects.contains(&Effect::LockAchievement(
            "SwapActive_01_CaveCorruption".to_owned()
        )));
        assert!(
            run.event(Event::AchievementSet("Other"), NOW).is_empty(),
            "another achievement"
        );
        run.event(Event::AchievementSet("watched_igc_aelstrom_mb"), NOW);
        assert!(run.finished());
    }

    #[test]
    fn a_task_type_the_server_does_not_run_holds_its_quest() {
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Emote"]),
            row("Emote", "TaskPerformEmote"),
        ];
        assert_eq!(
            kind_of(&rows[1], &HashSet::new()),
            TaskKind::NotRun("TaskPerformEmote".to_owned())
        );
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        run.event(Event::Died, NOW);
        assert!(!run.finished(), "no fake success: the quest waits");
    }

    /// Content bundle 25810808: `Quest_28004_Task_4` is a `TASKGATHERANDRETURNITEMS` row with no
    /// item; retail ended that quest.
    #[test]
    fn a_gather_step_that_names_no_item_is_done_at_once() {
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Nothing", "Wood"]),
            TaskRow {
                target_qty: Some(0),
                ..row("Nothing", "TASKGATHERANDRETURNITEMS")
            },
            TaskRow {
                item_name: Some("WoodT1".to_owned()),
                target_qty: Some(2),
                ..row("Wood", "TaskGatherItems")
            },
        ];
        assert_eq!(kind_of(&rows[1], &HashSet::new()), TaskKind::Empty);
        assert!(matches!(
            kind_of(&rows[2], &HashSet::new()),
            TaskKind::GatherItems { .. }
        ));
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (run, _) = ObjectiveRun::start(tree, NOW);
        assert!(run.is_done("Nothing"));
        assert!(!run.is_done("Wood"));
    }

    /// Content bundle 25810808: `FM_task_PVP_control_point_C` of mission
    /// `FM_02_PVP_Control_Point_Covenant_quest` (`TerritoryIDOverride` 2) sits beside the reset
    /// task `M_task_die_reset`.
    #[test]
    fn a_control_point_step_counts_a_take_in_its_territory_only() {
        const TERRITORY: u32 = 2;
        const OTHER_TERRITORY: u32 = 4;
        let point = |id: &str, territory: Option<u32>| TaskRow {
            territory_id: territory,
            target_qty: Some(1),
            ..row(id, "TaskControlPoint")
        };
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Here", "Anywhere"]),
            point("Here", Some(TERRITORY)),
            point("Anywhere", None),
        ];
        assert_eq!(
            kind_of(&rows[1], &HashSet::new()),
            TaskKind::ControlPoint {
                territory: Some(TERRITORY),
                count: 1,
            }
        );
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        let taken = |territory| Event::ControlPointTaken { territory };
        run.event(Event::Died, NOW);
        run.event(taken(OTHER_TERRITORY), NOW);
        assert!(!run.is_done("Here"), "a point of another territory");
        run.event(taken(TERRITORY), NOW);
        assert!(run.is_done("Here"));
        assert!(!run.finished(), "the second step waits for its own take");
        run.event(taken(OTHER_TERRITORY), NOW);
        assert!(
            run.finished(),
            "a step without a territory counts any point"
        );
    }

    /// `99F_MSQ_ER_MeetWiseman_Puzzle` (`TaskSlayerScript`, `ItemName` `PuzzleMSQGong`) waits
    /// while its puzzle runs and ends when the sim solves that puzzle, not another one.
    #[test]
    fn a_slayer_script_task_ends_when_its_puzzle_is_solved() {
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Puzzle"]),
            with_item("Puzzle", "TaskSlayerScript", "PuzzleMSQGong"),
        ];
        assert_eq!(
            kind_of(&rows[1], &HashSet::new()),
            TaskKind::SlayerScript("PuzzleMSQGong".to_owned())
        );
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        assert!(run.runs_puzzle("puzzlemsqgong"));
        run.event(Event::PuzzleSolved("PuzzleMSQAttackMentally"), NOW);
        assert!(!run.finished(), "another puzzle");
        run.event(Event::PuzzleSolved("PuzzleMSQGong"), NOW);
        assert!(run.finished());
        assert!(!run.runs_puzzle("PuzzleMSQGong"));
    }

    /// The tree of an artifact objective (build 25810808 `Objective_Artifact_Set1_MediumFeet`,
    /// made-up ids): equip, then two perk kills; the craft achievement beside them.
    fn artifact_rows() -> Vec<TaskRow> {
        const PERK_KILLS: i64 = 2;
        vec![
            container("Root", "SimpleTaskContainer", &["EquipSteps", "Craft"]),
            container(
                "EquipSteps",
                "ConsecutiveTaskContainer",
                &["Equip", "Perks"],
            ),
            TaskRow {
                stay_active: true,
                ..with_item("Equip", "TaskEquipItem", ARTIFACT)
            },
            container("Perks", "SimpleTaskContainer", &["Wolves", "Ogres"]),
            TaskRow {
                kill_enemy_type: Some("IceWolf".to_owned()),
                target_qty: Some(PERK_KILLS),
                ..row("Wolves", "TaskKillContribution")
            },
            TaskRow {
                kill_enemy_type: Some("Ogre".to_owned()),
                game_mode_id: Some("DungeonTest00".to_owned()),
                ..row("Ogres", "TaskKillContribution")
            },
            TaskRow {
                stay_active: true,
                ..with_item("Craft", "TaskAchievement", "FC_Artifact_Test")
            },
        ]
    }

    const ARTIFACT: &str = "Artifact_Test_MediumFeet";

    fn kill(vitals_id: &str) -> Event<'_> {
        Event::Killed {
            vitals_id,
            categories: &[],
            spawn_categories: &[],
        }
    }

    fn status_of(run: &ObjectiveRun, id: &str) -> Option<(u32, TaskStatus)> {
        let task = lowercase_crc32(id);
        run.progress()
            .into_iter()
            .find(|entry| entry.task == task)
            .map(|entry| (entry.progress, entry.status))
    }

    #[test]
    fn an_artifact_s_perk_steps_count_while_it_is_worn_and_pause_while_it_is_not() {
        let tree = Arc::new(ObjectiveTree::build(&artifact_rows(), "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        let worn = [(ARTIFACT, 1, true)];
        let in_bag = [(ARTIFACT, 1, false)];
        run.event(kill("IceWolf"), NOW);
        assert_eq!(
            status_of(&run, "Wolves"),
            None,
            "no kill counts before the equip"
        );
        run.sync_held(&worn, NOW);
        assert_eq!(status_of(&run, "Equip"), Some((1, TaskStatus::DoneActive)));
        run.event(kill("IceWolf"), NOW);
        assert_eq!(status_of(&run, "Wolves"), Some((1, TaskStatus::Running)));
        // Retail `equipping_gear-items`, 36.165 s: the unequip puts the equip step back.
        run.sync_held(&in_bag, NOW);
        assert_eq!(status_of(&run, "Equip"), Some((0, TaskStatus::Running)));
        assert_eq!(
            status_of(&run, "EquipSteps"),
            Some((0, TaskStatus::Running))
        );
        assert_eq!(status_of(&run, "Wolves"), Some((1, TaskStatus::Stopped)));
        run.event(kill("IceWolf"), NOW);
        assert_eq!(status_of(&run, "Wolves"), Some((1, TaskStatus::Stopped)));
        run.sync_held(&worn, NOW);
        run.event(kill("IceWolf"), NOW);
        assert_eq!(status_of(&run, "Wolves"), Some((2, TaskStatus::Done)));
        assert!(!run.finished());
    }

    #[test]
    fn a_kill_task_with_a_game_mode_counts_only_in_its_instance_and_a_done_step_stays_done() {
        let tree = Arc::new(ObjectiveTree::build(&artifact_rows(), "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        let worn = [(ARTIFACT, 1, true)];
        run.sync_held(&worn, NOW);
        run.event(kill("Ogre"), NOW);
        assert_eq!(status_of(&run, "Ogres"), None, "an open-world kill");
        run.event(Event::GameModeEntered("DungeonTest00"), NOW);
        run.event(kill("Ogre"), NOW);
        run.event(kill("IceWolf"), NOW);
        run.event(kill("IceWolf"), NOW);
        // Retail `Loadouts`, 0.371 s: the worn artifact's done steps run on (state 3).
        assert_eq!(status_of(&run, "Perks"), Some((2, TaskStatus::Done)));
        assert_eq!(
            status_of(&run, "EquipSteps"),
            Some((2, TaskStatus::DoneActive))
        );
        // Retail `artifact_perk_unlock`, 0.603 s: an unworn artifact keeps its done perks and
        // its consecutive container counts them (progress 1, state 1).
        run.sync_held(&[(ARTIFACT, 1, false)], NOW);
        assert_eq!(status_of(&run, "Perks"), Some((2, TaskStatus::Done)));
        assert_eq!(
            status_of(&run, "EquipSteps"),
            Some((1, TaskStatus::Running))
        );
        let saved = run.export(NOW);
        let resumed = ObjectiveRun::resume(
            Arc::new(ObjectiveTree::build(&artifact_rows(), "Root").expect("tree")),
            &saved,
            NOW,
        )
        .expect("fits");
        assert_eq!(resumed.progress(), run.progress());
    }

    #[test]
    fn a_quest_started_inside_an_instance_counts_the_kills_of_its_game_mode() {
        const MODE: &str = "DungeonTest00";
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Enter", "Finish"]),
            TaskRow {
                game_mode_id: Some(MODE.to_owned()),
                ..row("Enter", "TaskGameMode")
            },
            TaskRow {
                kill_enemy_type: Some("Ogre".to_owned()),
                game_mode_id: Some(MODE.to_owned()),
                ..row("Finish", "TaskKillContribution")
            },
        ];
        let kill_rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Finish"]),
            rows[2].clone(),
        ];
        let (mut outside, _) = ObjectiveRun::start(
            Arc::new(ObjectiveTree::build(&kill_rows, "Root").expect("tree")),
            NOW,
        );
        outside.event(kill("Ogre"), NOW);
        assert!(!outside.finished(), "a kill outside the instance");
        let (mut inside, _) = ObjectiveRun::start(
            Arc::new(ObjectiveTree::build(&kill_rows, "Root").expect("tree")),
            NOW,
        );
        inside.in_game_mode(MODE);
        inside.event(kill("Ogre"), NOW);
        assert!(inside.finished(), "a kill in the instance it started in");
        let (mut entry, _) = ObjectiveRun::start(
            Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree")),
            NOW,
        );
        entry.in_game_mode(MODE);
        entry.event(kill("Ogre"), NOW);
        assert!(
            !entry.finished(),
            "being in the instance is no entry: the kill step waits for it"
        );
        entry.event(Event::GameModeEntered(MODE), NOW);
        entry.event(kill("Ogre"), NOW);
        assert!(entry.finished());
    }

    /// `FM_02_PVP_Spy_Syndicate_first_ordie`: the dead drop and `M_task_die_reset`.
    #[test]
    fn a_step_beside_a_die_task_ends_without_a_death_and_starts_again_at_one() {
        const ITEM: &str = "FM_PVP_Syndicate_item_1";
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["First_ordie", "Last"]),
            container("First_ordie", "SimpleTaskContainer", &["First", "Die"]),
            TaskRow {
                item_name: Some(ITEM.to_owned()),
                target_qty: Some(2),
                ..row("First", "TaskGatherItems")
            },
            row("Die", "TaskDie"),
            row("Last", "TaskDie"),
        ];
        let gained = Event::ItemGained {
            item: ITEM,
            quantity: 1,
        };
        let waiting = |run: &ObjectiveRun| -> Vec<(String, u32)> {
            run.waiting_steps()
                .into_iter()
                .map(|(task, _, progress)| (task.to_owned(), progress))
                .collect()
        };
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        assert_eq!(
            waiting(&run),
            [("First".to_owned(), 0)],
            "the reset branch is no step"
        );
        run.event(gained, NOW);
        assert_eq!(waiting(&run), [("First".to_owned(), 1)]);
        // A death: the step starts again, its progress lost.
        run.event(Event::Died, NOW);
        assert_eq!(waiting(&run), [("First".to_owned(), 0)]);
        run.event(gained, NOW);
        run.event(gained, NOW);
        // The step ended with no death; a die task alone in its container is a task to do.
        assert_eq!(waiting(&run), [("Last".to_owned(), 0)]);
        run.event(Event::Died, NOW);
        assert!(run.finished());
    }

    /// `99E_MSQ_10_d_04_04_02_02a_container_monologueFallthru`: a monologue's game event and a
    /// timer of 35 s. The timer ends the step; a long timer beside a step is a time limit.
    #[test]
    fn a_step_beside_a_short_timer_in_a_partial_container_is_no_step_of_the_player() {
        const MONOLOGUE_S: f64 = 35.0;
        const TIME_LIMIT_S: f64 = 600.0;
        let rows = |timer_s: f64| {
            vec![
                container("Root", "PartialTaskContainer", &["Monologue", "Timer"]),
                TaskRow {
                    kill_enemy_type: Some("IsabellaIntro_Complete".to_owned()),
                    ..row("Monologue", "TaskGameEvent")
                },
                TaskRow {
                    duration: Some(timer_s),
                    ..row("Timer", "TaskTimer")
                },
            ]
        };
        let waiting = |timer_s: f64| -> Vec<String> {
            let tree = Arc::new(ObjectiveTree::build(&rows(timer_s), "Root").expect("tree"));
            let (run, _) = ObjectiveRun::start(tree, NOW);
            run.waiting_steps()
                .into_iter()
                .map(|(task, _, _)| task.to_owned())
                .collect()
        };
        assert_eq!(waiting(MONOLOGUE_S), ["Timer"]);
        assert_eq!(waiting(TIME_LIMIT_S), ["Monologue", "Timer"]);
    }

    #[test]
    fn a_die_task_counts_the_player_s_deaths() {
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Die"]),
            TaskRow {
                target_qty: Some(2),
                ..row("Die", "TaskDie")
            },
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        run.event(Event::Died, NOW);
        assert!(!run.finished(), "one of two deaths");
        run.event(Event::Died, NOW);
        assert!(run.finished());
    }

    #[test]
    fn a_conversation_topic_task_ends_when_its_topic_is_finished() {
        const TOPIC: &str = "12A_MSQ_17_LochnirsNotes_TalkLochnir";
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &[TOPIC]),
            row(TOPIC, "TaskConversationTopic"),
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        run.event(Event::TopicFinished(lowercase_crc32("another_topic")), NOW);
        assert!(!run.finished(), "another topic");
        run.event(Event::TopicFinished(lowercase_crc32(TOPIC)), NOW);
        assert!(run.finished());
    }

    #[test]
    fn a_conversation_topic_task_with_a_screen_tag_ends_at_the_tags_topic() {
        // Retail data: `12_demonstorm_02_TalkTo_Grace`, `UIScreenTag` `01_Grace_Goodbye_MB`; the
        // live client finished topic `0308314e`, the CRC-32 of the tag.
        const TASK: &str = "12_demonstorm_02_TalkTo_Grace";
        const TAG: &str = "01_Grace_Goodbye_MB";
        const CLIENT_TOPIC: u32 = 0x0308_314e;
        assert_eq!(lowercase_crc32(TAG), CLIENT_TOPIC);
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &[TASK]),
            TaskRow {
                ui_screen_tag: Some(TAG.to_owned()),
                ..row(TASK, "TaskConversationTopic")
            },
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        run.event(Event::TopicFinished(lowercase_crc32(TASK)), NOW);
        assert!(!run.finished(), "the task id is not the topic");
        run.event(Event::TopicFinished(CLIENT_TOPIC), NOW);
        assert!(run.finished());
    }

    #[test]
    fn the_tree_runs_on_events_in_order() {
        let tree = Arc::new(ObjectiveTree::build(&rows(), "Root").expect("tree"));
        let (mut run, effects) = ObjectiveRun::start(tree, NOW);
        assert_eq!(achievements(&effects), ["Intro_Unlock"]);
        // The video end waits for its start and the timer.
        let intro = lowercase_crc32("FTUE_Intro2");
        assert!(run.event(Event::CinematicEnded(intro), NOW).is_empty());
        run.event(Event::CinematicStarted(intro), NOW);
        assert!(achievements(&run.tick(NOW + TIMER_MS - 1)).is_empty());
        assert_eq!(achievements(&run.tick(NOW + TIMER_MS)), ["Crew_Unlock"]);
        run.event(Event::CinematicEnded(intro), NOW);
        assert!(run.is_done("end"));
        let categories = categories_of("Legion_Legionnaire_FTUE,Hostile,Corrupted");
        let kill = Event::Killed {
            vitals_id: "Legion_Legionnaire_FTUE",
            categories: &categories,
            spawn_categories: &[],
        };
        run.event(kill, NOW);
        assert!(!run.is_done("Kills"));
        run.event(kill, NOW);
        assert!(run.is_done("Kills"));
        // One weapon of one archetype does not finish the pick; both do.
        run.event(Event::Equipped("DestroyerArchetype_2hGreataxe"), NOW);
        assert!(!run.is_done("Pick"));
        let effects = run.event(Event::Equipped("DestroyerArchetype_2hWarhammer"), NOW);
        assert!(effects.contains(&Effect::Done("Pick".to_owned())));
        // The other archetype's weapons no longer count.
        assert!(
            run.event(Event::Equipped("SoldierArchetype_1hHatchet"), NOW)
                .is_empty()
        );
        let far = Position {
            x: AREA.x + TRIGGER_RADIUS_M + 1.0,
            ..AREA
        };
        assert!(run.event(Event::Moved(far), NOW).is_empty());
        run.event(Event::Moved(AREA), NOW);
        assert!(run.finished());
    }

    #[test]
    fn a_run_goes_on_after_a_handoff_with_its_timer_and_kills() {
        const LATER: u64 = NOW + 50_000;
        let tree = Arc::new(ObjectiveTree::build(&rows(), "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(Arc::clone(&tree), NOW);
        let intro = lowercase_crc32("FTUE_Intro2");
        run.event(Event::CinematicStarted(intro), NOW);
        let carried = run.export(NOW + 1);
        let mut resumed = ObjectiveRun::resume(Arc::clone(&tree), &carried, LATER).expect("fits");
        assert_eq!(resumed.progress(), run.progress());
        // The timer keeps what was left of it on the new clock.
        let left = TIMER_MS - 1;
        assert!(achievements(&resumed.tick(LATER + left - 1)).is_empty());
        assert_eq!(achievements(&resumed.tick(LATER + left)), ["Crew_Unlock"]);
        let other = Arc::new(ObjectiveTree::build(&rows(), "Pick").expect("tree"));
        assert!(
            ObjectiveRun::resume(other, &carried, LATER).is_none(),
            "another tree"
        );
        let mut broken = carried;
        broken.listed.push(u32::MAX);
        assert!(
            ObjectiveRun::resume(tree, &broken, LATER).is_none(),
            "a task out of the tree"
        );
    }

    /// Retail `09A_M15_Container_Trial_Check`: the branch that ends in a `TaskTimer` with
    /// `FailOnCondition` fails, so only the other branch ends the partial container.
    #[test]
    fn a_fail_timer_never_ends_its_partial_container() {
        let rows = vec![
            container("Root", "PartialTaskContainer", &["Fail_Check", "Fight"]),
            container("Fail_Check", "ConsecutiveTaskContainer", &["Fail"]),
            TaskRow {
                duration: Some(TIMER_S),
                fail_on_condition: Some("1".to_owned()),
                ..row("Fail", "TaskTimer")
            },
            container("Fight", "ConsecutiveTaskContainer", &["Wait"]),
            TaskRow {
                duration: Some(TIMER_S * 2.0),
                ..row("Wait", "TaskTimer")
            },
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        run.tick(NOW + TIMER_MS);
        assert!(run.is_active("Fail"), "it never ends");
        assert!(!run.finished());
        run.tick(NOW + 2 * TIMER_MS);
        assert!(run.is_done("Fight"));
        assert!(run.finished(), "the other branch ends the container");
        // `01_SoleSurvivor_TaskTimer`: `FailOnCondition` 0 is a plain timer.
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Wait"]),
            TaskRow {
                duration: Some(TIMER_S),
                fail_on_condition: Some("0".to_owned()),
                ..row("Wait", "TaskTimer")
            },
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        run.tick(NOW + TIMER_MS);
        assert!(run.finished(), "a plain timer ends");
    }

    /// The beach bag taken while the weapon pick waits behind an earlier step: its weapons held
    /// complete the pick's group once the pick starts.
    #[test]
    fn a_weapon_held_before_its_take_group_starts_completes_the_group() {
        let rows = vec![
            container(
                "Root",
                "ConsecutiveTaskContainer",
                &["Wait", "EquipWeapon_partial"],
            ),
            TaskRow {
                duration: Some(TIMER_S),
                ..row("Wait", "TaskTimer")
            },
            container(
                "EquipWeapon_partial",
                "PartialTaskContainer",
                &["Weapon1_container"],
            ),
            container(
                "Weapon1_container",
                "SimpleTaskContainer",
                &["TakeGreatAxe"],
            ),
            with_condition("TakeGreatAxe", "TaskHaveAndReturnItems", "2hGreatAxeDropT2"),
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        const BAG: &[&str] = &["DestroyerArchetype_2hGreataxe"];
        run.event(Event::ContainerLooted { items: BAG }, NOW);
        run.tick(NOW + TIMER_MS);
        assert!(
            run.is_active("Weapon1_container"),
            "looted before it started"
        );
        run.sync_held(
            &[("DestroyerArchetype_2hGreataxe", 1, false)],
            NOW + TIMER_MS,
        );
        assert!(run.is_done("Weapon1_container"));
        assert!(run.finished());
    }

    #[test]
    fn items_held_before_their_task_starts_count() {
        let rows = vec![
            container(
                "Root",
                "ConsecutiveTaskContainer",
                &["Wait", "Potions", "Equip"],
            ),
            TaskRow {
                duration: Some(TIMER_S),
                ..row("Wait", "TaskTimer")
            },
            with_item("Potions", "TaskHaveAndReturnItems", "PotionHealthT1"),
            with_item("Equip", "TaskEquipItem", "PotionHealthT1"),
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        // The potions came while the timer ran: the event found no waiting task.
        run.event(
            Event::ItemGained {
                item: "PotionHealthT1",
                quantity: 1,
            },
            NOW,
        );
        run.tick(NOW + TIMER_MS);
        assert!(run.is_active("Potions"));
        run.sync_held(&[("PotionHealthT1", 1, false)], NOW + TIMER_MS);
        assert!(run.is_done("Potions"), "held in the bag");
        assert!(run.is_active("Equip"), "not worn yet");
        run.sync_held(&[("PotionHealthT1", 1, false)], NOW + TIMER_MS);
        assert!(run.is_active("Equip"));
        run.sync_held(&[("PotionHealthT1", 1, true)], NOW + TIMER_MS);
        assert!(run.is_done("Equip"), "worn in its quick slot");
    }

    #[test]
    fn a_removal_asks_for_its_target_quantity() {
        const FEATHERS: u32 = 3;
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Feathers", "Lute"]),
            TaskRow {
                target_qty: Some(i64::from(FEATHERS)),
                ..with_item("Feathers", "TaskRemoveItem", "95a_s02_PeacockFeather_item")
            },
            with_item("Lute", "TaskRemoveItem", "95a_s02_LuteofPhoebos_item"),
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (run, effects) = ObjectiveRun::start(tree, NOW);
        assert!(run.finished());
        assert!(effects.contains(&Effect::RemoveItem(
            "95a_s02_PeacockFeather_item".to_owned(),
            FEATHERS
        )));
        // A row without a `TargetQty` removes one.
        assert!(effects.contains(&Effect::RemoveItem(
            "95a_s02_LuteofPhoebos_item".to_owned(),
            1
        )));
    }

    /// Retail (newchar-retail-2026-09-18 and newchar-linux-2026-09-12, objectives state 3857):
    /// the bag take (2939) completed `EquipWeapon_partial` and the `MSQ_Tutorial_Inventory` unlock
    /// 66 and 56 ms after it; the archetype's equip tasks stayed active until its weapons were
    /// worn.
    #[test]
    fn the_bag_take_ends_the_weapon_pick_and_the_equips_wait_for_the_weapons() {
        let rows = vec![
            container(
                "LootingRuin",
                "ConsecutiveTaskContainer",
                &["EquipWeapon_partial", "Equip_Tutorials"],
            ),
            container(
                "EquipWeapon_partial",
                "PartialTaskContainer",
                &["Weapon1_container", "Weapon2_container"],
            ),
            container(
                "Weapon1_container",
                "SimpleTaskContainer",
                &["TakeLongsword", "TakeGreatAxe"],
            ),
            with_condition(
                "TakeLongsword",
                "TaskHaveAndReturnItems",
                "1hLongswordDropT2",
            ),
            with_condition("TakeGreatAxe", "TaskHaveAndReturnItems", "2hGreatAxeDropT2"),
            container(
                "Weapon2_container",
                "SimpleTaskContainer",
                &["TakeFireStaff", "TakeVoidGauntlet", "TakeGreatSword"],
            ),
            with_condition(
                "TakeFireStaff",
                "TaskHaveAndReturnItems",
                "2hStaffFireDropT2",
            ),
            with_condition(
                "TakeVoidGauntlet",
                "TaskHaveAndReturnItems",
                "1hGauntletVoidDropT2",
            ),
            with_condition(
                "TakeGreatSword",
                "TaskHaveAndReturnItems",
                "2hGreatSwordDropT2",
            ),
            container(
                "Equip_Tutorials",
                "ConsecutiveTaskContainer",
                &["Inventory", "EquipWeapon_partial_redux", "UnlockDoor"],
            ),
            with_item(
                "Inventory",
                "TaskUnlockAchievement",
                "MSQ_Tutorial_Inventory",
            ),
            container(
                "EquipWeapon_partial_redux",
                "PartialTaskContainer",
                &["WeaponSwordsman_container"],
            ),
            container(
                "WeaponSwordsman_container",
                "SimpleTaskContainer",
                &["EquipGreatSword", "EquipBlunderbuss"],
            ),
            with_item(
                "EquipGreatSword",
                "TaskEquipItem",
                "SwordsmanArchetype_2hGreatsword",
            ),
            with_item(
                "EquipBlunderbuss",
                "TaskEquipItem",
                "SwordsmanArchetype_2hBlunderbuss",
            ),
            with_item(
                "UnlockDoor",
                "TaskUnlockAchievement",
                "FTUE_AncientRuins_Door",
            ),
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "LootingRuin").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        // The swordsman bag (backstory `Archetype_Swordsman`): the greatsword is the only take
        // that matches a weapon group. Retail completes that whole group.
        const BAG: &[&str] = &[
            "SwordsmanArchetypeHead",
            "SwordsmanArchetype_2hGreatsword",
            "SwordsmanArchetype_2hBlunderbuss",
        ];
        let effects = run.event(Event::ContainerLooted { items: BAG }, NOW);
        assert!(run.is_done("Weapon2_container"));
        assert!(run.is_done("TakeFireStaff"));
        assert!(run.is_done("TakeVoidGauntlet"));
        assert!(run.is_done("TakeGreatSword"));
        assert!(!run.is_done("Weapon1_container"));
        assert!(!run.is_done("TakeLongsword"));
        assert!(run.is_done("EquipWeapon_partial"));
        assert_eq!(achievements(&effects), ["MSQ_Tutorial_Inventory"]);
        // The weapons came into the bag: not worn.
        let in_bag = [
            ("SwordsmanArchetype_2hGreatsword", 1, false),
            ("SwordsmanArchetype_2hBlunderbuss", 1, false),
        ];
        assert!(achievements(&run.sync_held(&in_bag, NOW)).is_empty());
        assert!(run.is_active("EquipGreatSword"));
        run.event(Event::Equipped("SwordsmanArchetype_2hGreatsword"), NOW);
        assert!(run.is_active("EquipBlunderbuss"));
        let effects = run.event(Event::Equipped("SwordsmanArchetype_2hBlunderbuss"), NOW);
        assert_eq!(achievements(&effects), ["FTUE_AncientRuins_Door"]);
        assert!(run.finished());
    }

    #[test]
    fn a_tagged_area_fires_in_its_level_volume() {
        // Retail own places before and at the entry into each volume (newchar 2026-09-12:
        // 196744 and 196760 ms; 184192 and 184210 ms).
        let place = |x, y, z| Position { x, y, z };
        let cases = [
            (
                "FTUE_First_Fight_Trigger",
                "692.4614 381.3468 26.4687",
                place(696.92, 379.35, 26.22),
                place(696.69, 379.49, 26.42),
            ),
            (
                "FTUE_EnterRuins_00_Trigger",
                "717.6479 371.0387 23.0589",
                place(715.87, 372.99, 23.12),
                place(715.78, 373.07, 23.12),
            ),
        ];
        for (tag, location, before, inside) in cases {
            let rows = vec![
                container("Root", "ConsecutiveTaskContainer", &["Area"]),
                TaskRow {
                    override_location: Some(location.to_owned()),
                    target_tag: Some(tag.to_owned()),
                    ..row("Area", "TaskTriggerArea")
                },
            ];
            let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
            let (mut run, _) = ObjectiveRun::start(tree, NOW);
            run.event(Event::Moved(before), NOW);
            assert!(!run.is_done("Area"), "{tag}: not in it yet");
            run.event(Event::Moved(inside), NOW);
            assert!(run.is_done("Area"), "{tag}: in it");
        }
    }

    #[test]
    fn an_open_world_area_without_a_location_waits_at_its_retail_place() {
        // `12_demonstorm2_03_05_container3`: the area of `TriggerVol_12_Whisper6` has no
        // `OverrideLocation`, and its whisper follows it. Retail `12-9_demonstorm2`: the player
        // was at the campsite turn-in 3,093 m north and at the watchtower for the whisper.
        const WHISPER: &str = "01_Whisper_Beach_06_event";
        let place = |x, y, z| Position { x, y, z };
        let cases = [
            (
                "TriggerVol_12_Whisper6",
                place(7306.5674, 3093.327, 44.940018),
                place(7299.863, 2952.437, 70.25296),
            ),
            (
                "12A_LeaveLochnir",
                place(7381.4175, 3732.41, 112.64821),
                place(7422.975, 3624.002, 104.22217),
            ),
            // `1126_0102_ReturnToast2`: retail `1126_0102_atoast` came down the bar's stairs
            // 49.9 s in, 8.8 m from the turn-in place.
            (
                "TriggerVol_1126_Bar",
                place(13171.67, 7001.86, 149.73),
                place(13165.56, 6908.2, 150.07),
            ),
        ];
        for (tag, away, at) in cases {
            let rows = vec![
                container("Root", "ConsecutiveTaskContainer", &["Area", "Whisper"]),
                TaskRow {
                    target_tag: Some(tag.to_owned()),
                    trigger_area_type: Some("Enter".to_owned()),
                    ..row("Area", "TaskTriggerArea")
                },
                TaskRow {
                    kill_enemy_type: Some(WHISPER.to_owned()),
                    ..row("Whisper", "TaskTriggerGameEvent")
                },
            ];
            let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
            let (mut run, _) = ObjectiveRun::start(tree, NOW);
            assert!(run.event(Event::Moved(away), NOW).is_empty(), "{tag}: away");
            assert!(!run.is_done("Area"), "{tag}: not there yet");
            let effects = run.event(Event::Moved(at), NOW);
            assert!(run.is_done("Area"), "{tag}: at its retail place");
            assert!(
                effects.contains(&Effect::GameEvent(WHISPER.to_owned())),
                "{tag}: the whisper after it fires"
            );
        }
    }

    #[test]
    fn an_area_without_a_location_is_done_in_its_point_of_interest() {
        // Live 2026-10-01: the player came back to the campsite of Aelstrom and Urda (POI
        // `watchtower`, territory 30117) by a path away from the retail place of
        // `TriggerVol_12_Whisper6`, and the quest waited there for ever.
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Area"]),
            TaskRow {
                target_tag: Some("TriggerVol_12_Whisper6".to_owned()),
                poi_tag: Some("watchtower".to_owned()),
                trigger_area_type: Some("Enter".to_owned()),
                ..row("Area", "TaskTriggerArea")
            },
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        let facts = |places| Facts {
            held: &[],
            places: Some(places),
            achieved: None,
            level: None,
            territories: None,
            of_family: None,
            house_score: None,
        };
        run.sync(&facts(&["drowned_cavern_30122"]), NOW);
        assert!(!run.is_done("Area"), "elsewhere");
        run.sync(&facts(&["watchtower"]), NOW);
        assert!(run.is_done("Area"), "in its point of interest");
    }

    #[test]
    fn an_area_with_a_location_waits_for_its_place_not_its_point_of_interest() {
        // `12_demonstorm2_03_01_TaskTriggerArea_whisper`: a location and the POI of the cave.
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Area"]),
            TaskRow {
                target_tag: Some("TriggerVol_12_CaveWhisper".to_owned()),
                override_location: Some("7290.2793 2900.3755 51.2266".to_owned()),
                poi_tag: Some("drowned_cavern_30122".to_owned()),
                ..row("Area", "TaskTriggerArea")
            },
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        run.sync(
            &Facts {
                held: &[],
                places: Some(&["drowned_cavern_30122"]),
                achieved: None,
                level: None,
                territories: None,
                of_family: None,
                house_score: None,
            },
            NOW,
        );
        assert!(!run.is_done("Area"), "its location decides");
    }

    #[test]
    fn a_box_volume_turns_with_its_capital_and_a_sphere_is_round() {
        // `FTUE_TF_Trigger`: 30 x 3 x 18 m, turned 210 degrees.
        let tf = TRIGGER_VOLUMES
            .iter()
            .find(|volume| volume.tag == "FTUE_TF_Trigger")
            .expect("volume");
        let yaw = QUATERNION_HALF_ANGLES * tf.turn[0].atan2(tf.turn[1]);
        let at = |along: f32, across: f32, up: f32| Position {
            x: tf.at.x + along * yaw.cos() - across * yaw.sin(),
            y: tf.at.y + along * yaw.sin() + across * yaw.cos(),
            z: tf.at.z + up,
        };
        assert!(tf.contains(at(14.9, 1.4, 8.9)), "inside a corner");
        assert!(!tf.contains(at(15.1, 0.0, 0.0)), "past its length");
        assert!(!tf.contains(at(1.6, 1.6, 0.0)), "past its width");
        assert!(!tf.contains(at(0.0, 0.0, 9.1)), "above it");
        assert!(
            tf.contains(at(1.4, 14.9, 0.0)),
            "the quarter-turned box of a turned one"
        );
        // Retail: the task completed at the foot of the slope (three runs within 0.1 m; the own
        // place reported 0.8 m short of the box, 0.1 s on along the path), not earlier where a
        // player stood still 2 s, nor 0.5 s before.
        let place = |x: f32, y: f32, z: f32| Position { x, y, z };
        assert!(tf.contains(place(471.4, 245.9, 26.9)));
        assert!(!tf.contains(place(466.8, 251.0, 28.7)), "the standstill");
        assert!(!tf.contains(place(469.9, 249.3, 27.4)), "0.5 s before");
        let vista = TRIGGER_VOLUMES
            .iter()
            .find(|volume| volume.tag == "FTUE_Vista_Trigger")
            .expect("volume");
        let ahead = |dx: f32, dy: f32| Position {
            x: vista.at.x + dx,
            y: vista.at.y + dy,
            ..vista.at
        };
        assert!(vista.contains(ahead(1.4, 9.9)));
        assert!(
            !vista.contains(ahead(9.9, 1.4)),
            "a box of no evidence is only as read"
        );
        let fight = TRIGGER_VOLUMES
            .iter()
            .find(|volume| volume.tag == "FTUE_First_Fight_Trigger")
            .expect("volume");
        let up = |metres: f32| Position {
            z: fight.at.z + metres,
            ..fight.at
        };
        assert!(fight.contains(up(6.9)));
        assert!(!fight.contains(up(7.1)), "a sphere, not a circle");
        // A tag the level has no volume for waits around its location.
        let around = TriggerArea::of(Some("TriggerVol_12_Spawn_A"), Some(AREA));
        assert_eq!(around, Some(TriggerArea::Around(AREA)));
        assert_eq!(TriggerArea::of(Some("TriggerVol_12_Spawn_A"), None), None);
    }

    #[test]
    fn the_crown_chamber_steps_end_inside_as_on_retail() {
        use nw_sim_core::character::{PLAYER_CAPSULE_LINE_M, PLAYER_RADIUS_M};
        use nw_world::collision::{Geometry, IDENTITY_AFFINE, QuestVolume};
        // The two volumes as the level's quest volume file holds them (build 25810808).
        let volume = |tag: &str, at: [f32; 3], shape: Geometry| {
            let mut place = IDENTITY_AFFINE;
            for (axis, value) in at.iter().enumerate() {
                place[axis][3] = *value;
            }
            QuestVolume {
                tag: tag.to_owned(),
                shape,
                place,
            }
        };
        let hall = volume(
            "12A_EnterSanctum",
            [7915.416, 2749.801, 92.514],
            Geometry::Box {
                half_extents: [4.0, 5.0, 2.5],
            },
        );
        let scene = volume(
            "12A_GawainScene_Trigger",
            [7896.346, 2750.77, 93.0],
            Geometry::Sphere { radius: 7.0 },
        );
        let holds = |volume: &QuestVolume, x: f32, y: f32, z: f32| {
            volume.holds_body([x, y, z], PLAYER_RADIUS_M, PLAYER_CAPSULE_LINE_M)
        };
        // The task's `OverrideLocation` is at the door, outside; the tag's volume decides.
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Door"]),
            TaskRow {
                target_tag: Some("12A_EnterSanctum".to_owned()),
                override_location: Some("7928.856 2750.029 92.555".to_owned()),
                ..row("Door", "TaskTriggerArea")
            },
        ];
        let book = TaskBook::new(rows).with_volume_tags(HashSet::from([hall.tag.to_lowercase()]));
        let tree = Arc::new(book.tree("Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        let door = Position {
            x: 7928.856,
            y: 2750.029,
            z: 92.555,
        };
        assert!(run.event(Event::Moved(door), NOW).is_empty());
        assert!(!run.is_done("Door"), "at its location, outside the volume");
        let facts = |places| Facts {
            held: &[],
            places: Some(places),
            achieved: None,
            level: None,
            territories: None,
            of_family: None,
            house_score: None,
        };
        run.sync(&facts(&[]), NOW);
        assert!(!run.is_done("Door"), "in no volume");
        run.sync(&facts(&["12A_EnterSanctum"]), NOW);
        assert!(run.is_done("Door"), "in the volume of its tag");
        assert!(!holds(&hall, door.x, door.y, door.z));
        // Retail: the player stood here and the task did not end.
        assert!(!holds(&hall, 7928.93, 2749.46, 92.56), "outside");
        assert!(!holds(&hall, 7924.44, 2749.46, 92.56), "landing");
        assert!(!holds(&hall, 7923.71, 2749.56, 92.57), "landing");
        assert!(!holds(&hall, 7920.48, 2749.02, 92.57), "run 2, before");
        // Retail: the player's place when the ended task's state came.
        assert!(holds(&hall, 7918.54, 2749.54, 92.56), "run 1");
        assert!(holds(&hall, 7918.68, 2748.05, 92.57), "run 2");
        // Outside the south and the north side door (live 2026-11-29: both steps ended there
        // with the 18 m circle).
        let (south, north) = ([7898.5, 2735.9, 92.5], [7898.5, 2764.1, 92.5]);
        for side in [south, north] {
            assert!(!holds(&hall, side[0], side[1], side[2]));
            assert!(!holds(&scene, side[0], side[1], side[2]));
        }
        assert!(holds(&scene, 7895.755, 2749.737, 92.513), "its location");
        assert!(!holds(&scene, 7904.05, 2749.56, 92.56), "run 1, before");
        assert!(holds(&scene, 7902.40, 2749.64, 92.56), "run 1");
        assert!(!holds(&scene, 7905.40, 2749.44, 92.57), "run 2, before");
        assert!(holds(&scene, 7901.39, 2749.49, 92.57), "run 2");
        assert!(holds(&scene, 7900.76, 2749.72, 92.56), "scene end");
    }

    /// The retail events of the live tutorial run (live-tutorial note, step table), in order.
    fn retail_tutorial_events() -> Vec<RetailStep> {
        use RetailStep::{Cinematic, Cutscene, Equip, Gain, Kill, Loot, Move, Start, Wait};
        let at = |x, y, z| Move(Position { x, y, z });
        vec![
            Start("ftue_intro2"),
            Wait(2_000),
            Cinematic("ftue_intro2"),
            Cutscene("FTUE_01_SoleSurvivor_ConfrontingCrewmember_IGC"),
            Kill("Corrupted_Sailor_1H_Club_FTUE"),
            Kill("Corrupted_Sailor_1H_Club_FTUE"),
            Kill("Corrupted_Sailor_1H_Club_FTUE"),
            Wait(2_000),
            Cinematic("ftue_intro3"),
            Cutscene("FTUE_01_SoleSurvivor_WaterIntro_IGC"),
            at(755.87, 342.49, 20.9),
            // The centres of the trigger volumes that the task's `OverrideLocation` (its map
            // marker) misses, where a walking player crosses them: `FTUE_TR_Trigger`, a 3 m wide
            // box, lies 1.8 m from the marker (725.16, 360.02).
            at(725.41, 358.08, 20.0),
            Loot(&[
                "DestroyerArchetype_2hGreataxe",
                "DestroyerArchetype_2hWarhammer",
            ]),
            Equip("DestroyerArchetype_2hWarhammer"),
            Equip("DestroyerArchetype_2hGreataxe"),
            at(717.65, 371.04, 23.06),
            at(714.25, 379.70, 24.05),
            at(692.46, 381.35, 26.47),
            Kill("Legion_Legionnaire_FTUE"),
            at(661.06, 394.73, 26.07),
            at(663.24, 407.64, 26.47),
            Gain("PotionHealthT1"),
            Equip("PotionHealthT1"),
            at(637.04, 420.13, 23.50),
            at(629.98, 423.27, 22.13),
            Kill("Legion_Legionnaire_FTUE"),
            at(599.54, 401.25, 21.76),
            at(591.2, 392.56, 22.36),
            at(591.2, 392.56, 22.36),
            Kill("Corruption_Entity_Crawler_FTUE"),
            Kill("Corruption_Entity_Crawler_FTUE"),
            Kill("Corruption_Entity_Crawler_FTUE"),
            Kill("Corruption_Entity"),
            at(569.30, 373.32, 26.30),
            at(564.84, 371.00, 26.86),
            at(542.47, 367.10, 31.98),
            at(522.70, 368.83, 40.20),
            at(516.0, 371.0, 43.0),
            Wait(15_000),
            at(487.82, 350.29, 36.58),
            at(484.18, 321.15, 32.52),
            at(479.59, 294.95, 36.52),
            at(465.93, 269.1, 36.56),
            at(477.72, 232.44, 22.36),
            Cutscene("FTUE_01_SoleSurvivor2_TheFountain_IGC"),
            Cutscene("FTUE_01_SoleSurvivor2_OpeningTheBox_IGC"),
            at(489.23, 220.87, 22.0),
            Cinematic("ftue_rez"),
        ]
    }

    /// One retail event of [`retail_tutorial_events`].
    enum RetailStep {
        Start(&'static str),
        Cinematic(&'static str),
        Cutscene(&'static str),
        Kill(&'static str),
        Move(Position),
        Loot(&'static [&'static str]),
        Gain(&'static str),
        Equip(&'static str),
        Wait(u64),
    }

    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_task_rows_the_server_does_not_run_are_the_known_ones() {
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let mut unsupported: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for row in task_rows(&bundle.tables) {
            if let TaskKind::NotRun(_) = kind_of(&row, &HashSet::new()) {
                unsupported
                    .entry(row.kind.to_lowercase())
                    .or_default()
                    .push(row.task_id.clone());
            }
        }
        let counts: Vec<(String, usize, Vec<String>)> = unsupported
            .into_iter()
            .map(|(kind, rows)| {
                let count = rows.len();
                (kind, count, rows.into_iter().take(3).collect())
            })
            .collect();
        let kinds: Vec<&str> = counts.iter().map(|(kind, _, _)| kind.as_str()).collect();
        assert_eq!(kinds, ["patroltask", "taskperformemote"], "{counts:#?}");
    }

    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_open_world_quest_starts_as_retail() {
        /// The open-world start: the client spawns inside the start trigger.
        const SPAWN: Position = Position {
            x: 7280.49,
            y: 3141.49,
            z: 40.12,
        };
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let tree = Arc::new(
            ObjectiveTree::build(
                &task_rows(&bundle.tables),
                crate::player_content::OPEN_WORLD_QUEST_ROOT,
            )
            .expect("open-world quest"),
        );
        let (mut run, mut effects) = ObjectiveRun::start(tree, NOW);
        effects.extend(run.event(Event::Moved(SPAWN), NOW));
        // Retail's first open-world state (xp-potion-exit note, section 3.3): the slice swaps and
        // the grace unlocks done, the start trigger and its unlock done.
        for wanted in [
            Effect::Achievement("SwapActive_0425_HerbalistPath_mb".to_owned()),
            Effect::LockAchievement("SwapActive_01_CaveCorruption".to_owned()),
            Effect::Achievement("SwapActive_01_UrdaMB_01".to_owned()),
            Effect::Achievement("SwapActive_01_GraceCombatLoop_mb".to_owned()),
            Effect::Achievement("SwapActive_01_GraceCombatLoop_VO_MB".to_owned()),
            Effect::Achievement("Start_IGC_Aelstrom_MB".to_owned()),
        ] {
            assert!(effects.contains(&wanted), "{wanted:?} in {effects:?}");
        }
        assert!(!run.finished());
    }

    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_tutorial_quest_runs_to_its_end_on_the_retail_events() {
        /// The achievement deltas of the live run, in order (live-tutorial note, section 1).
        const RETAIL_ACHIEVEMENTS: [&str; 27] = [
            "FTUE_Intro2_Cinematic_Unlock",
            "FTUE_PCCM_Cinematic_Unlock",
            "FTUE_Intro2_Cinematic_Watched",
            "FTUE_PCCM_Cinematic_Watched",
            "FTUE_Intro3_Cinematic_Unlock",
            "FTUE_S1_Cinematic_Unlock",
            "FTUE_Intro3_Cinematic_Watched",
            "FTUE_S1_Cinematic_Watched",
            "MSQ_Tutorial_Swimming",
            "MSQ_Tutorial_SwimDash",
            "MSQ_Tutorial_Loot",
            "MSQ_Tutorial_Inventory",
            "FTUE_AncientRuins_Door",
            "Tutorial_TargetLock1",
            "Tutorial_TargetLock2",
            "MSQ_Tutorial_Climb",
            "Tutorial_TargetLockSwitch1",
            "MSQ_Tutorial_WeaponMastery",
            "FTUE_Vista_Cinematic_Unlock",
            "FTUE_Vista_Cinematic_Watched",
            "Tutorial_Zoom",
            "FTUE_TF_Cinematic_Unlock",
            "FTUE_TF_Cinematic_Watched",
            "FTUE_OTB_Cinematic_Watched",
            "FTUE_Rez_Cinematic_Unlock",
            "FTUE_Rez_Cinematic_Watched",
            "SoleSurvivor02_Check",
        ];
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let tree = Arc::new(
            ObjectiveTree::build(
                &task_rows(&bundle.tables),
                crate::player_content::TUTORIAL_QUEST_ROOT,
            )
            .expect("tutorial quest"),
        );
        let kill_types = KillTypes::from_tables(&bundle.tables);
        let (mut run, mut effects) = ObjectiveRun::start(tree, NOW);
        let mut now = NOW;
        for step in retail_tutorial_events() {
            let more = match step {
                RetailStep::Start(video) => {
                    run.event(Event::CinematicStarted(lowercase_crc32(video)), now)
                }
                RetailStep::Cinematic(video) => {
                    run.event(Event::CinematicEnded(lowercase_crc32(video)), now)
                }
                RetailStep::Cutscene(cutscene) => {
                    run.event(Event::CutsceneEnded(lowercase_crc32(cutscene)), now)
                }
                RetailStep::Kill(vitals) => {
                    let (vitals_id, categories) =
                        kill_types.of(lowercase_crc32(vitals)).expect("kill type");
                    run.event(
                        Event::Killed {
                            vitals_id,
                            categories,
                            spawn_categories: &[],
                        },
                        now,
                    )
                }
                RetailStep::Move(position) => run.event(Event::Moved(position), now),
                RetailStep::Loot(items) => run.event(Event::ContainerLooted { items }, now),
                RetailStep::Gain(item) => run.event(Event::ItemGained { item, quantity: 1 }, now),
                RetailStep::Equip(item) => run.event(Event::Equipped(item), now),
                RetailStep::Wait(ms) => {
                    now += ms;
                    run.tick(now)
                }
            };
            effects.extend(more);
        }
        assert!(run.finished(), "the quest ends after the last video");
        // The wire numbers of the retail tracker (objectives-state note, section 4).
        let progress = run.progress();
        let index_of = |task: &str| {
            progress
                .iter()
                .find(|entry| entry.task == lowercase_crc32(task))
                .map(|entry| entry.index)
        };
        assert_eq!(index_of("01_SoleSurvivor2_FTUE_Intro2_Unlock"), Some(0));
        assert_eq!(
            index_of("01_SoleSurvivor2_Container_BK2_FTUE_Intro2"),
            Some(7)
        );
        assert_eq!(index_of("01_SoleSurvivor2_Container_Boat"), Some(24));
        assert_eq!(index_of("01_SoleSurvivor2_Container"), Some(133));
        let mut set = achievements(&effects);
        // The tree sets `FTUE_OTB_Cinematic_Watched` twice; the second changes nothing.
        set.dedup();
        assert_eq!(set, RETAIL_ACHIEVEMENTS);
        assert!(effects.contains(&Effect::RemoveItem("1hSwordT2_FTUE".to_owned(), 1)));
    }

    #[test]
    fn an_owned_run_logs_each_task_change_once_and_an_uncounted_event() {
        const PLAYER: u64 = 9;
        const QUEST: &str = "Q";
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Boar", "Wolf"]),
            TaskRow {
                kill_enemy_type: Some("Boar".to_owned()),
                ..row("Boar", "TaskKillContribution")
            },
            TaskRow {
                kill_enemy_type: Some("Wolf".to_owned()),
                ..row("Wolf", "TaskKillContribution")
            },
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let lines = Arc::new(crate::log_lines::Lines::default());
        let kill = |vitals_id| Event::Killed {
            vitals_id,
            categories: &[],
            spawn_categories: &[],
        };
        tracing::subscriber::with_default(Arc::clone(&lines), || {
            let owner = RunOwner {
                player: PLAYER,
                quest: QUEST.to_owned(),
            };
            let (mut run, _) = ObjectiveRun::start_owned(tree, NOW, owner);
            run.event(kill("Wolf"), NOW);
            for _ in 0..3 {
                run.event(Event::Moved(AREA), NOW);
            }
            run.event(kill("Boar"), NOW);
            run.event(kill("Wolf"), NOW);
            assert!(run.finished());
        });
        let lines = lines.taken();
        let of = |task: &str, change: &str| {
            lines
                .iter()
                .filter(|line| {
                    line.contains(&format!("task={task}"))
                        && line.contains(&format!("change=\"{change}\""))
                })
                .count()
        };
        for task in ["Root", "Boar", "Wolf"] {
            assert_eq!(
                (of(task, TASK_ACTIVE), of(task, TASK_DONE)),
                (1, 1),
                "{task}: {lines:?}"
            );
        }
        let uncounted: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("quest event not counted"))
            .collect();
        assert_eq!(uncounted.len(), 1, "the early wolf, no move: {lines:?}");
        assert!(uncounted[0].contains("task=Boar") && uncounted[0].contains("player=9"));
    }

    #[test]
    #[ignore = "needs the build 25810808 content bundle and world file in NW_CONTENT_DIR"]
    fn the_real_mysterious_tablet_quest_runs_to_its_end_on_the_retail_events() {
        // `12A_MSQ_08_DestroyRune` ("A Most Mysterious Tablet"), retail `12a_msq_08_destroyrune`:
        // the cannon's game event at 93.83 s, the named berserker's kill at 130.36 s, the
        // tablet broken by a weapon hit at 133.92 s and its rune shards in the bag, the task
        // tree done at 133.96 s.
        use crate::player_content::QuestObjects;
        const LEVEL: &str = "newworld_vitaeeterna";
        const ROOT: &str = "12A_MSQ_08_DestroyRune_Container";
        const CANNON_EVENT: &str = "IO_Gimmick_BreakingWallsCannon_interact";
        const BOSS: &str = "Undead_Berserker_Named_12MB10";
        const TABLET: &str = "MB_MSQ2_DestroyRune_Tablet";
        const SHARDS: &str = "12A_MSQ_08_RuneShards";
        const STEP_MS: u64 = 30_000;
        const SURE_PERCENT: u32 = 100;
        /// The tablet's tracker entry and its capital (retail 133.96 s).
        const TABLET_AT: Position = Position {
            x: 7827.997,
            y: 3577.553,
            z: 188.108,
        };
        const TABLET_REACH_M: f32 = 5.0;
        const TABLET_ID: u64 = 0x79cc_6e59_ed29_88c3;
        const TABLET_TAG: u32 = 0xb0be_7cc2;
        let layout = nw_content::layout::repo_layout();
        let bundle = nw_content::ContentBundle::load(&layout).expect("bundle");
        let rows = task_rows(&bundle.tables);
        let world = nw_world::WorldFile::load(&layout, LEVEL).expect("world file");

        let objects = QuestObjects::with_drops(
            &world.gatherables,
            &nw_content::gathering::Gatherables::from_tables(&bundle.tables),
            &nw_content::gathering::DetectionSpheres::from_tables(&bundle.tables),
            &counted_game_events(&rows),
            &quest_drop_sources(&rows),
            &HashMap::new(),
            &world.capitals,
        );
        let (_, tablet) = objects
            .nearest(TABLET_AT, TABLET_REACH_M, |_, object| {
                object.gatherable == TABLET
            })
            .expect("the tablet is a quest object");
        assert!(tablet.drops, "a weapon hit breaks it for its drops");
        assert_eq!(tablet.id, Some(TABLET_ID));
        let tag = crate::player_content::level_interact_tags(&bundle.tables, &world)
            .of_interaction(TABLET_ID, Some(lowercase_crc32(TABLET)))
            .first()
            .map(|tag| lowercase_crc32(tag));
        assert_eq!(tag, Some(TABLET_TAG), "its tracker entry's tag");
        let book = TaskBook::new(rows);
        let tree = Arc::new(book.tree(ROOT).expect("the tablet quest"));
        let kill_types = KillTypes::from_tables(&bundle.tables);
        let (mut run, mut effects) = ObjectiveRun::start(tree, NOW);
        effects.extend(run.event(Event::GameEvent(CANNON_EVENT), NOW));
        let (vitals_id, categories) = kill_types.of(lowercase_crc32(BOSS)).expect("kill type");
        effects.extend(run.event(
            Event::Killed {
                vitals_id,
                categories,
                spawn_categories: &[],
            },
            NOW + STEP_MS,
        ));
        assert_eq!(
            run.gather_drops(TABLET),
            [(SHARDS.to_owned(), SURE_PERCENT)],
            "the broken tablet drops the shards"
        );
        effects.extend(run.event(
            Event::ItemGained {
                item: SHARDS,
                quantity: 1,
            },
            NOW + 2 * STEP_MS,
        ));
        assert!(run.finished(), "{:?}", run.waiting_steps());
        assert!(effects.contains(&Effect::Done(
            "12A_MSQ_08_DestroyRune_DestroyRune".to_owned()
        )));
    }

    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_mount_quest_runs_to_its_end() {
        // `9401_BefriendHorse` ("My Kingdom for a Horse", Jochi Khan in Everfall): the cave
        // trigger, the torch, the mural and its whisper, the azoth oats, then the talk with the
        // horse (`javelindata_c94_objectivetasks`).
        const ROOT: &str = "9401_Befriend_Container";
        const STEP_MS: usize = 30_000;
        /// The `9401_Goto_Cave` trigger's place.
        const CAVE: Position = Position {
            x: 9103.09,
            y: 5147.67,
            z: 144.10,
        };
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let book = TaskBook::new(task_rows(&bundle.tables));
        let tree = Arc::new(book.tree(ROOT).expect("the mount quest"));
        let (mut run, mut effects) = ObjectiveRun::start(tree, NOW);
        let steps = [
            Event::Moved(CAVE),
            Event::GameEvent("94_BeastTorch_Interact"),
            Event::GameEvent("94_BeastMural_Interact"),
            Event::GameEvent("94_AzothOats_Interact"),
            Event::TopicFinished(lowercase_crc32("9401_HorseTalk")),
        ];
        for (event, now) in steps.into_iter().zip((NOW..).step_by(STEP_MS)) {
            effects.extend(run.tick(now));
            effects.extend(run.event(event, now));
        }
        assert!(run.finished(), "{:?}", run.progress());
        for wanted in [
            Effect::Achievement("Vector_Mounts_PushQuest".to_owned()),
            Effect::Achievement("9401_Befriend_Started".to_owned()),
            Effect::GameEvent("94_BeastMural_Whisper".to_owned()),
            Effect::Achievement("9401_HorseWalkAway".to_owned()),
            Effect::LockAchievement("9401_HorseWalkAway".to_owned()),
        ] {
            assert!(effects.contains(&wanted), "{wanted:?} in {effects:?}");
        }
        // Its success event gives the reward box and Riding 500; salvaging the box fires the
        // event whose achievement owns the horse.
        const SUCCESS_EVENT: &str = "9401_BefriendHorse_Success";
        const BOX: &str = "MountItem_MountReward_Box_1";
        const BOX_EVENT: &str = "Reward_MountReward_Box_1";
        const HORSE: &str = "Mount_Horse_1";
        const HORSE_GIFT: &str = "AwardAchievement_Mount_Horse_1";
        let rewards = nw_content::rewards::Rewards::from_tables(&bundle.tables);
        assert_eq!(
            rewards
                .rolled(SUCCESS_EVENT, &mut |_| 0)
                .and_then(|reward| reward.item),
            Some((BOX.to_owned(), 1))
        );
        let grants = nw_content::rewards::EventGrants::from_tables(&bundle.tables);
        assert_eq!(
            grants
                .get(SUCCESS_EVENT)
                .and_then(|grant| grant.progression.clone()),
            Some(("Riding".to_owned(), 500.0))
        );
        let salvage = nw_content::salvage::Salvage::from_tables(&bundle.tables);
        assert_eq!(
            salvage.of(BOX).and_then(|rule| rule.event.as_deref()),
            Some(BOX_EVENT)
        );
        assert_eq!(
            grants
                .get(BOX_EVENT)
                .and_then(|grant| grant.achievement.as_deref()),
            Some(HORSE_GIFT)
        );
        let mounts = nw_content::mounts::MountRules::from_tables(&bundle.tables);
        assert_eq!(
            mounts
                .mount(lowercase_crc32(HORSE))
                .and_then(|mount| mount.required_achievement.as_deref()),
            Some(HORSE_GIFT)
        );
    }

    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_wreck_quests_run_to_their_end_on_the_retail_steps() {
        /// The corrupted mariners of the second wreck (17 of the 21 spawns within 60 m of the
        /// crewmates' pin in the level's world file).
        const WRECK_MARINER: u32 = 2_756_893_354;
        /// Longer than every timer of the four trees (22.5 s).
        const STEP_MS: usize = 30_000;
        let at = |x, y| Event::Moved(Position { x, y, z: AREA.z });
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let book = TaskBook::new(task_rows(&bundle.tables));
        let kill_types = KillTypes::from_tables(&bundle.tables);
        let (mariner, categories) = kill_types.of(WRECK_MARINER).expect("the mariner");
        let mut fired = Vec::new();
        let mut set = Vec::new();
        let mut run_quest = |root: &str, steps: &[(&[&str], bool, Option<Event<'_>>)]| {
            let tree = Arc::new(book.tree(root).expect("tree"));
            let returned = tree.returned_items();
            let (mut run, mut effects) = ObjectiveRun::start(tree, NOW);
            // Each step comes after the timers that the step before started.
            for ((places, lore, event), now) in steps.iter().zip((NOW..).step_by(STEP_MS)) {
                let achieved = |id: &str| *lore && id == MANIFEST_LORE;
                effects.extend(run.tick(now));
                effects.extend(run.sync(
                    &Facts {
                        held: &[],
                        places: Some(places),
                        achieved: Some(&achieved),
                        level: None,
                        territories: None,
                        of_family: None,
                        house_score: None,
                    },
                    now,
                ));
                if let Some(event) = event {
                    effects.extend(run.event(*event, now));
                }
            }
            for effect in effects {
                match effect {
                    Effect::GameEvent(event) => fired.push(event),
                    Effect::Achievement(id) => set.push(id),
                    _ => {}
                }
            }
            assert!(run.finished(), "{root}: {:?}", run.progress());
            returned
        };
        let kill = Event::Killed {
            vitals_id: mariner,
            categories,
            spawn_categories: &[],
        };
        let watchtower: &[&str] = &["watchtower"];
        let wreck_2: &[&str] = &["drowned_shipwreck_2_30125"];
        let wreck_4: &[&str] = &["drowned_shipwreck_4_30130"];
        let cutscene = |name: &str| Event::CutsceneEnded(lowercase_crc32(name));
        let nodule = Event::GameEvent(NODULE_EVENT);
        let gained = |item| Event::ItemGained { item, quantity: 1 };

        // Crewmates No More: out of the camp's watchtower, to the second wreck, five kills.
        let mut crewmates = vec![(watchtower, false, None), (&[][..], false, None)];
        crewmates.extend([(wreck_2, false, Some(kill)); 5]);
        assert!(run_quest("12_crewmates_container", &crewmates).is_empty());
        // Amidst the Wreckage: the whisper, Grace's call, four nodules, her thanks.
        let survivors = [
            (&[][..], false, Some(at(7228.6, 3210.7))),
            (&[][..], false, Some(at(7119.9, 3265.1))),
            (
                &[][..],
                false,
                Some(cutscene("12_Survivors_MSQ_GraceIntroHelp_MB_IGC")),
            ),
            (&[][..], false, Some(nodule)),
            (&[][..], false, Some(nodule)),
            (&[][..], false, Some(nodule)),
            (&[][..], false, Some(nodule)),
            (
                &[][..],
                false,
                Some(cutscene("12_Survivors_MSQ_GraceOutroThanks_MB_IGC")),
            ),
            (&[][..], false, None),
            (&[][..], false, None),
        ];
        assert!(run_quest("12_survivors_container", &survivors).is_empty());
        // Lessons of a Pirate's Life: the manifest and three treasures, given back.
        let pillage = [
            (&[][..], true, Some(gained("0601_0104_Treasure_A"))),
            (&[][..], true, Some(gained("0601_0104_Treasure_B"))),
            (&[][..], true, Some(gained("0601_0104_Treasure_C"))),
        ];
        assert_eq!(
            run_quest("12_pillageship_container", &pillage).len(),
            3,
            "the treasures go back"
        );
        // Memories of Grace: the fourth wreck's flag and wheel, the whisper, the watchtower.
        let recover = [
            (wreck_4, false, Some(gained("01_MSQ_GracesFlag"))),
            (wreck_4, false, Some(gained("0601_0104_ShipWheel"))),
            (&[][..], false, None),
            (watchtower, false, None),
        ];
        assert_eq!(run_quest("12_recoveritems_container", &recover).len(), 2);
        assert_eq!(
            fired,
            [
                "01_IsabellasFirstWhisper_Isabella_01_event",
                "12A_MB_whisper_03_interact"
            ]
        );
        for wanted in [
            "Start_IGC_GraceCallsForHelpMB",
            "12_Survivors_MSQ_GraceOutroThanks_IGC_Unlock",
            "SwapActive_01_GraceMB_B",
            "SwapActive_01_GraceMB_C",
            "MSQ_Tutorial_Autorun",
        ] {
            assert!(set.iter().any(|id| id == wanted), "{wanted} in {set:?}");
        }
    }

    /// The retail task rows of `12_skinningknife` and `12_boarfeast` (build 25810808), as their
    /// trees use them.
    pub(crate) fn beach_rows() -> Vec<TaskRow> {
        let unlock =
            |id: &str, achievement: &str| with_item(id, "TaskUnlockAchievement", achievement);
        let have = |id: &str, item: &str| TaskRow {
            target_qty: Some(1),
            ..with_item(id, "TaskHaveItems", item)
        };
        vec![
            container(
                "12_skinningknife_container",
                "ConsecutiveTaskContainer",
                &[
                    "12_skinningknife_01_Walkaway_01_Aelstrom_p01_Off",
                    "12_skinningknife_02_TutorialUnlock",
                    "12_skinningknife_03_timerAndGather_container_partial",
                ],
            ),
            unlock(
                "12_skinningknife_01_Walkaway_01_Aelstrom_p01_Off",
                "SwapActive_01_AelstromMB_01",
            ),
            unlock(
                "12_skinningknife_02_TutorialUnlock",
                "tutorial_gathering_bushflint",
            ),
            container(
                "12_skinningknife_03_timerAndGather_container_partial",
                "PartialTaskContainer",
                &[
                    "12_skinningknife_03_HaveKnife_container",
                    "12_skinningknife_03_gatherThenCraft_container",
                    "12_skinningknife_03_SwapTimerNeverComplete_container",
                ],
            ),
            container(
                "12_skinningknife_03_HaveKnife_container",
                "ConsecutiveTaskContainer",
                &[
                    "12_skinningknife_03_HaveKnife",
                    "12_skinningknife_03_SliceSwap_01_Aelstrom_p03_On",
                ],
            ),
            have("12_skinningknife_03_HaveKnife", "1hSkinningKnifeT1"),
            unlock(
                "12_skinningknife_03_SliceSwap_01_Aelstrom_p03_On",
                "SwapActive_01_AelstromMB_03",
            ),
            container(
                "12_skinningknife_03_gatherThenCraft_container",
                "ConsecutiveTaskContainer",
                &[
                    "12_skinningknife_03_gather_container",
                    "12_skinningknife_03_TaskHaveItems_1_1hSkinningKnifeT1",
                ],
            ),
            container(
                "12_skinningknife_03_gather_container",
                "SimpleTaskContainer",
                &[
                    "12_skinningknife_03_TaskHaveItems_1_FlintT1",
                    "12_skinningknife_03_TaskHaveItems_1_WoodT1",
                ],
            ),
            have("12_skinningknife_03_TaskHaveItems_1_FlintT1", "FlintT1"),
            have("12_skinningknife_03_TaskHaveItems_1_WoodT1", "WoodT1"),
            have(
                "12_skinningknife_03_TaskHaveItems_1_1hSkinningKnifeT1",
                "1hSkinningKnifeT1",
            ),
            container(
                "12_skinningknife_03_SwapTimerNeverComplete_container",
                "ConsecutiveTaskContainer",
                &[
                    "12_skinningknife_03_swapDelay",
                    "12_skinningknife_03_NeverTrue_task",
                ],
            ),
            TaskRow {
                duration: Some(TIMER_S),
                ..row("12_skinningknife_03_swapDelay", "TaskTimer")
            },
            TaskRow {
                ui_screen_tag: Some("neverbetrue".to_owned()),
                ..row("12_skinningknife_03_NeverTrue_task", "TaskGameEvent")
            },
            container(
                "12_boarfeast_container",
                "ConsecutiveTaskContainer",
                &[
                    "12_boarfeast_01_kill_1_Boar",
                    "12_boarfeast_02_equip_skinning",
                    "12_boarfeast_03_TaskGatherItems_1_RedMeatT1",
                    "12_boarfeast_05_01_TaskGameEvent_1_Craft_CookingT1",
                    "12_boarfeast_05_02_TaskHaveItems_1_LightRation",
                ],
            ),
            TaskRow {
                kill_enemy_type: Some("Boar".to_owned()),
                target_qty: Some(1),
                ..row("12_boarfeast_01_kill_1_Boar", "TaskKillContribution")
            },
            with_item(
                "12_boarfeast_02_equip_skinning",
                "TaskEquipItem",
                "1hSkinningKnifeT1",
            ),
            TaskRow {
                target_qty: Some(1),
                item_drop_vc: Some("Boar".to_owned()),
                item_drop_probability: Some(100),
                ..with_item(
                    "12_boarfeast_03_TaskGatherItems_1_RedMeatT1",
                    "TaskGatherItems",
                    "PorkT1",
                )
            },
            TaskRow {
                crafting_recipe_id: Some("Procedural_HealthRecoveryT1".to_owned()),
                ..with_item(
                    "12_boarfeast_05_01_TaskGameEvent_1_Craft_CookingT1",
                    "TaskCraftRecipe",
                    "FoodHealthRecoveryT1",
                )
            },
            have(
                "12_boarfeast_05_02_TaskHaveItems_1_LightRation",
                "FoodHealthRecoveryT1",
            ),
        ]
    }

    #[test]
    fn the_knife_ends_the_skinning_knife_quest_and_the_timer_branch_stops() {
        let tree = Arc::new(
            ObjectiveTree::build(&beach_rows(), "12_skinningknife_container").expect("tree"),
        );
        let (mut run, effects) = ObjectiveRun::start(tree, NOW);
        assert_eq!(
            achievements(&effects),
            [
                "SwapActive_01_AelstromMB_01",
                "tutorial_gathering_bushflint"
            ]
        );
        // The slice-swap timer runs out; its never-true task keeps the branch open.
        run.tick(NOW + TIMER_MS);
        assert!(run.is_done("12_skinningknife_03_swapDelay"));
        assert!(!run.finished());
        run.sync_held(&[("FlintT1", 1, false)], NOW + TIMER_MS);
        assert!(run.is_done("12_skinningknife_03_TaskHaveItems_1_FlintT1"));
        assert!(!run.is_done("12_skinningknife_03_gather_container"));
        run.sync_held(
            &[("FlintT1", 1, false), ("WoodT1", 1, false)],
            NOW + TIMER_MS,
        );
        assert!(run.is_done("12_skinningknife_03_gather_container"));
        let effects = run.sync_held(&[("1hSkinningKnifeT1", 1, false)], NOW + TIMER_MS);
        assert!(run.finished(), "the knife ends it");
        assert!(effects.contains(&Effect::Achievement(
            "SwapActive_01_AelstromMB_03".to_owned()
        )));
        let stopped = run
            .progress()
            .into_iter()
            .find(|entry| {
                entry.task
                    == lowercase_crc32("12_skinningknife_03_SwapTimerNeverComplete_container")
            })
            .expect("listed");
        assert_eq!(stopped.status, TaskStatus::Stopped, "retail state 4");
        assert_eq!(stopped.progress, 1, "its timer done");
    }

    #[test]
    fn the_boar_feast_runs_on_a_kill_an_equip_a_skinning_and_a_craft() {
        let tree =
            Arc::new(ObjectiveTree::build(&beach_rows(), "12_boarfeast_container").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        let boar = categories_of("Boar,Hostile");
        assert!(
            run.quest_drops("Boar", &boar, &[]).is_empty(),
            "no drop before its task"
        );
        run.event(
            Event::Killed {
                vitals_id: "Boar",
                categories: &boar,
                spawn_categories: &[],
            },
            NOW,
        );
        run.event(Event::Equipped("1hSkinningKnifeT1"), NOW);
        assert_eq!(
            run.quest_drops("Boar", &boar, &[]),
            [("PorkT1".to_owned(), 100)]
        );
        assert!(
            run.quest_drops("Wolf", &[], &[]).is_empty(),
            "another enemy"
        );
        run.event(
            Event::ItemGained {
                item: "PorkT1",
                quantity: 2,
            },
            NOW,
        );
        assert!(run.is_done("12_boarfeast_03_TaskGatherItems_1_RedMeatT1"));
        run.event(Event::Crafted("procedural_healthrecoveryt1"), NOW);
        assert!(!run.finished(), "the ration must be in the bag");
        run.sync_held(&[("FoodHealthRecoveryT1", 1, false)], NOW);
        assert!(run.finished());
    }

    #[test]
    fn a_have_items_task_shows_how_many_the_player_holds() {
        let rows = vec![
            container("Root", "ConsecutiveTaskContainer", &["Stones"]),
            TaskRow {
                target_qty: Some(3),
                ..with_item("Stones", "TaskHaveItems", "FlintT1")
            },
        ];
        let tree = Arc::new(ObjectiveTree::build(&rows, "Root").expect("tree"));
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        run.sync_held(&[("FlintT1", 1, false), ("FlintT1", 1, true)], NOW);
        let stones = |run: &ObjectiveRun| {
            run.progress()
                .into_iter()
                .find(|entry| entry.task == lowercase_crc32("Stones"))
                .map(|entry| (entry.progress, entry.status))
        };
        assert_eq!(stones(&run), Some((2, TaskStatus::Running)));
        run.sync_held(&[("FlintT1", 3, false)], NOW);
        assert_eq!(stones(&run), Some((3, TaskStatus::Done)));
    }

    /// The places, objects and events of the wreck quests (build 25810808 rows of
    /// `12_crewmates` to `12_recoveritems`) in one tree: a go-to, a lore note, a fired whisper,
    /// two nodules, a treasure to bring back, a leave area and an exit.
    pub(crate) fn wreck_rows() -> Vec<TaskRow> {
        let poi = |id: &str, kind: &str| TaskRow {
            poi_tag: Some(WRECK_POI.to_owned()),
            ..row(id, kind)
        };
        vec![
            container(
                WRECK_ROOT,
                "ConsecutiveTaskContainer",
                &[
                    "GoToWreck",
                    "ShipsManifest",
                    "Whisper",
                    "Nodules",
                    "Treasure",
                    "LeaveTrigger",
                    "ExitWreck",
                ],
            ),
            poi("GoToWreck", "TaskGoToPOITag"),
            with_item("ShipsManifest", "TaskAchievement", MANIFEST_LORE),
            TaskRow {
                kill_enemy_type: Some(WHISPER_EVENT.to_owned()),
                ..row("Whisper", "TaskTriggerGameEvent")
            },
            TaskRow {
                kill_enemy_type: Some(NODULE_EVENT.to_owned()),
                target_qty: Some(2),
                ..row("Nodules", "TaskGameEvent")
            },
            TaskRow {
                target_qty: Some(1),
                item_drop_vc: Some(TREASURE_GATHERABLE.to_owned()),
                item_drop_probability: Some(100),
                ..with_item("Treasure", "TaskGatherAndReturnItems", TREASURE)
            },
            TaskRow {
                override_location: Some("755.87 342.49 20.90".to_owned()),
                trigger_area_type: Some("Leave".to_owned()),
                ..row("LeaveTrigger", "TaskTriggerArea")
            },
            poi("ExitWreck", "TaskExitPOITag"),
        ]
    }
    /// The root of [`wreck_rows`].
    pub(crate) const WRECK_ROOT: &str = "12_pillageship_container";
    /// The point of interest of [`wreck_rows`] (retail tag of territory 30129).
    pub(crate) const WRECK_POI: &str = "drowned_shipwreck_3_30129";
    /// The lore note of the ship's manifest.
    pub(crate) const MANIFEST_LORE: &str = "Lore_unlock_00_Aeternum_Title_31_01";
    /// The whisper event of Amidst the Wreckage.
    pub(crate) const WHISPER_EVENT: &str = "01_IsabellasFirstWhisper_Isabella_01_event";
    /// The game event of Grace's nodules.
    pub(crate) const NODULE_EVENT: &str = "MSQ_CorruptedNodule_1_interact";
    /// A treasure of Lessons of a Pirate's Life and its quest object.
    pub(crate) const TREASURE: &str = "0601_0104_Treasure_A";
    pub(crate) const TREASURE_GATHERABLE: &str = "MSQ_Treasure_A";

    #[test]
    fn the_wreck_steps_run_on_places_lore_events_and_gathers() {
        let tree = Arc::new(ObjectiveTree::build(&wreck_rows(), WRECK_ROOT).expect("tree"));
        assert_eq!(tree.returned_items(), [(TREASURE.to_owned(), 1)]);
        let (mut run, _) = ObjectiveRun::start(tree, NOW);
        let nothing: [(&str, u32, bool); 0] = [];
        let sync = |run: &mut ObjectiveRun, places: &[&str], lore: bool| {
            let achieved = |id: &str| lore && id == MANIFEST_LORE;
            run.sync(
                &Facts {
                    held: &nothing,
                    places: Some(places),
                    achieved: Some(&achieved),
                    level: None,
                    territories: None,
                    of_family: None,
                    house_score: None,
                },
                NOW,
            )
        };
        run.sync_held(&nothing, NOW);
        assert!(run.is_active("GoToWreck"), "unknown places judge nothing");
        sync(&mut run, &["watchtower"], false);
        assert!(run.is_active("GoToWreck"), "another point of interest");
        sync(&mut run, &[WRECK_POI], false);
        assert!(run.is_done("GoToWreck"));
        // The manifest read before the step counts once the step waits.
        let effects = sync(&mut run, &[WRECK_POI], true);
        assert!(run.is_done("ShipsManifest"));
        assert!(
            effects.contains(&Effect::GameEvent(WHISPER_EVENT.to_owned())),
            "the whisper fires and is done: {effects:?}"
        );
        assert!(run.is_done("Whisper"));
        assert!(run.counts_game_event(NODULE_EVENT));
        assert!(run.gather_drops(TREASURE_GATHERABLE).is_empty(), "not yet");
        run.event(Event::GameEvent(NODULE_EVENT), NOW);
        run.event(Event::GameEvent("other_interact"), NOW);
        assert!(run.is_active("Nodules"));
        run.event(Event::GameEvent("msq_corruptednodule_1_interact"), NOW);
        assert!(run.is_done("Nodules"), "two nodules");
        assert!(!run.counts_game_event(NODULE_EVENT));
        assert_eq!(
            run.gather_drops(TREASURE_GATHERABLE),
            [(TREASURE.to_owned(), 100)]
        );
        assert!(run.gather_drops("MSQ_Treasure_B").is_empty());
        run.event(
            Event::ItemGained {
                item: TREASURE,
                quantity: 1,
            },
            NOW,
        );
        assert!(run.is_done("Treasure"));
        run.event(Event::Moved(AREA), NOW);
        assert!(run.is_active("LeaveTrigger"), "in the volume");
        run.event(
            Event::Moved(Position {
                x: AREA.x + TRIGGER_RADIUS_M + 1.0,
                ..AREA
            }),
            NOW,
        );
        assert!(run.is_done("LeaveTrigger"), "out of it");
        sync(&mut run, &[WRECK_POI], true);
        assert!(!run.finished(), "still at the wreck");
        sync(&mut run, &[], true);
        assert!(run.finished(), "left the wreck");
    }

    #[test]
    fn a_place_or_event_task_without_its_cell_is_empty() {
        for kind in ["TaskGoToPOITag", "TaskExitPOITag", "TaskTriggerGameEvent"] {
            assert_eq!(
                kind_of(&row("Empty", kind), &HashSet::new()),
                TaskKind::Empty,
                "{kind}"
            );
        }
        assert_eq!(
            kind_of(&row("Pin", "TaskGameEvent"), &HashSet::new()),
            TaskKind::Never,
            "a map pin beside the real step of a partial container never ends"
        );
        assert_eq!(
            counted_game_events(&wreck_rows()),
            HashSet::from([NODULE_EVENT.to_lowercase()])
        );
    }

    #[test]
    fn a_location_is_three_numbers() {
        assert_eq!(location_of("755.87 342.49 20.90"), Some(AREA));
        assert_eq!(location_of("1 2"), None);
        assert_eq!(location_of("1 2 3 4"), None);
    }
}

#[cfg(all(test, feature = "local-data"))]
mod retail_volume_tests {
    use nw_content::ContentBundle;
    use nw_content::layout::repo_layout;
    use nw_sim_core::character::{PLAYER_CAPSULE_LINE_M, PLAYER_RADIUS_M};
    use nw_world::collision::{Geometry, QuestVolume};
    use nw_world::dungeon_scripts::OPEN_WORLD_LEVEL;
    use nw_world::quest_volumes::LevelQuestVolumes;

    use super::*;

    /// How near a volume of the file is to its place in the level data, m.
    const PLACE_TOLERANCE_M: f32 = 0.01;

    /// The one volume of `tag` in `file`.
    fn volume_of<'a>(file: &'a LevelQuestVolumes, tag: &str) -> &'a QuestVolume {
        let found: Vec<&QuestVolume> = file
            .volumes
            .iter()
            .filter(|volume| volume.tag == tag)
            .collect();
        let [volume] = found.as_slice() else {
            panic!("one volume of {tag}: {}", found.len());
        };
        volume
    }

    fn at(volume: &QuestVolume, expected: [f32; 3]) {
        let centre = volume.centre();
        for (found, expected) in centre.iter().zip(expected) {
            assert!((found - expected).abs() < PLACE_TOLERANCE_M, "{centre:?}");
        }
    }

    /// The two crown chamber volumes of Broken Oath come out of the level's quest volume file
    /// with the sizes of the level data, and hold the retail players where retail ended the
    /// steps (`12a_msq_20_collectcrown`, `Playthrough_Part_01`).
    #[test]
    fn the_crown_chamber_volumes_are_those_of_the_level_data() {
        let file = LevelQuestVolumes::load(&repo_layout(), OPEN_WORLD_LEVEL).expect("the file");
        let hall = volume_of(&file, "12A_EnterSanctum");
        assert_eq!(
            hall.shape,
            Geometry::Box {
                half_extents: [4.0, 5.0, 2.5]
            }
        );
        at(hall, [7915.416, 2749.801, 92.514]);
        let scene = volume_of(&file, "12A_GawainScene_Trigger");
        assert_eq!(scene.shape, Geometry::Sphere { radius: 7.0 });
        at(scene, [7896.346, 2750.77, 93.0]);
        let holds = |volume: &QuestVolume, x: f32, y: f32, z: f32| {
            volume.holds_body([x, y, z], PLAYER_RADIUS_M, PLAYER_CAPSULE_LINE_M)
        };
        assert!(!holds(hall, 7928.856, 2750.029, 92.555), "its location");
        assert!(!holds(hall, 7923.71, 2749.56, 92.57), "the door's landing");
        assert!(holds(hall, 7918.54, 2749.54, 92.56), "run 1");
        assert!(holds(hall, 7918.68, 2748.05, 92.57), "run 2");
        assert!(!holds(scene, 7904.05, 2749.56, 92.56), "run 1, before");
        assert!(holds(scene, 7902.40, 2749.64, 92.56), "run 1");
        assert!(holds(scene, 7901.39, 2749.49, 92.57), "run 2");
    }

    /// Every `TaskTriggerArea` of the real task rows whose tag has a volume in the open world's
    /// file waits in that volume, and the others keep their area.
    #[test]
    fn the_area_tasks_of_the_real_rows_wait_in_the_volumes_of_the_file() {
        let layout = repo_layout();
        let file = LevelQuestVolumes::load(&layout, OPEN_WORLD_LEVEL).expect("the file");
        let tags = file.tags();
        let rows = task_rows(&ContentBundle::load(&layout).expect("bundle").tables);
        let (mut in_volume, mut around) = (0, 0);
        for row in rows
            .iter()
            .filter(|row| row.kind.eq_ignore_ascii_case("TaskTriggerArea"))
        {
            let tagged = row
                .target_tag
                .as_ref()
                .is_some_and(|tag| tags.contains(&tag.to_lowercase()));
            match kind_of(row, &tags) {
                TaskKind::TriggerArea { area, place, .. } if tagged => {
                    assert_eq!(area, None, "{}", row.task_id);
                    assert_eq!(place.as_ref(), row.target_tag.as_ref(), "{}", row.task_id);
                    in_volume += 1;
                }
                TaskKind::TriggerArea {
                    area: Some(TriggerArea::Around(_)),
                    ..
                } => around += 1,
                _ => {}
            }
        }
        assert!(
            in_volume > around,
            "{in_volume} in a volume, {around} around"
        );
        let door = rows
            .iter()
            .find(|row| row.task_id == "12A_MSQ_20_CollectCrown_UnlockDoor")
            .expect("the door task");
        assert!(matches!(
            kind_of(door, &tags),
            TaskKind::TriggerArea { area: None, place: Some(tag), .. } if tag == "12A_EnterSanctum"
        ));
    }
}

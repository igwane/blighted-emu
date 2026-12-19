// SPDX-License-Identifier: AGPL-3.0-or-later
//! The gatherables (gather note, 2026-09-18): a gather request names its gatherable by the CRC-32
//! of its lowercase `GatherableID`, and the gatherable's `FinalLootTable` gives the items (see
//! [`crate::loot`]). A loot crate's items come from its variant instead ([`CrateLoot`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use nw_formats::objectstream::lowercase_crc32;
use serde::{Deserialize, Serialize};

use crate::Tables;

/// The tradeskill of a gatherable that is skinned.
const SKINNING: &str = "Skinning";
/// The `Restriction` of a gatherable that needs its tradeskill's tool (a corpse needs a skinning
/// knife; bushes say `ItemRequired` and retail gathered them by hand).
const TOOL_REQUIRED: &str = "ToolRequired";
/// The `GatheringType` of a gatherable taken by hand, not with a tool's action.
const BY_HAND: &str = "None";
/// The `Tradeskill` of a gatherable of no tradeskill.
const NO_TRADESKILL: &str = "None";
/// Milliseconds per second.
const MS_PER_SECOND: f64 = 1_000.0;
/// The gatherers a gatherable without a `NumRequiredToGather` above it needs.
pub const ONE_GATHERER: u32 = 1;
/// The tradeskills of the gatherables whose node entity holds its gatherable controller in bundle
/// slot 3 and its interact in slot 4: every card of the 110 kinds of these tradeskills in 2,265
/// retail ledgers (scan of 2026-11-10).
const PLANT_LAYOUT_TRADESKILLS: [&str; 3] = ["Harvesting", "Logging", "Mining"];
/// The gatherables of no such tradeskill whose every retail card had the same slots (the same
/// scan). Doors, locks, banners and cannons of no tradeskill had other slots, and some changed
/// them from one placement to the next (the Fire Cannon of `12A_MSQ_08_DestroyRune`: controller
/// slot 2, interact slot 6).
const PLANT_LAYOUT_OTHERS: [&str; 11] = [
    "0508_HeartDevice",
    "AzothWater",
    "CesspoolLarge",
    "CesspoolMedium",
    "CesspoolSmall",
    "GuanoLarge",
    "GuanoSmall",
    "HoneyLarge",
    "HoneyMedium",
    "NutSmall",
    "SingleStone",
];
/// The gatherables of the Fire Cannon of the breaking walls vignettes (the
/// `Gimmick_BreakingWallsCannon_Interact` slices: the cannon, the wall, its debris and the
/// server timeline that fires the one and breaks the other). Every retail card of its node
/// (gimmick scan of 2026-11-12: 19 cards of 4 placements in 8 ledgers, `12a_msq_08_destroyrune`
/// and `99d_msq_04_destroymines` among them) had the same slots. Its other gatherable,
/// `Gimmick_BreakingWallsCannon`, has no retail gather, so its slots are Unknown.
const BREAKING_WALLS_CANNONS: [&str; 1] = ["Gimmick_BreakingWallsCannon_Vignette"];

/// One gatherable of `javelindata_gatherables`.
#[derive(Debug, Clone, PartialEq)]
pub struct Gatherable {
    /// `GatherableID`.
    pub id: String,
    /// `BaseGatherTime`, in ms.
    pub gather_ms: u64,
    /// `MinRespawnRate` and `MaxRespawnRate`, in ms.
    pub respawn_ms: (u64, u64),
    /// `FinalLootTable`.
    pub loot_table: Option<String>,
    /// `IsLootContainer`: a crate whose items come from its variant ([`CrateLoot`]).
    pub loot_container: bool,
    /// `Tradeskill`: Skinning for a corpse to skin.
    pub tradeskill: Option<String>,
    /// It needs its tradeskill's tool (`Restriction` ToolRequired).
    pub tool_required: bool,
    /// Its `GatheringType` is `None`: it is taken by hand, not with a tool's action (chopping,
    /// cutting, dressing, mining, the Azoth staff). Retail put the drawn weapon away for 1,351
    /// of 1,449 gathers by hand and for none of 827 with a tool (721 ledgers).
    pub by_hand: bool,
    /// `GameEventID`: the game event of a gather of it (`MSQ_CorruptedNodule_1_interact` for a
    /// quest nodule, which a quest's `TaskGameEvent` counts).
    pub game_event: Option<String>,
    /// `GatheringAction`: it names the Mannequin tag the gather gives the player's tag state
    /// ([`crate::player_cage::PlayerCage::gather_tag`]).
    pub action: Option<String>,
    /// `GatheringFragment`: the fragment the gatherer plays in place of the gather's own
    /// (`FUN_14440e3e0` reads the column; the runner's `start_fragment` holds the retail
    /// starts that show it).
    pub fragment: Option<String>,
}

/// The gatherables by the CRC-32 of their lowercase id.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Gatherables {
    by_crc: HashMap<u32, Gatherable>,
    /// The CRC-32 of the lowercase id of each gatherable whose stopped gathers keep their work
    /// done ([`Gatherables::keeps_progress`]).
    kept_progress: HashSet<u32>,
    /// The CRC-32 of the lowercase id of each gatherable whose tool gathers end at a swing's
    /// impact ([`Gatherables::ends_at_impact`]).
    impact_ends: HashSet<u32>,
    /// The gatherers each group gatherable needs, by the CRC-32 of its lowercase id
    /// ([`Gatherables::gatherers_needed`]).
    gatherers_needed: HashMap<u32, u32>,
}

impl Gatherable {
    /// It is a corpse to skin (`Tradeskill` Skinning).
    pub fn skinning(&self) -> bool {
        self.tradeskill.as_deref() == Some(SKINNING)
    }

    /// It is a quest object: its gather fires a game event and it has no tradeskill (an
    /// encounter start object such as `1434_0103_EncStart_Pyre`, event
    /// `1434_0103_EncStart_Pyre_Interact`), unlike a tradeskill node that also fires one
    /// (`Wolf_Elemental_Wood`, Logging, `Gather_LoggingT6`).
    pub fn quest_interact(&self) -> bool {
        self.game_event.is_some()
            && self
                .tradeskill
                .as_deref()
                .is_none_or(|tradeskill| tradeskill == NO_TRADESKILL)
    }

    /// Its node entity has the gatherable controller in bundle slot 3 and the interact in slot 4,
    /// so the server can send its node state. A client crashed when a state went into a slot
    /// that held another class (2026-11-10, the Fire Cannon); the server sends none for the
    /// others, and the client keeps its own.
    pub fn plant_layout(&self) -> bool {
        self.tradeskill
            .as_deref()
            .is_some_and(|tradeskill| PLANT_LAYOUT_TRADESKILLS.contains(&tradeskill))
            || PLANT_LAYOUT_OTHERS
                .iter()
                .any(|id| id.eq_ignore_ascii_case(&self.id))
    }

    /// Its node entity is the Fire Cannon of a breaking walls vignette
    /// ([`BREAKING_WALLS_CANNONS`]), whose card holds a timeline beside the gatherable controller
    /// and the interact.
    pub fn breaking_walls_cannon(&self) -> bool {
        BREAKING_WALLS_CANNONS
            .iter()
            .any(|id| id.eq_ignore_ascii_case(&self.id))
    }
}

/// Seconds of a datasheet as whole ms.
fn ms_of(seconds: f64) -> u64 {
    // Gather and respawn times of a few minutes at most.
    (seconds * MS_PER_SECOND).round().max(0.0) as u64
}

impl Gatherables {
    /// The gatherables of `tables`, with the progress kept by each gatherable whose
    /// `ResetGatherTimeOnEndInteraction` is not true ([`Gatherables::keeps_progress`]), the
    /// impact ends of each whose `WaitForImpact` is true ([`Gatherables::ends_at_impact`]) and
    /// the gatherers of each `NumRequiredToGather` above one ([`Gatherables::gatherers_needed`]).
    pub fn from_tables(tables: &Tables) -> Self {
        let rows = || tables.gatherable_data.iter().flat_map(|table| &table.rows);
        Self::build(rows().map(|row| {
            Gatherable {
                id: row.gatherable_id.clone(),
                gather_ms: ms_of(row.base_gather_time),
                respawn_ms: (ms_of(row.min_respawn_rate), ms_of(row.max_respawn_rate)),
                loot_table: row.final_loot_table.clone(),
                loot_container: row.is_loot_container.unwrap_or_default(),
                tradeskill: row.tradeskill.clone(),
                tool_required: row.restriction.as_deref() == Some(TOOL_REQUIRED),
                by_hand: row
                    .gathering_type
                    .as_deref()
                    .is_none_or(|kind| kind == BY_HAND),
                game_event: row.game_event_id.clone().filter(|event| !event.is_empty()),
                action: row.gathering_action.clone(),
                fragment: row
                    .gathering_fragment
                    .clone()
                    .filter(|fragment| !fragment.is_empty()),
            }
        }))
        .with_kept_progress(
            rows()
                .filter(|row| row.reset_gather_time_on_end_interaction != Some(true))
                .map(|row| row.gatherable_id.as_str()),
        )
        .with_impact_ends(
            rows()
                .filter(|row| row.wait_for_impact == Some(true))
                .map(|row| row.gatherable_id.as_str()),
        )
        .with_gatherers_needed(rows().filter_map(|row| {
            let needed = u32::try_from(row.num_required_to_gather?).ok()?;
            (needed > ONE_GATHERER).then_some((row.gatherable_id.as_str(), needed))
        }))
    }

    /// The gatherables of `gatherables`; none keeps the progress of a stopped gather, none ends
    /// at an impact, and each needs one gatherer.
    pub fn build(gatherables: impl IntoIterator<Item = Gatherable>) -> Self {
        Self {
            by_crc: gatherables
                .into_iter()
                .map(|gatherable| (lowercase_crc32(&gatherable.id), gatherable))
                .collect(),
            kept_progress: HashSet::new(),
            impact_ends: HashSet::new(),
            gatherers_needed: HashMap::new(),
        }
    }

    /// The same gatherables, with each gatherable of `needed` (id in any case, gatherers) needing
    /// that many gatherers.
    #[must_use]
    pub fn with_gatherers_needed<'a>(
        mut self,
        needed: impl IntoIterator<Item = (&'a str, u32)>,
    ) -> Self {
        self.gatherers_needed.extend(
            needed
                .into_iter()
                .map(|(id, gatherers)| (lowercase_crc32(id), gatherers)),
        );
        self
    }

    /// The gatherers that must gather the gatherable whose lowercase id has the CRC-32 `crc`
    /// together for its work to go on: its `NumRequiredToGather`, else [`ONE_GATHERER`].
    ///
    /// Observed (finding 2026-11-13 "gatherer counts and group gathers"): the 6 gatherables of
    /// build 25810808 with a `NumRequiredToGather` above 1 (3 for
    /// `DungeonRestlessShores_MinorMonolith` and `RW_Siege_Pool_Blighted_Totem`) are the only
    /// ones that 2 or 3 players gathered at once in 694 retail ledgers. The monolith's work went
    /// on only while 3 players gathered it (`EXP-The-Depths`: 10.0 left with 2 gatherers from
    /// 730.93 s, a third at 735.30 s, a stop at 735.64 s left 9.70; the next gather started
    /// with 9.70 and 3 gatherers at 736.20 s and ended at 745.89 s).
    pub fn gatherers_needed(&self, crc: u32) -> u32 {
        self.gatherers_needed
            .get(&crc)
            .copied()
            .unwrap_or(ONE_GATHERER)
    }

    /// The same gatherables, with the gatherables of ids `ids` (any case) keeping the progress
    /// of their stopped gathers.
    #[must_use]
    pub fn with_kept_progress<'a>(mut self, ids: impl IntoIterator<Item = &'a str>) -> Self {
        self.kept_progress
            .extend(ids.into_iter().map(lowercase_crc32));
        self
    }

    /// Whether a stopped gather of the gatherable whose lowercase id has the CRC-32 `crc` keeps
    /// its work done for the next gather of its object.
    ///
    /// Observed (finding 2026-11-13 "gather progress and quest interacts", 694 retail ledgers):
    /// after an interrupt, 62 gathers of gatherables whose `ResetGatherTimeOnEndInteraction` is
    /// 0 or empty started with the amount left (the sun disk shield of
    /// `1624_0401_thedemonscauldron`: 20.0, then 10.85 at 202.69 s, then 3.06 at 217.43 s),
    /// and every one of the 121 with 1 started over. The client reads the cell as true only for
    /// `true` or `1` (`FUN_145bf7cf0`), so an empty cell keeps the progress as 0 does.
    pub fn keeps_progress(&self, crc: u32) -> bool {
        self.kept_progress.contains(&crc)
    }

    /// The same gatherables, with the tool gathers of the gatherables of ids `ids` (any case)
    /// ending at a swing's impact.
    #[must_use]
    pub fn with_impact_ends<'a>(mut self, ids: impl IntoIterator<Item = &'a str>) -> Self {
        self.impact_ends
            .extend(ids.into_iter().map(lowercase_crc32));
        self
    }

    /// Whether a tool gather of the gatherable whose lowercase id has the CRC-32 `crc` ends at
    /// the first impact of its swing after its work (`WaitForImpact` true), not when its work
    /// is done.
    ///
    /// Observed (`gathering_S-M-L_orichalcum_nodes`, a 2H pick, efficiency 12.904): the work of
    /// 85 and 110 took 6.587 and 8.525 s, and the gathers ended 7.648 and 9.369 s after their
    /// accepts; the pick's `Gather` fragment repeats every 1,700 ms with its
    /// `GatherMomentOfImpact` from 867 ms, so its impacts come at 0.867 + 1.7 n s (7.667 and
    /// 9.367 s). `gather_node_20260912_233618`, a 2H axe (1,500 ms, impact from 500 ms), the
    /// work of 0.39, 1.18, 1.69, 1.97 and 2.76 s ended at 0.495, 1.980, 1.967, 3.494 and
    /// 3.496 s.
    pub fn ends_at_impact(&self, crc: u32) -> bool {
        self.impact_ends.contains(&crc)
    }

    /// The gatherable whose lowercase id has the CRC-32 `crc`.
    pub fn get(&self, crc: u32) -> Option<&Gatherable> {
        self.by_crc.get(&crc)
    }

    /// Every gatherable, in no order.
    pub fn iter(&self) -> impl Iterator<Item = &Gatherable> {
        self.by_crc.values()
    }
}

/// What a gather of a gatherable asks of the gatherer besides its tool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatherRule {
    /// `RequiredTradeskillLevel`: the rank its `Tradeskill` must reach (0-based, as the rank
    /// tables count).
    pub required_rank: u32,
    /// `ItemRestrictionId` and `ItemRestrictionQuantity`: an item the bag must hold (a quest
    /// item: `0402_GruelBarrel` asks for one `0402_0401_BileSoakedMeat`).
    pub required_item: Option<(String, u32)>,
    /// `IsFFARestricted`: only a player with the free-for-all flag may gather it. Observed
    /// (client `gatheringtooladditionalinfo.luac`): the interact card of such a gatherable shows
    /// `@ui_gather_ffa_required` to a player whose `FFAFlag` is not `eFfaFlag_On`.
    pub ffa_flag_required: bool,
}

/// The item a gather asks for: `ItemRestrictionId` (`quantity` of it, at least one), unless the
/// gatherable's `Restriction` is its tool. Such a row's item is a tracking item (the one such
/// row, `DG_Catacombs_Extraction_Initiator` with `Catacombs_ExtractionInitiation_Tracking`;
/// retail `CATACOMBS5` 1591.225 to 1593.322 s its 2 s gather ended and the core was activated
/// at 1593.555 s).
fn required_item_of(
    item: Option<&str>,
    quantity: u32,
    restriction: Option<&str>,
) -> Option<(String, u32)> {
    item.filter(|item| !item.is_empty() && restriction != Some(TOOL_REQUIRED))
        .map(|item| (item.to_owned(), quantity.max(1)))
}

/// The gather rules of the gatherables that have one, by the CRC-32 of their lowercase id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatherRules {
    by_crc: HashMap<u32, GatherRule>,
}

impl GatherRules {
    /// The rules of `tables`: the gatherables with a required rank, item or free-for-all flag.
    pub fn from_tables(tables: &Tables) -> Self {
        Self::build(
            tables
                .gatherable_data
                .iter()
                .flat_map(|table| &table.rows)
                .map(|row| {
                    let count = |cell: Option<i64>| {
                        cell.and_then(|value| u32::try_from(value).ok())
                            .unwrap_or_default()
                    };
                    let required_item = required_item_of(
                        row.item_restriction_id.as_deref(),
                        count(row.item_restriction_quantity),
                        row.restriction.as_deref(),
                    );
                    (
                        row.gatherable_id.clone(),
                        GatherRule {
                            required_rank: count(row.required_tradeskill_level),
                            required_item,
                            ffa_flag_required: row.is_ffa_restricted.unwrap_or(false),
                        },
                    )
                }),
        )
    }

    /// The rules of `rules` (gatherable id, rule); a rule that asks nothing is left out and the
    /// first row of an id wins.
    pub fn build(rules: impl IntoIterator<Item = (String, GatherRule)>) -> Self {
        let mut by_crc = HashMap::new();
        for (id, rule) in rules {
            if rule != GatherRule::default() {
                by_crc.entry(lowercase_crc32(&id)).or_insert(rule);
            }
        }
        Self { by_crc }
    }

    /// The rule of the gatherable whose lowercase id has the CRC-32 `crc`: none asks nothing.
    pub fn of(&self, crc: u32) -> GatherRule {
        self.by_crc.get(&crc).cloned().unwrap_or_default()
    }
}

/// The detection spheres of the gatherables whose variant has one (`javelindata_variations`
/// `DetectionVolumeSphereRadius`, 238 rows in build 25810808, all quest objects), by the CRC-32 of
/// the lowercase gatherable id. A player who comes into the sphere sets off the gatherable's game
/// event without a gather (Observed: retail `9401_befriendhorse` capture, the player came within
/// 8.9 m of a `94_BeastTorch` (radius 9) at 133.69 s and `9401_Torch` was complete in that
/// record; the client sent no interaction for any torch).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DetectionSpheres {
    by_crc: HashMap<u32, f32>,
}

impl DetectionSpheres {
    /// The spheres of `tables`: each variant row with a positive radius names its gatherable
    /// (`GatherableEntryID`, else `GatherableEntryId`).
    pub fn from_tables(tables: &Tables) -> Self {
        Self::build(
            tables
                .variation_data
                .iter()
                .flat_map(|table| &table.rows)
                .filter_map(|row| {
                    let gatherable = row
                        .gatherable_entry_id
                        .as_deref()
                        .or(row.gatherable_entry_id_2.as_deref())
                        .filter(|id| !id.is_empty())?;
                    let radius_m = row.detection_volume_sphere_radius? as f32;
                    Some((gatherable.to_owned(), radius_m))
                }),
        )
    }

    /// The spheres of `spheres` (gatherable id, radius in metres); a radius of 0 or less is left
    /// out and the first row of an id wins.
    pub fn build(spheres: impl IntoIterator<Item = (String, f32)>) -> Self {
        let mut by_crc = HashMap::new();
        for (id, radius_m) in spheres {
            if radius_m > 0.0 {
                by_crc.entry(lowercase_crc32(&id)).or_insert(radius_m);
            }
        }
        Self { by_crc }
    }

    /// The sphere radius of the gatherable whose lowercase id has the CRC-32 `crc`, in metres.
    pub fn radius_of(&self, crc: u32) -> Option<f32> {
        self.by_crc.get(&crc).copied()
    }
}

/// A state of a cyclic gatherable that a gatherable shows (finding "cyclic gatherables",
/// 2026-10-03). A `javelindata_variations` row with `NumCyclicStates` shows the variant
/// `Gatherable_<n>_Variant` in its state n, from 0; a gather of that variant's gatherable turns
/// it to the next state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CyclicState {
    /// `VariantID` of the cyclic gatherable.
    pub cyclic: String,
    /// The state this gatherable shows; `None` when it shows in more than one state (a turned
    /// stone shows in all of them), so the gatherer's turns give the state.
    pub state: Option<u32>,
    /// `NumCyclicStates`.
    pub states: u32,
}

/// The cyclic states of each gatherable, by the CRC-32 of its lowercase id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CyclicGatherables {
    by_crc: HashMap<u32, Vec<CyclicState>>,
    /// The gatherables each cyclic shows, in state order, each once, by its lowercase
    /// `VariantID`.
    shown: HashMap<String, Vec<String>>,
}

impl CyclicGatherables {
    /// The cyclic gatherables of `tables`: each state's variant row names its gatherable
    /// (`GatherableEntryID`, else `GatherableEntryId`).
    pub fn from_tables(tables: &Tables) -> Self {
        let rows: Vec<_> = tables
            .variation_data
            .iter()
            .flat_map(|table| &table.rows)
            .collect();
        let gatherable_of: HashMap<String, &str> = rows
            .iter()
            .filter_map(|row| {
                let gatherable = row
                    .gatherable_entry_id
                    .as_deref()
                    .or(row.gatherable_entry_id_2.as_deref())
                    .filter(|id| !id.is_empty())?;
                Some((row.variant_id.as_deref()?.to_lowercase(), gatherable))
            })
            .collect();
        Self::build(rows.iter().filter_map(|row| {
            let states = row
                .num_cyclic_states
                .and_then(|states| usize::try_from(states).ok())
                .filter(|states| *states > 0)?;
            let variants = [
                &row.gatherable_0_variant,
                &row.gatherable_1_variant,
                &row.gatherable_2_variant,
                &row.gatherable_3_variant,
                &row.gatherable_4_variant,
            ];
            let gatherables = variants
                .into_iter()
                .take(states)
                .map(|variant| {
                    variant
                        .as_deref()
                        .and_then(|variant| gatherable_of.get(&variant.to_lowercase()))
                        .map(|gatherable| (*gatherable).to_owned())
                })
                .collect();
            Some((row.variant_id.clone()?, gatherables))
        }))
    }

    /// The cyclic gatherables of `cyclics` (variant id, the gatherable of each state).
    pub fn build(cyclics: impl IntoIterator<Item = (String, Vec<Option<String>>)>) -> Self {
        let mut by_crc: HashMap<u32, Vec<CyclicState>> = HashMap::new();
        let mut shown: HashMap<String, Vec<String>> = HashMap::new();
        for (cyclic, gatherables) in cyclics {
            let mut distinct: Vec<String> = Vec::new();
            for gatherable in gatherables.iter().flatten() {
                if !distinct.contains(gatherable) {
                    distinct.push(gatherable.clone());
                }
            }
            if !distinct.is_empty() {
                shown.insert(cyclic.to_lowercase(), distinct);
            }
            let states = u32::try_from(gatherables.len()).unwrap_or(u32::MAX);
            let mut shown: HashMap<u32, Vec<u32>> = HashMap::new();
            for (state, gatherable) in (0..states).zip(&gatherables) {
                if let Some(gatherable) = gatherable {
                    shown
                        .entry(lowercase_crc32(gatherable))
                        .or_default()
                        .push(state);
                }
            }
            for (crc, in_states) in shown {
                let state = match in_states.as_slice() {
                    [state] => Some(*state),
                    _ => None,
                };
                by_crc.entry(crc).or_default().push(CyclicState {
                    cyclic: cyclic.clone(),
                    state,
                    states,
                });
            }
        }
        Self { by_crc, shown }
    }

    /// The gatherables that the cyclic `cyclic` (a `VariantID`, any case) shows, in state order,
    /// each once; empty for no cyclic.
    pub fn gatherables_of(&self, cyclic: &str) -> &[String] {
        self.shown
            .get(&cyclic.to_lowercase())
            .map_or(&[], Vec::as_slice)
    }

    /// The cyclic states the gatherable whose lowercase id has the CRC-32 `crc` shows.
    pub fn of(&self, crc: u32) -> &[CyclicState] {
        self.by_crc.get(&crc).map_or(&[], Vec::as_slice)
    }
}

/// A gathering tool's efficiency range and the gear score range it spans.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToolEfficiency {
    /// `MinGatherEFF` and `MaxGatherEFF` of the tool's weapon row (`ItemStatsRef`).
    pub efficiency: (f64, f64),
    /// `MinGearScore` and `MaxGearScore` of the tool's item row.
    pub gear_score: (u32, u32),
}

impl ToolEfficiency {
    /// The efficiency of the tool at gear score `gear_score`: the minimum at the item's lowest
    /// gear score, the maximum at its highest, and in between in proportion (Inferred: retail
    /// gathered with the T1 skinning knife, whose range is 2 to 2, at efficiency 2.0, newchar
    /// 2026-09-18 1792696324270).
    pub fn at(&self, gear_score: u32) -> f64 {
        let (low, high) = self.efficiency;
        let (lowest, highest) = self.gear_score;
        if highest <= lowest {
            return high;
        }
        let share =
            f64::from(gear_score.clamp(lowest, highest) - lowest) / f64::from(highest - lowest);
        low + (high - low) * share
    }
}

/// The gathering efficiency of every tool item, by lowercase item id.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolEfficiencies {
    by_item: HashMap<String, ToolEfficiency>,
}

impl ToolEfficiencies {
    /// The tools of `tables`: the item rows whose `ItemStatsRef` names a weapon row with a
    /// gathering efficiency range.
    pub fn from_tables(tables: &Tables) -> Self {
        let ranges: HashMap<String, (f64, f64)> = tables
            .weapon_item_definitions
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| {
                Some((
                    row.weapon_id.to_lowercase(),
                    (row.min_gather_eff?, row.max_gather_eff?),
                ))
            })
            .collect();
        let gear_score = |cell: Option<i64>| {
            cell.and_then(|value| u32::try_from(value).ok())
                .unwrap_or_default()
        };
        Self::build(
            tables
                .master_item_definitions
                .iter()
                .flat_map(|table| &table.rows)
                .filter_map(|row| {
                    let efficiency = *ranges.get(&row.item_stats_ref.as_deref()?.to_lowercase())?;
                    Some((
                        row.item_id.clone(),
                        ToolEfficiency {
                            efficiency,
                            gear_score: (
                                gear_score(row.min_gear_score),
                                gear_score(row.max_gear_score),
                            ),
                        },
                    ))
                }),
        )
    }

    /// The tools of `tools` (item id, efficiency); the first row of an item wins.
    pub fn build(tools: impl IntoIterator<Item = (String, ToolEfficiency)>) -> Self {
        let mut by_item = HashMap::new();
        for (item, tool) in tools {
            by_item.entry(item.to_lowercase()).or_insert(tool);
        }
        Self { by_item }
    }

    /// The efficiency of tool item `item` (any case); `None` for an item that is no tool.
    pub fn of(&self, item: &str) -> Option<&ToolEfficiency> {
        self.by_item.get(&item.to_lowercase())
    }
}

/// The low bits of a crate's facet entity that its capital's GUID does not give (loot note
/// 2026-09-18: retail requests differ from the GUID key in them by 0 to 7; their meaning is
/// Unknown).
pub const FACET_FREE_BITS: u64 = 0b111;
/// Hex digits of a GUID.
const GUID_HEX_DIGITS: usize = 32;
/// The GUID text's separator.
const GUID_SEPARATOR: char = '-';
/// Bytes of each half of a GUID.
const GUID_HALF: usize = 8;

/// One row of `javelindata_variations` that gives a loot crate its table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrateVariant {
    /// `VariantID`: the `variant_name` of the crate's capital in the world file.
    pub variant_id: String,
    /// `GatherableEntryID` (else `GatherableEntryId`, else `Gatherable_0`).
    pub gatherable: String,
    /// `Name`: the display name the client's gather request carries.
    pub name: String,
    /// `LootTableComponent`, else `LootTableID`.
    pub table: String,
}

impl CrateVariant {
    /// The crate variants of `tables`: the rows with a gatherable and a loot table.
    pub fn from_tables(tables: &Tables) -> Vec<Self> {
        tables
            .variation_data
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| {
                let gatherable = row
                    .gatherable_entry_id
                    .clone()
                    .or_else(|| row.gatherable_entry_id_2.clone())
                    .or_else(|| row.gatherable_0.clone())
                    .filter(|id| !id.is_empty())?;
                let table = row
                    .loot_table_component
                    .clone()
                    .or_else(|| row.loot_table_id.clone())
                    .filter(|table| !table.is_empty())?;
                Some(Self {
                    variant_id: row.variant_id.clone()?,
                    gatherable,
                    name: row.name.clone().unwrap_or_default(),
                    table,
                })
            })
            .collect()
    }
}

/// The loot table of each placed loot crate (loot note 2026-09-18). Generic crates
/// (`LootMediumT1_Outpost`, `LootSmallT1`, `LootLargeT1`, ...) have `FinalLootTable` `Empty`: the
/// items come from the table of the crate's variant. The client names the crate by its facet
/// entity. A crate placed as a capital has the capital's key: the two big-endian halves of the
/// GUID XOR-ed, low 3 bits free (Observed on 26 retail requests, no two of the 268,113
/// open-world keys equal); the capital's `variant_name` is the variant. A crate that a slice
/// spawns has its spawned slice's id (GDE id note, `nw_world::slice_data`) and the spawner's
/// variation name. Any other crate takes the table of its gatherable and name when only one
/// variant has them; else its table is Unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrateLoot {
    /// The variant of each capital key.
    by_key: HashMap<u64, usize>,
    /// The tables of each (gatherable CRC, name).
    by_name: HashMap<(u32, String), BTreeSet<String>>,
    variants: Vec<CrateVariant>,
}

/// The key of a capital `guid` (text, with or without dashes); `None` for another text.
pub(crate) fn capital_key(guid: &str) -> Option<u64> {
    let digits: String = guid.chars().filter(|c| *c != GUID_SEPARATOR).collect();
    if digits.len() != GUID_HEX_DIGITS {
        return None;
    }
    let bytes = hex::decode(digits).ok()?;
    let (high, low) = bytes.split_at(GUID_HALF);
    let half = |bytes: &[u8]| {
        <[u8; GUID_HALF]>::try_from(bytes)
            .ok()
            .map(u64::from_be_bytes)
    };
    Some((half(high)? ^ half(low)?) & !FACET_FREE_BITS)
}

impl CrateLoot {
    /// The crates of `variants` placed by `capitals` (GUID text, `variant_name`) and by spawners
    /// (`spawned`: spawned slice id, variation name). Variant names match in any case.
    pub fn build<'a>(
        variants: Vec<CrateVariant>,
        capitals: impl IntoIterator<Item = (&'a str, &'a str)>,
        spawned: impl IntoIterator<Item = (u64, &'a str)>,
    ) -> Self {
        let by_variant: HashMap<String, usize> = variants
            .iter()
            .enumerate()
            .map(|(index, variant)| (variant.variant_id.to_lowercase(), index))
            .collect();
        let variant_of = |variant: &str| by_variant.get(&variant.to_lowercase()).copied();
        let by_key =
            capitals
                .into_iter()
                .filter_map(|(guid, variant)| Some((capital_key(guid)?, variant_of(variant)?)))
                .chain(spawned.into_iter().filter_map(|(id, variant)| {
                    Some((id & !FACET_FREE_BITS, variant_of(variant)?))
                }))
                .collect();
        let mut by_name: HashMap<(u32, String), BTreeSet<String>> = HashMap::new();
        for variant in &variants {
            by_name
                .entry((lowercase_crc32(&variant.gatherable), variant.name.clone()))
                .or_default()
                .insert(variant.table.clone());
        }
        Self {
            by_key,
            by_name,
            variants,
        }
    }

    /// The loot table of the crate with facet entity `facet` that a gather request names by
    /// gatherable `gatherable` (the CRC-32 of its lowercase id) and `name`; `None` for no crate
    /// variant, or a crate without a capital whose gatherable and name several variants share.
    pub fn table(&self, facet: u64, gatherable: u32, name: &str) -> Option<&str> {
        let placed = self
            .by_key
            .get(&(facet & !FACET_FREE_BITS))
            .map(|index| &self.variants[*index])
            .filter(|variant| {
                lowercase_crc32(&variant.gatherable) == gatherable && variant.name == name
            });
        if let Some(variant) = placed {
            return Some(&variant.table);
        }
        let tables = self.by_name.get(&(gatherable, name.to_owned()))?;
        let mut tables = tables.iter();
        match (tables.next(), tables.next()) {
            (Some(table), None) => Some(table),
            _ => None,
        }
    }

    /// The loot table that most variants of gatherable `gatherable` (the CRC-32 of its
    /// lowercase id) give, the first in name order on a tie; `None` for a gatherable no variant
    /// names. **Inferred**: a crate whose variant is Unknown (an expedition's chests stand in
    /// slices of the level with no capital, and their `@LootContainer_Dungeon_Large_DisplayName`
    /// is in no variant row) rolls the table of its gatherable's usual variant: `LootLargeT3`'s
    /// `*_T3_L` supply chests roll `ContainerLootLarge`.
    pub fn usual_table(&self, gatherable: u32) -> Option<&str> {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for variant in self
            .variants
            .iter()
            .filter(|variant| lowercase_crc32(&variant.gatherable) == gatherable)
        {
            *counts.entry(variant.table.as_str()).or_default() += 1;
        }
        counts
            .into_iter()
            .rev()
            .max_by_key(|(_, count)| *count)
            .map(|(table, _)| table)
    }
}

/// The level objects whose gathers are instanced (the world file's instanced gathers,
/// `nw_world::instanced_loot`): a gather of one is the gatherer's own and counts no gatherer on
/// the object. Any other object, a region gatherable point among them, is one shared world
/// object that counts each of its gatherers.
///
/// Observed (finding 2026-11-13 "gatherer counts and group gathers"): every one of 2,584 retail
/// gathers of an instanced object sent `m_numGathering` 0 in the gatherer's own gather state, and
/// none of them kept its work after a stop (the well `98_Syndicate_03_Well_02` of
/// `Playthrough_Part_21`, 1376.65 s and 1383.65 s, started from full); every one of 795 gathers of
/// a shared one sent 1 (the Brimstone glyph locks among them, which kept their work).
///
/// Each object keeps its slice's values that its gatherer's loot tracker entry follows
/// ([`InstancedObject`], [`InstancedGathers::of`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InstancedGathers {
    /// Each object's slice values, by its facet key.
    objects: HashMap<u64, InstancedObject>,
    /// The places of the instanced capitals, with their slice values
    /// ([`InstancedGathers::with_places`]).
    places: Vec<(crate::interact_tags::Place, InstancedObject)>,
}

/// The values of an instanced object's slice that its looter's loot tracker entry follows.
///
/// Observed (finding D9 "tracker entries out of range", 2,669 early removals and 560 re-adds of
/// looted entries in 401 retail ledgers): an entry leaves its looter's list when the looter is
/// farther from the object than its slice's `m_aoiRadius` and comes back when the looter is
/// within it again (medians 79.3 m and 78.6 m for `master_lootcontainer`, radius 80; 99.5 m and
/// 98.5 m for `master_quest_instanced`, radius 100; the Catacombs health chest about 198 m, the
/// Reekwater Azoth pool about 142 m).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InstancedObject {
    /// The slice's `m_instancedLootType` (client enum `InstancedLootType`).
    pub loot_type: u32,
    /// The slice's `m_aoiRadius` (`Javelin::AoiComponent`, reflection `FUN_14175f1a0`), m;
    /// `None` for a slice that holds none (Unknown in retail: every instanced slice read holds
    /// one).
    pub aoi_radius_m: Option<f32>,
}

impl InstancedGathers {
    /// The objects of the capitals `capitals` (GUID text, slice values) and the spawned slices
    /// `spawned` (GDE id, slice values).
    pub fn build<'a>(
        capitals: impl IntoIterator<Item = (&'a str, InstancedObject)>,
        spawned: impl IntoIterator<Item = (u64, InstancedObject)>,
    ) -> Self {
        Self {
            objects: capitals
                .into_iter()
                .filter_map(|(guid, object)| Some((capital_key(guid)?, object)))
                .chain(
                    spawned
                        .into_iter()
                        .map(|(id, object)| (id & !FACET_FREE_BITS, object)),
                )
                .collect(),
            places: Vec::new(),
        }
    }

    /// These objects with the places `capitals` (GUID text, place) of their capitals, so that a
    /// gather that names its node by the node's gatherable point finds the capital on it
    /// ([`InstancedGathers::at`]).
    #[must_use]
    pub fn with_places<'a>(
        mut self,
        capitals: impl IntoIterator<Item = (&'a str, crate::interact_tags::Place)>,
    ) -> Self {
        for (guid, place) in capitals {
            if let Some(object) = capital_key(guid).and_then(|key| self.objects.get(&key)) {
                self.places.push((place, *object));
            }
        }
        self
    }

    /// The slice values of the instanced capital that stands on `point` (each axis within
    /// `within_m`); `None` when no instanced capital stands there.
    ///
    /// Observed (retail `09a_s16_destroyabomination`, 75.267 s): the gather of the capital
    /// `09A_S16_ReroutePylonA` (slice `Master_Quest_Instanced`, at 8364.0 1421.0 279.8) sent no
    /// gatherer count and gave the gatherer an own loot tracker entry (kind 4 at 8363.3 1419.4):
    /// an instanced gather, also for a request that names the pylon by its gatherable point.
    pub fn at(&self, point: crate::interact_tags::Place, within_m: f32) -> Option<InstancedObject> {
        self.places
            .iter()
            .find(|(place, _)| {
                place
                    .iter()
                    .zip(point)
                    .all(|(axis, other)| (axis - other).abs() <= within_m)
            })
            .map(|(_, object)| *object)
    }

    /// Whether the gathers of the object with facet entity `facet` are instanced.
    pub fn instanced(&self, facet: u64) -> bool {
        self.of(facet).is_some()
    }

    /// The slice values of the instanced object with facet entity `facet`; `None` for a shared
    /// one.
    pub fn of(&self, facet: u64) -> Option<InstancedObject> {
        self.objects.get(&(facet & !FACET_FREE_BITS)).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gatherable_of(id: &str, tradeskill: Option<&str>) -> Gatherable {
        Gatherable {
            id: id.to_owned(),
            gather_ms: 0,
            respawn_ms: (0, 0),
            loot_table: None,
            loot_container: false,
            tradeskill: tradeskill.map(str::to_owned),
            tool_required: false,
            by_hand: true,
            game_event: None,
            action: None,
            fragment: None,
        }
    }

    #[test]
    fn only_gatherables_of_the_plant_slots_have_the_plant_layout() {
        assert!(gatherable_of("HempT1", Some("Harvesting")).plant_layout());
        assert!(gatherable_of("IronVeinFinishSmall", Some("Mining")).plant_layout());
        assert!(
            gatherable_of("honeylarge", Some("None")).plant_layout(),
            "any case"
        );
        assert!(
            !gatherable_of("Gimmick_BreakingWallsCannon_Vignette", Some("None")).plant_layout(),
            "the Fire Cannon has its controller in slot 2"
        );
        assert!(!gatherable_of("17dw_DoorLarge", None).plant_layout());
        assert!(!gatherable_of("16BS_AncientGlyphLock", Some("AzothStaff")).plant_layout());
    }

    #[test]
    fn a_quest_interact_fires_an_event_and_has_no_tradeskill() {
        let with_event = |id: &str, tradeskill: Option<&str>, event: &str| Gatherable {
            game_event: Some(event.to_owned()),
            ..gatherable_of(id, tradeskill)
        };
        assert!(
            with_event(
                "1434_0103_EncStart_Pyre",
                Some("None"),
                "1434_0103_EncStart_Pyre_Interact"
            )
            .quest_interact()
        );
        assert!(
            !with_event("Wolf_Elemental_Wood", Some("Logging"), "Gather_LoggingT6")
                .quest_interact(),
            "a tradeskill node"
        );
        assert!(
            !gatherable_of("Damned_Axeman", Some("None")).quest_interact(),
            "no game event"
        );
    }

    #[test]
    fn only_the_vignette_cannon_has_the_breaking_walls_cannon_slots() {
        assert!(
            gatherable_of("gimmick_breakingwallscannon_vignette", Some("None"))
                .breaking_walls_cannon(),
            "any case"
        );
        assert!(
            !gatherable_of("Gimmick_BreakingWallsCannon", Some("None")).breaking_walls_cannon(),
            "no retail gather measured its slots"
        );
        assert!(!gatherable_of("HempT1", Some("Harvesting")).breaking_walls_cannon());
    }

    #[test]
    fn a_gatherable_is_found_by_the_crc_of_its_lowercase_id() {
        let gatherables = Gatherables::build([Gatherable {
            id: "SingleStone".to_owned(),
            gather_ms: 250,
            respawn_ms: (60_000, 90_000),
            loot_table: Some("SingleStone".to_owned()),
            loot_container: false,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: None,
            action: None,
            fragment: None,
        }]);
        // Retail flint request: crc `a417137f`.
        let flint = gatherables.get(0xa417_137f).cloned().expect("flint");
        assert_eq!(flint.id, "SingleStone");
        assert_eq!(
            gatherables
                .iter()
                .map(|gatherable| gatherable.id.as_str())
                .collect::<Vec<_>>(),
            ["SingleStone"]
        );
        assert_eq!(ms_of(0.25), 250);
    }

    /// `WaitForImpact` of build 25810808: 1 for the orichalcum vein, 0 for a bush, an empty cell
    /// for a quest object.
    #[test]
    fn a_gatherable_ends_at_an_impact_when_its_wait_cell_is_true() {
        let row = |id: &str, wait: Option<bool>| {
            let mut row = gatherable_row(id, None);
            row.wait_for_impact = wait;
            row
        };
        let mut tables = Tables::default();
        tables.gatherable_data.push(crate::table::Table {
            source_path: "javelindata_gatherables.datasheet".to_owned(),
            unique_id: "Gatherables".to_owned(),
            rows: vec![
                row("OreVeinOrichalcumSmall", Some(true)),
                row("BushLarge", Some(false)),
                row("1624_0401_DiskAtumStart", None),
            ],
        });
        let gatherables = Gatherables::from_tables(&tables);
        assert!(gatherables.ends_at_impact(lowercase_crc32("oreveinorichalcumsmall")));
        assert!(!gatherables.ends_at_impact(lowercase_crc32("bushlarge")));
        assert!(!gatherables.ends_at_impact(lowercase_crc32("1624_0401_diskatumstart")));
        assert!(
            !Gatherables::build([gatherable_of("OreVeinOrichalcumSmall", Some("Mining"))])
                .ends_at_impact(lowercase_crc32("oreveinorichalcumsmall")),
            "a built set ends nothing at an impact unless told"
        );
    }

    /// A gatherable row with only the required columns and its
    /// `ResetGatherTimeOnEndInteraction` cell `reset` (absent for an empty cell).
    fn gatherable_row(id: &str, reset: Option<bool>) -> crate::generated::GatherableData {
        serde_json::from_value(serde_json::json!({
            "base_gather_time": 20.0,
            "gatherable_id": id,
            "max_respawn_rate": 300.0,
            "min_respawn_rate": 200.0,
            "reset_gather_time_on_end_interaction": reset,
        }))
        .expect("gatherable row")
    }

    #[test]
    fn a_gatherable_keeps_its_progress_unless_its_reset_cell_is_true() {
        // Build 25810808: the sun disk shield has 0, a loot crate 1, a tree an empty cell.
        let mut tables = Tables::default();
        tables.gatherable_data.push(crate::table::Table {
            source_path: "javelindata_gatherables.datasheet".to_owned(),
            unique_id: "Gatherables".to_owned(),
            rows: vec![
                gatherable_row("1624_0401_DiskAtumStart", Some(false)),
                gatherable_row("LootLargeT3", Some(true)),
                gatherable_row("TreeHardwoodMedium", None),
            ],
        });
        let gatherables = Gatherables::from_tables(&tables);
        assert!(gatherables.keeps_progress(lowercase_crc32("1624_0401_diskatumstart")));
        assert!(!gatherables.keeps_progress(lowercase_crc32("lootlarget3")));
        assert!(
            gatherables.keeps_progress(lowercase_crc32("treehardwoodmedium")),
            "an empty cell reads as false"
        );
        assert!(
            !Gatherables::build([gatherable_of("TreeHardwoodMedium", Some("Logging"))])
                .keeps_progress(lowercase_crc32("treehardwoodmedium")),
            "a built set keeps nothing unless told"
        );
    }

    #[test]
    fn a_detection_sphere_is_found_by_its_gatherable_and_an_empty_one_is_left_out() {
        /// `94_BeastTorch`'s variant radius in build 25810808.
        const TORCH_RADIUS_M: f32 = 9.0;
        let spheres = DetectionSpheres::build([
            ("94_BeastTorch".to_owned(), TORCH_RADIUS_M),
            ("94_BeastTorch".to_owned(), 1.0),
            ("94_BeastMural".to_owned(), 0.0),
        ]);
        assert_eq!(
            spheres.radius_of(lowercase_crc32("94_beasttorch")),
            Some(TORCH_RADIUS_M)
        );
        assert_eq!(spheres.radius_of(lowercase_crc32("94_beastmural")), None);
    }

    #[test]
    fn a_gather_rule_asks_for_a_rank_or_an_item() {
        let rules = GatherRules::build([
            (
                "0402_GruelBarrel".to_owned(),
                GatherRule {
                    required_rank: 0,
                    required_item: Some(("0402_0401_BileSoakedMeat".to_owned(), 1)),
                    ffa_flag_required: false,
                },
            ),
            ("FlintSmall".to_owned(), GatherRule::default()),
            (
                "Cursed10ws_HempT1".to_owned(),
                GatherRule {
                    ffa_flag_required: true,
                    ..GatherRule::default()
                },
            ),
        ]);
        assert_eq!(
            rules.of(lowercase_crc32("0402_gruelbarrel")).required_item,
            Some(("0402_0401_BileSoakedMeat".to_owned(), 1))
        );
        assert!(
            rules
                .of(lowercase_crc32("cursed10ws_hempt1"))
                .ffa_flag_required,
            "a rule of the flag alone is kept"
        );
        assert_eq!(
            rules.of(lowercase_crc32("FlintSmall")),
            GatherRule::default()
        );
    }

    #[test]
    fn a_tool_gather_asks_for_no_tracking_item() {
        assert_eq!(
            required_item_of(
                Some("Catacombs_ExtractionInitiation_Tracking"),
                0,
                Some(TOOL_REQUIRED)
            ),
            None
        );
        assert_eq!(
            required_item_of(Some("SprigganKey"), 0, Some("ItemRequired")),
            Some(("SprigganKey".to_owned(), 1))
        );
        assert_eq!(
            required_item_of(
                Some("1105_0202_MedallionCofferKey"),
                2,
                Some("NoToolNecessary")
            ),
            Some(("1105_0202_MedallionCofferKey".to_owned(), 2))
        );
        assert_eq!(required_item_of(Some(""), 1, None), None);
    }

    #[test]
    fn a_cyclic_gatherable_names_the_state_of_each_gatherable() {
        // Client rows: the staff ritual shows one gatherable per state, a puzzle stone one
        // gatherable in all four.
        let cyclic = CyclicGatherables::build([
            (
                "Cyclic_09A_M13_ArcaneRitual".to_owned(),
                vec![
                    Some("09A_M13_ArcaneRitual_0".to_owned()),
                    Some("09A_M13_ArcaneRitual_1".to_owned()),
                    Some("09A_M13_ArcaneRitual_2".to_owned()),
                ],
            ),
            (
                "Cyclic_99C_MSQ_puzzle1_stone1".to_owned(),
                vec![Some("Cyclic_99C_MSQ_puzzle1_stone1".to_owned()); 4],
            ),
            ("Cyclic_13_Summer_Carpenter".to_owned(), vec![None, None]),
        ]);
        assert_eq!(
            cyclic.of(lowercase_crc32("09a_m13_arcaneritual_1")),
            [CyclicState {
                cyclic: "Cyclic_09A_M13_ArcaneRitual".to_owned(),
                state: Some(1),
                states: 3,
            }]
        );
        assert_eq!(
            cyclic.of(lowercase_crc32("cyclic_99c_msq_puzzle1_stone1")),
            [CyclicState {
                cyclic: "Cyclic_99C_MSQ_puzzle1_stone1".to_owned(),
                state: None,
                states: 4,
            }]
        );
        assert!(
            cyclic
                .of(lowercase_crc32("13_summer_carpenter1"))
                .is_empty()
        );
        assert_eq!(
            cyclic.gatherables_of("cyclic_09a_m13_arcaneritual"),
            [
                "09A_M13_ArcaneRitual_0",
                "09A_M13_ArcaneRitual_1",
                "09A_M13_ArcaneRitual_2"
            ],
            "in state order, any case"
        );
        assert_eq!(
            cyclic.gatherables_of("Cyclic_99C_MSQ_puzzle1_stone1"),
            ["Cyclic_99C_MSQ_puzzle1_stone1"],
            "a stone's one gatherable once"
        );
        assert!(
            cyclic
                .gatherables_of("Cyclic_13_Summer_Carpenter")
                .is_empty()
        );
    }

    #[test]
    fn a_tools_efficiency_follows_its_gear_score() {
        // Retail rows of `1hSkinningKnifeT1` (2 to 2) and `2hPickT2` (2 to 3.5).
        let tools = ToolEfficiencies::build([
            (
                "1hSkinningKnifeT1".to_owned(),
                ToolEfficiency {
                    efficiency: (2.0, 2.0),
                    gear_score: (100, 100),
                },
            ),
            (
                "PickaxeT2".to_owned(),
                ToolEfficiency {
                    efficiency: (2.0, 3.5),
                    gear_score: (100, 200),
                },
            ),
        ]);
        let knife = tools.of("1hskinningknifet1").expect("knife");
        assert!((knife.at(100) - 2.0).abs() < f64::EPSILON);
        let pick = tools.of("PickaxeT2").expect("pick");
        assert!((pick.at(100) - 2.0).abs() < f64::EPSILON);
        assert!((pick.at(150) - 2.75).abs() < f64::EPSILON);
        assert!((pick.at(500) - 3.5).abs() < f64::EPSILON, "above the range");
        assert!(tools.of("WoodT1").is_none());
    }

    fn variant(id: &str, gatherable: &str, name: &str, table: &str) -> CrateVariant {
        CrateVariant {
            variant_id: id.to_owned(),
            gatherable: gatherable.to_owned(),
            name: name.to_owned(),
            table: table.to_owned(),
        }
    }

    /// The retail start-beach armour chest: its capital, and the facet entity of the retail
    /// request (ledger newchar-retail-2026-09-18, 1792696522177: raw id `1b3c94a8bff4b7dc...`).
    const BEACH_CHEST_GUID: &str = "aabcf082-9526-2edf-760b-043d3db212c4";
    const BEACH_CHEST_FACET: u64 = 0xdcb7_f4bf_a894_3c1b;
    const ARMOR_CHEST_NAME: &str = "@LootContainer_ArmorChestBeach_DisplayName";
    const SUPPLIES_NAME: &str = "@LootContainer_SuppliesSmall_DisplayName";
    /// A crate a watchtower's spawner places (spawned slice id; the data lowercases the
    /// variation name).
    const OUTPOST_CRATE: u64 = 0x5838_b791_0785_61b7;

    fn crates() -> CrateLoot {
        // Retail variation rows: two variants share LootLargeT1 and the chest name.
        CrateLoot::build(
            vec![
                variant(
                    "WeaponsChest_StarterBeach_1",
                    "LootLargeT1",
                    ARMOR_CHEST_NAME,
                    "BeachChestMB1",
                ),
                variant(
                    "WeaponsChest_StarterBeach_2",
                    "LootLargeT1",
                    ARMOR_CHEST_NAME,
                    "BeachChestMB2",
                ),
                variant(
                    "Abandoned_T1_S_Outpost",
                    "LootMediumT1_Outpost",
                    SUPPLIES_NAME,
                    "ContainerLootSmallLeveled",
                ),
            ],
            [
                (BEACH_CHEST_GUID, "WeaponsChest_StarterBeach_1"),
                ("not-a-guid", "WeaponsChest_StarterBeach_2"),
                ("00000000-0000-0000-0000-000000000001", "NotAVariant"),
            ],
            [(OUTPOST_CRATE, "abandoned_t1_s_outpost")],
        )
    }

    #[test]
    fn a_placed_crate_takes_the_table_of_its_capitals_variant() {
        let crates = crates();
        let chest = lowercase_crc32("LootLargeT1");
        assert_eq!(
            crates.table(BEACH_CHEST_FACET, chest, ARMOR_CHEST_NAME),
            Some("BeachChestMB1")
        );
        assert_eq!(
            crates.table(BEACH_CHEST_FACET | FACET_FREE_BITS, chest, ARMOR_CHEST_NAME),
            Some("BeachChestMB1"),
            "the low 3 bits are free"
        );
        assert_eq!(
            crates.table(BEACH_CHEST_FACET + 8, chest, ARMOR_CHEST_NAME),
            None,
            "no capital, and two variants share the gatherable and name: Unknown"
        );
        assert_eq!(
            crates.table(BEACH_CHEST_FACET, chest, SUPPLIES_NAME),
            None,
            "a request whose name is not its capital's variant's"
        );
    }

    #[test]
    fn a_placed_or_spawned_object_of_an_instanced_slice_has_instanced_gathers() {
        const SPAWNED_WELL: u64 = 0x1234_5678_9abc_def0;
        /// `master_lootcontainer`: `InstancedLootType::POILoot`, `m_aoiRadius` 80 m.
        const CHEST: InstancedObject = InstancedObject {
            loot_type: 0,
            aoi_radius_m: Some(80.0),
        };
        /// `master_quest_instanced`: `InstancedLootType::Quest`, `m_aoiRadius` 100 m.
        const WELL: InstancedObject = InstancedObject {
            loot_type: 4,
            aoi_radius_m: Some(100.0),
        };
        let instanced = InstancedGathers::build(
            [(BEACH_CHEST_GUID, CHEST), ("not a guid", CHEST)],
            [(SPAWNED_WELL, WELL)],
        );
        assert!(instanced.instanced(BEACH_CHEST_FACET));
        assert_eq!(instanced.of(BEACH_CHEST_FACET), Some(CHEST));
        assert_eq!(
            instanced.of(SPAWNED_WELL),
            Some(WELL),
            "its own slice's values"
        );
        assert!(
            instanced.instanced(BEACH_CHEST_FACET | FACET_FREE_BITS),
            "the low 3 bits are free"
        );
        assert!(instanced.instanced(SPAWNED_WELL | FACET_FREE_BITS));
        assert!(
            !instanced.instanced(BEACH_CHEST_FACET + 8),
            "another object is shared"
        );
        assert_eq!(instanced.of(BEACH_CHEST_FACET + 8), None);
    }

    #[test]
    fn a_group_gatherable_needs_its_num_required_to_gather() {
        // Build 25810808: the Restless Shores monolith needs 3, a tree none, a quest object 1.
        let row = |id: &str, needed: Option<i64>| {
            let mut row = gatherable_row(id, None);
            row.num_required_to_gather = needed;
            row
        };
        let mut tables = Tables::default();
        tables.gatherable_data.push(crate::table::Table {
            source_path: "javelindata_gatherables.datasheet".to_owned(),
            unique_id: "Gatherables".to_owned(),
            rows: vec![
                row("DungeonRestlessShores_MinorMonolith", Some(3)),
                row("TreeHardwoodMedium", None),
                row("99B_MSQ_04_OrePiles", Some(1)),
            ],
        });
        let gatherables = Gatherables::from_tables(&tables);
        assert_eq!(
            gatherables.gatherers_needed(lowercase_crc32("dungeonrestlessshores_minormonolith")),
            3
        );
        assert_eq!(
            gatherables.gatherers_needed(lowercase_crc32("treehardwoodmedium")),
            ONE_GATHERER
        );
        assert_eq!(
            gatherables.gatherers_needed(lowercase_crc32("99b_msq_04_orepiles")),
            ONE_GATHERER
        );
    }

    #[test]
    fn a_spawned_crate_takes_the_table_of_its_spawners_variant() {
        let crates = crates();
        let outpost = lowercase_crc32("LootMediumT1_Outpost");
        assert_eq!(
            crates.table(OUTPOST_CRATE, outpost, SUPPLIES_NAME),
            Some("ContainerLootSmallLeveled"),
            "the variation name matches in any case"
        );
    }

    #[test]
    fn a_crate_without_a_capital_takes_its_only_variants_table() {
        let crates = crates();
        let outpost = lowercase_crc32("LootMediumT1_Outpost");
        assert_eq!(
            crates.table(0, outpost, SUPPLIES_NAME),
            Some("ContainerLootSmallLeveled")
        );
        assert_eq!(crates.table(0, outpost, ARMOR_CHEST_NAME), None);
        assert_eq!(
            capital_key(BEACH_CHEST_GUID),
            Some(BEACH_CHEST_FACET & !FACET_FREE_BITS)
        );
        assert_eq!(capital_key("aabcf082"), None);
    }

    /// An expedition's chest has no capital and a name no variant has: its gatherable's usual
    /// variant table; a tie takes the first table by name, and a gatherable no variant names
    /// has none.
    #[test]
    fn a_crate_of_an_unknown_variant_takes_its_gatherables_usual_table() {
        let crates = CrateLoot::build(
            vec![
                variant(
                    "Abandoned_T3_L",
                    "LootLargeT3",
                    SUPPLIES_NAME,
                    "ContainerLootLarge",
                ),
                variant(
                    "Military_T3_L",
                    "LootLargeT3",
                    SUPPLIES_NAME,
                    "ContainerLootLarge",
                ),
                variant(
                    "Alchemy_T3_L",
                    "LootLargeT3",
                    SUPPLIES_NAME,
                    "ContainerLootAlchemyLarge",
                ),
                variant("Beach_1", "LootLargeT1", ARMOR_CHEST_NAME, "BeachChestMB2"),
                variant("Beach_2", "LootLargeT1", ARMOR_CHEST_NAME, "BeachChestMB1"),
            ],
            std::iter::empty(),
            std::iter::empty(),
        );
        assert_eq!(
            crates.usual_table(lowercase_crc32("LootLargeT3")),
            Some("ContainerLootLarge")
        );
        assert_eq!(
            crates.usual_table(lowercase_crc32("LootLargeT1")),
            Some("BeachChestMB1"),
            "a tie: the first by name"
        );
        assert_eq!(crates.usual_table(lowercase_crc32("LootSmallT9")), None);
    }
}

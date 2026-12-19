// SPDX-License-Identifier: AGPL-3.0-or-later
//! `sim quest-walk`: plays every quest of the level with a test character of its own, in a
//! world with no database and no bus, and writes a Markdown report: the quests that end, and
//! for each other one the step it stopped at and why ([`crate::world::QuestWalk`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use nw_bus::{BusId, SimSlot};
use nw_common::logging::init_logging;
use nw_content::Tables;
use nw_content::client_build::load_client_build;
use nw_content::layout::ContentLayout;
use nw_formats::objectstream::lowercase_crc32;
use nw_sim_core::Position;
use nw_world::WorldFile;
use nw_world::records::VitalsSpawn;

use crate::config::{SimConfig, load_sim_config};
use crate::login::WorldIds;
use crate::player_content::PlayerContent;
use crate::run::{LoadedLevel, RunError, load_level, world_parts};
use crate::world::{Outcome, QuestGuide, QuestWalk, SimWorld};

/// The gateway the walk characters' connections name.
const WALK_GATEWAY: &str = "quest-walk";
/// The sim id of the walk's world.
const WALK_SIM: &str = "quest-walk";
/// The world time the walk starts at.
pub(crate) const START_MS: u64 = 10_000;
/// The quests between two progress lines.
const PROGRESS_EVERY: usize = 100;
/// The log filter of the walk: the world's own lines stay quiet.
const WALK_LOG_FILTER: &str = "warn";

/// Plays the quests of the level of the sim configuration at `config_path` (all, or those whose
/// id starts with `only`, any case) and writes the report to `report_path`.
///
/// # Errors
///
/// Returns [`RunError`] when the configuration, the level data or the bundle cannot be read,
/// or the report cannot be written.
pub fn walk(config_path: &Path, report_path: &Path, only: Option<&str>) -> Result<(), RunError> {
    let config = load_sim_config(config_path)?;
    let _log_flush = init_logging(WALK_LOG_FILTER)?;
    let content_dir = nw_content::layout::content_dir();
    let level = load_level(&config, &content_dir)?;
    let gateway = BusId::try_from(WALK_GATEWAY.to_owned()).map_err(RunError::WalkId)?;
    let guide = QuestGuide {
        instance_spawns: instance_spawns(&config, &level, &content_dir)?,
        ..level.content.quest_guide.clone()
    };
    let mut world = offline_world(&config, &level)?;
    let lower_only = only.map(str::to_lowercase);
    let quests: Vec<(String, String)> = level
        .content
        .quests
        .listing()
        .into_iter()
        .filter(|(id, _)| {
            lower_only
                .as_deref()
                .is_none_or(|only| id.to_lowercase().starts_with(only))
        })
        .collect();
    let mut now_ms = START_MS;
    let mut walks = Vec::with_capacity(quests.len());
    for (index, (quest, kind)) in quests.iter().enumerate() {
        let number = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        walks.push((
            kind.clone(),
            world.walk_quest(&guide, &gateway, number, quest, &mut now_ms),
        ));
        if (index + 1) % PROGRESS_EVERY == 0 {
            eprintln!("walked {} of {} quests", index + 1, quests.len());
        }
    }
    std::fs::write(report_path, report(&config.level, &walks)).map_err(RunError::Report)?;
    eprintln!(
        "walked {} quests; report in {}",
        walks.len(),
        report_path.display()
    );
    Ok(())
}

/// The vitals spawns of the level of each instance game mode of `level`'s content, by lowercase
/// `GameModeID`: a kill step of a game mode is checked against them. A game mode whose level
/// content folder `content_dir` does not hold has no entry.
fn instance_spawns(
    config: &SimConfig,
    level: &LoadedLevel,
    content_dir: &Path,
) -> Result<HashMap<String, Vec<VitalsSpawn>>, RunError> {
    let build = load_client_build(&config.client_build_config).map_err(RunError::ClientBuild)?;
    let layout = ContentLayout::open(content_dir, &build)?;
    let mut by_folder: HashMap<&str, Vec<VitalsSpawn>> = HashMap::new();
    by_folder.insert(
        config.level.as_str(),
        level.content.quest_guide.all_spawns.clone(),
    );
    let mut spawns = HashMap::new();
    for mode in level.content.instances.modes() {
        let folder = mode.map.folder.as_str();
        if !by_folder.contains_key(folder) {
            match WorldFile::load(&layout, folder) {
                Ok(world_file) => {
                    by_folder.insert(folder, world_file.vitals);
                }
                Err(error) => {
                    tracing::warn!(game_mode = %mode.id, level = folder, %error, "no world file of the game mode's level");
                    continue;
                }
            }
        }
        if let Some(vitals) = by_folder.get(folder) {
            spawns.insert(mode.id.to_lowercase(), vitals.clone());
        }
    }
    Ok(spawns)
}

/// A world of `level` under `config` that runs offline: a sim of its own, with no database and
/// no bus (the quest walk's).
pub(crate) fn offline_world(config: &SimConfig, level: &LoadedLevel) -> Result<SimWorld, RunError> {
    let (settings, combat, spawn_ai) = world_parts(config, level)?;
    let me = SimSlot {
        id: BusId::try_from(WALK_SIM.to_owned()).map_err(RunError::WalkId)?,
        generation: START_MS,
    };
    let mut world = SimWorld::new(
        settings,
        WorldIds::random(START_MS).map_err(RunError::WorldIds)?,
        level.ground.clone(),
        me,
        combat,
        Arc::clone(&level.content),
    );
    world.set_mob_ai(spawn_ai);
    world.set_mob_ground(level.mob_ground.clone());
    world.set_design(&level.design);
    Ok(world)
}

/// The NPCs of the level's swap capitals, by the CRC-32 of the lowercase NPC id, with their
/// places: a capital whose variant is a `VariationData` row that names an `NPCId` (the
/// `masternpc_swap_defaulthidden` capital of variant `09a_Trahern_LC` at 8476 1143 235, which
/// the level's NPC records leave out; its quest step `09A_M14_TalkToTrahern3` names 8481 1145).
fn swap_npc_places<'a>(
    capitals: &[nw_world::records::Capital],
    npc_variants: impl Iterator<Item = (&'a str, &'a str)>,
) -> Vec<(u32, [f32; 3])> {
    let npc_of_variant: HashMap<String, &str> = npc_variants
        .filter(|(_, npc)| !npc.is_empty())
        .map(|(variant, npc)| (variant.to_lowercase(), npc))
        .collect();
    capitals
        .iter()
        .filter_map(|capital| {
            let variant = capital.variant_name.as_deref()?.to_lowercase();
            let npc = npc_of_variant.get(&variant)?;
            Some((lowercase_crc32(npc), capital.position))
        })
        .collect()
}

/// What level `world_file` holds that the quests of `content` need: the NPC and territory
/// places, the quest givers and topic holders of `tables`, and what gives each achievement.
pub fn quest_guide(world_file: &WorldFile, tables: &Tables, content: &PlayerContent) -> QuestGuide {
    let at = |position: [f32; 3]| Position {
        x: position[0],
        y: position[1],
        z: position[2],
    };
    let mut npcs = HashMap::new();
    for npc in &world_file.npcs {
        npcs.entry(npc.npc_id).or_insert_with(|| at(npc.position));
    }
    let npc_variants = tables
        .variation_data
        .iter()
        .flat_map(|table| &table.rows)
        .filter_map(|row| Some((row.variant_id.as_deref()?, row.npc_id.as_deref()?)));
    for (npc_id, position) in swap_npc_places(&world_file.capitals, npc_variants) {
        npcs.entry(npc_id).or_insert_with(|| at(position));
    }
    let mut territory_spots = HashMap::new();
    let records = world_file
        .npcs
        .iter()
        .map(|npc| (npc.position, &npc.territory_ids))
        .chain(
            world_file
                .vitals
                .iter()
                .map(|spawn| (spawn.position, &spawn.territory_ids)),
        )
        .chain(
            world_file
                .gatherables
                .iter()
                .map(|point| (point.position, &point.territory_ids)),
        )
        .chain(
            world_file
                .landmarks
                .iter()
                .map(|landmark| (landmark.position, &landmark.territory_ids)),
        );
    for (position, territories) in records {
        for territory in territories {
            territory_spots
                .entry(*territory)
                .or_insert_with(|| at(position));
        }
    }
    let states: HashMap<String, Vec<String>> = tables
        .conversation_state_data
        .iter()
        .flat_map(|table| &table.rows)
        .filter_map(|row| {
            let id = row.conversation_state_id.clone()?;
            let offered = [
                &row.linear_objective_id1,
                &row.linear_objective_id2,
                &row.linear_objective_id3,
                &row.linear_objective_id4,
                &row.linear_objective_id5,
                &row.linear_objective_id6,
                &row.linear_objective_id7,
                &row.linear_objective_id8,
                &row.linear_objective_id9,
                &row.linear_objective_id10,
            ]
            .into_iter()
            .flatten()
            .filter(|objective| !objective.is_empty())
            .map(|objective| objective.to_lowercase())
            .collect();
            Some((id.to_lowercase(), offered))
        })
        .collect();
    // The topics a conversation state offers (`12_Moira_01`: `12A_MSQ_10_ConfrontLochnir_
    // TalkMoira` while that task is active): an NPC with the state holds them as well as its own.
    let state_topics: HashMap<String, Vec<&str>> = tables
        .conversation_state_data
        .iter()
        .flat_map(|table| &table.rows)
        .filter_map(|row| {
            let id = row.conversation_state_id.as_ref()?;
            let topics = [
                &row.topic_id1,
                &row.topic_id2,
                &row.topic_id3,
                &row.topic_id4,
                &row.topic_id5,
                &row.topic_id6,
                &row.topic_id7,
                &row.topic_id8,
                &row.topic_id9,
                &row.topic_id10,
            ]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .filter(|topic| !topic.is_empty())
            .collect();
            Some((id.to_lowercase(), topics))
        })
        .collect();
    let mut givers: HashMap<String, Vec<String>> = HashMap::new();
    for row in tables.npc_data.iter().flat_map(|table| &table.rows) {
        for state in row.conversation_state_id.values() {
            for quest in states.get(&state.to_lowercase()).into_iter().flatten() {
                let npcs = givers.entry(quest.clone()).or_default();
                if !npcs.contains(&row.npc_id) {
                    npcs.push(row.npc_id.clone());
                }
            }
        }
    }
    let topic_npcs = topic_holders(
        tables
            .npc_data
            .iter()
            .flat_map(|table| &table.rows)
            .map(|row| {
                let own = [
                    &row.topic_id1,
                    &row.topic_id2,
                    &row.topic_id3,
                    &row.topic_id4,
                    &row.topic_id5,
                    &row.topic_id6,
                    &row.topic_id7,
                    &row.topic_id8,
                    &row.topic_id9,
                    &row.topic_id10,
                ]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect();
                let held_states = row
                    .conversation_state_id
                    .values()
                    .map(String::as_str)
                    .collect();
                (row.npc_id.as_str(), own, held_states)
            }),
        &state_topics,
    );
    let mut achievement_sources = HashMap::new();
    let mut success_events = HashSet::new();
    for (id, _) in content.quests.listing() {
        let Some(def) = content.quests.quest(&id) else {
            continue;
        };
        if let Some(event) = &def.success_event {
            success_events.insert(event.to_lowercase());
        }
        if let Some(achievement) = &def.achievement {
            achievement_sources
                .entry(achievement.to_lowercase())
                .or_insert_with(|| format!("the end of quest {id}"));
        }
        for achievement in def.tree.unlocks() {
            achievement_sources
                .entry(achievement.to_lowercase())
                .or_insert_with(|| format!("a step of quest {id}"));
        }
    }
    let start = world_file
        .npcs
        .first()
        .map_or_else(|| at([0.0; 3]), |npc| at(npc.position));
    QuestGuide {
        npcs,
        territory_spots,
        givers,
        topic_npcs,
        achievement_sources,
        success_events,
        all_spawns: world_file.vitals.clone(),
        instance_spawns: HashMap::new(),
        start,
    }
}

/// The title of each outcome's section.
/// The NPCs that hold each conversation topic, by the CRC-32 of its lowercase id: the topics
/// of each NPC's own row (`TopicId1`-`10`) and those of each conversation state it has
/// (`state_topics`, by lowercase state id; `12_MB_Moira_01` holds
/// `12A_MSQ_10_ConfrontLochnir_TalkMoira` through its state `12_Moira_01`). `npcs` gives each
/// NPC id with its own topics and its states.
fn topic_holders<'a>(
    npcs: impl IntoIterator<Item = (&'a str, Vec<&'a str>, Vec<&'a str>)>,
    state_topics: &HashMap<String, Vec<&str>>,
) -> HashMap<u32, Vec<String>> {
    let mut holders: HashMap<u32, Vec<String>> = HashMap::new();
    for (npc, own, held_states) in npcs {
        let from_states = held_states
            .iter()
            .flat_map(|state| {
                state_topics
                    .get(&state.to_lowercase())
                    .into_iter()
                    .flatten()
            })
            .copied();
        for topic in own
            .into_iter()
            .chain(from_states)
            .filter(|topic| !topic.is_empty())
        {
            let held = holders.entry(lowercase_crc32(topic)).or_default();
            if !held.iter().any(|known| known == npc) {
                held.push(npc.to_owned());
            }
        }
    }
    holders
}

fn outcome_title(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Completed => "Completed",
        Outcome::Broken => "Broken: a step cannot end on this server",
        Outcome::NeedsLook => "Needs a look: the walk cannot tell whether the step can end",
        Outcome::NotWalked => "Not walked: a step needs a flow the walk does not play",
        Outcome::NotStarted => "Not started",
        Outcome::NotOffered => {
            "Not offered: a step of a board mission cannot end, and no mission row or NPC gives it to a player"
        }
    }
}

/// A Markdown table cell of `text`.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

/// The report of `walks` (each quest's `Type` and walk) on level `level`.
fn report(level: &str, walks: &[(String, QuestWalk)]) -> String {
    let mut by_outcome: BTreeMap<Outcome, Vec<&(String, QuestWalk)>> = BTreeMap::new();
    for walk in walks {
        by_outcome.entry(walk.1.outcome).or_default().push(walk);
    }
    let mut by_kind: BTreeMap<&str, BTreeMap<Outcome, usize>> = BTreeMap::new();
    for (kind, walk) in walks {
        *by_kind
            .entry(kind.as_str())
            .or_default()
            .entry(walk.outcome)
            .or_default() += 1;
    }
    let mut text = String::new();
    let _ = writeln!(text, "# Quest walk of level {level}\n");
    let _ = writeln!(
        text,
        "A test character took each quest, played its steps and turned it in. Talks, accepts, \
         topics, cinematics, screens, faction picks and turn-ins went through the client calls, \
         and the server set its areas from its place. Kills, gathers, crafts, catches and the like went in as the game \
         event the server makes of them, after a check that the level has the mob, the item \
         source, the recipe or the place. The character is at the top level, and it was given \
         the achievements a quest requires.\n"
    );
    let _ = writeln!(text, "| Outcome | Quests |\n|---|---|");
    for (outcome, list) in &by_outcome {
        let _ = writeln!(text, "| {} | {} |", outcome_title(*outcome), list.len());
    }
    let _ = writeln!(text, "| Total | {} |\n", walks.len());
    let _ = writeln!(
        text,
        "## By quest type\n\n| Type | Completed | Broken | Needs a look | Not walked | Not started | Not offered |\n|---|---|---|---|---|---|---|"
    );
    for (kind, counts) in &by_kind {
        let count = |outcome| counts.get(&outcome).copied().unwrap_or_default();
        let _ = writeln!(
            text,
            "| {} | {} | {} | {} | {} | {} | {} |",
            cell(if kind.is_empty() { "(none)" } else { kind }),
            count(Outcome::Completed),
            count(Outcome::Broken),
            count(Outcome::NeedsLook),
            count(Outcome::NotWalked),
            count(Outcome::NotStarted),
            count(Outcome::NotOffered)
        );
    }
    for (outcome, list) in &by_outcome {
        let _ = writeln!(text, "\n## {}\n", outcome_title(*outcome));
        let _ = writeln!(text, "| Quest | Type | Stop | Notes |\n|---|---|---|---|");
        for (kind, walk) in list {
            let _ = writeln!(
                text,
                "| {} | {} | {} | {} |",
                cell(&walk.quest),
                cell(kind),
                cell(walk.stop.as_deref().unwrap_or_default()),
                cell(&walk.notes.join("; "))
            );
        }
    }
    text
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The open world level of the committed sim config and a walk world on it: the content of
    /// the repository's content folder as a live sim loads it. `name` names the test's edge
    /// config folder.
    #[cfg(feature = "local-data")]
    pub(crate) fn retail_world(name: &str) -> (Arc<LoadedLevel>, SimWorld) {
        let (_, level, world) = retail_config_and_world(name);
        (level, world)
    }

    /// [`retail_world`] with the sim config it was loaded with. The level is read once per test
    /// program and shared by its tests (every test loads it with the committed config): each
    /// test read it for itself, and side by side they took all the memory of the host.
    #[cfg(feature = "local-data")]
    pub(crate) fn retail_config_and_world(name: &str) -> (SimConfig, Arc<LoadedLevel>, SimWorld) {
        static LEVEL: std::sync::OnceLock<Arc<LoadedLevel>> = std::sync::OnceLock::new();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut config = load_sim_config(&repo.join("config/sim.toml")).expect("config");
        config.client_build_config = repo.join(&config.client_build_config);
        // The edge config names its config set folder from the repository root, and a test runs
        // in the crate folder: a copy names the folder in full.
        let folder = std::env::temp_dir().join(format!("sim-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).expect("folder");
        config.edge_config = crate::gameplay::tests::committed_edge_config(
            &folder,
            &crate::gameplay::tests::AS_COMMITTED,
        );
        let level = Arc::clone(LEVEL.get_or_init(|| {
            Arc::new(
                load_level(&config, nw_content::layout::repo_layout().content_dir())
                    .expect("level"),
            )
        }));
        let world = offline_world(&config, &level).expect("world");
        (config, level, world)
    }

    /// The quests of the 2026-12-11 recheck whose walk faults came from the walk, walked on the
    /// retail level as `quest-walk` walks them, each to its proven outcome (proof in
    /// `local-data/scratch-work/quest-recheck/groupG`): a faction rank quest stops at the
    /// handoff objective that has no row; a courier template no row gives is not offered; an
    /// artifact quest passes its craft step by the craft of its recipe and its equip step by
    /// the equip into its slot (its perk steps have faults of their own); the song sheet quest
    /// passes its
    /// achievement step by the sheet's salvage and stops at the bait no table of the data
    /// has; the mount tour ends by the reward box's salvage; a kill at the Empyrean Forge
    /// needs a run of its expedition; the altar puzzle ends by the altars' gathers.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_rechecked_quests_walk_to_their_proven_outcomes() {
        const ARTIFACT_PREFIX: &str = "objective_artifact_";
        const ARTIFACT_QUESTS: usize = 73;
        const NO_HANDOFF: &str = "which has no objective row";
        const NEEDS_RUN: &str = "needs a run of game mode DungeonGreatCleave01";
        const NO_BAIT: &str = "no source of BaitMaudlinbugT1";
        const ARTIFACT_CRAFT_STEP: &str = "Task_Craft_";
        const ARTIFACT_EQUIP_STEP: &str = "Task_Equip_";
        let wanted: [(&str, Outcome, Option<&str>); 13] = [
            ("9804_C_0001_RankUp", Outcome::Broken, Some(NO_HANDOFF)),
            ("9804_M_0001_RankUp", Outcome::Broken, Some(NO_HANDOFF)),
            ("9809_C_0001_RankUp", Outcome::Broken, Some(NO_HANDOFF)),
            ("9809_M_0001_RankUp", Outcome::Broken, Some(NO_HANDOFF)),
            ("M_delivery", Outcome::NotOffered, None),
            ("M_merchant_transport_item", Outcome::NotOffered, None),
            ("CM_merchant_transport_item", Outcome::NotOffered, None),
            ("13_Summer_02_Maudlinbugs", Outcome::Broken, Some(NO_BAIT)),
            ("EF_Tour_0", Outcome::Completed, None),
            ("FM_Raid_0314", Outcome::NotWalked, Some(NEEDS_RUN)),
            ("FM_C_Raid_0314", Outcome::NotWalked, Some(NEEDS_RUN)),
            ("FM_S_Raid_0314", Outcome::NotWalked, Some(NEEDS_RUN)),
            ("99G_MSQ_SM_AttackMentally", Outcome::Completed, None),
        ];
        let (config, level, mut world) = retail_config_and_world("rechecked-quests");
        let guide = QuestGuide {
            instance_spawns: instance_spawns(
                &config,
                &level,
                nw_content::layout::repo_layout().content_dir(),
            )
            .expect("instance spawns"),
            ..level.content.quest_guide.clone()
        };
        let artifacts: Vec<String> = level
            .content
            .quests
            .listing()
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| id.to_lowercase().starts_with(ARTIFACT_PREFIX))
            .collect();
        assert_eq!(artifacts.len(), ARTIFACT_QUESTS);
        let gateway = BusId::try_from(WALK_GATEWAY.to_owned()).expect("id");
        let mut now_ms = START_MS;
        let mut wrong = Vec::new();
        let mut number = 0;
        for (quest, outcome, stop) in wanted {
            number += 1;
            let walked = world.walk_quest(&guide, &gateway, number, quest, &mut now_ms);
            let stop_fits = stop.is_none_or(|stop| {
                walked
                    .stop
                    .as_deref()
                    .is_some_and(|said| said.contains(stop))
            });
            if walked.outcome != outcome || !stop_fits {
                wrong.push(format!("{walked:?}"));
            }
        }
        for quest in artifacts {
            number += 1;
            let walked = world.walk_quest(&guide, &gateway, number, &quest, &mut now_ms);
            println!(
                "{}\t{:?}\t{}",
                walked.quest,
                walked.outcome,
                walked.stop.as_deref().unwrap_or("")
            );
            let at_own_step = walked.stop.as_deref().is_some_and(|said| {
                said.contains(ARTIFACT_CRAFT_STEP) || said.contains(ARTIFACT_EQUIP_STEP)
            });
            if at_own_step {
                wrong.push(format!("{walked:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The Syndicate join chain, from the push quest at Aventus to the faction pick at Astrid,
    /// walks to its end on the retail level, quest by quest in chain order (the tasks of
    /// `javelindata_c98_objectivetasks`; no step is a fishing step). The wolf lure's own run
    /// is in [`crate::world::quest_walk`]'s open world test.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_syndicate_join_chain_walks_to_its_end() {
        const CHAIN: [&str; 6] = [
            "Vector_Faction_PushQuest",
            "FactionIntro_Syndicate_01",
            "FactionIntro_Syndicate_02",
            "FactionIntro_Syndicate_Vector",
            "FactionIntro_Syndicate_03",
            "FactionIntro_Syndicate_Recruitment",
        ];
        let (level, mut world) = retail_world("syndicate-chain");
        let guide = level.content.quest_guide.clone();
        let gateway = BusId::try_from(WALK_GATEWAY.to_owned()).expect("id");
        let mut now_ms = START_MS;
        let mut wrong = Vec::new();
        for (number, quest) in (1..).zip(CHAIN) {
            let walked = world.walk_quest(&guide, &gateway, number, quest, &mut now_ms);
            println!("{walked:?}");
            if walked.outcome != Outcome::Completed {
                wrong.push(format!("{walked:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_swap_capital_of_an_npc_variant_places_that_npc() {
        const NPC: &str = "09a_Trahern_LC";
        const PLACE: [f32; 3] = [8476.3, 1143.2, 235.2];
        let capitals = vec![
            nw_world::records::Capital {
                position: PLACE,
                slice_name: "slices/characters/mission/sliceswaps/masternpc_swap_defaulthidden"
                    .to_owned(),
                variant_name: Some(NPC.to_lowercase()),
                ..nw_world::records::Capital::default()
            },
            nw_world::records::Capital {
                variant_name: Some("Ancient_T3_M".to_owned()),
                ..nw_world::records::Capital::default()
            },
        ];
        assert_eq!(
            swap_npc_places(&capitals, [(NPC, NPC), ("09a_Trahern_SE", "")].into_iter()),
            [(lowercase_crc32(NPC), PLACE)],
            "the capital of an NPC variant places the NPC; a row with no NPC places none"
        );
    }

    /// The plaque of `99A_MSQ_01_LearnSoulwardens` (step `Investigate_Plaque_01`) unlocks the
    /// achievement its `LoreData` row names, which is no `Lore_unlock_` and its title, and it
    /// lies on the open world level.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_soulwarden_plaque_unlocks_the_achievement_of_its_row() {
        const PLAQUE_ACHIEVEMENT: &str = "Lore_unlock_99A_MSQ_SoulwardenIntro_01_01";
        const PLAQUE_TITLE: &str = "99A_MSQ_SoulwardenIntro_Title_01_01";
        let (level, _) = retail_world("soulwarden-plaque");
        let note = level
            .content
            .lore_notes
            .unlocking(PLAQUE_ACHIEVEMENT)
            .expect("the plaque");
        assert_eq!(note.title, PLAQUE_TITLE);
        assert!(
            level.content.lore_points.first(note.id).is_some(),
            "on the level"
        );
    }

    fn walked(quest: &str, outcome: Outcome, stop: Option<&str>) -> QuestWalk {
        QuestWalk {
            quest: quest.to_owned(),
            outcome,
            stop: stop.map(str::to_owned),
            notes: vec!["a | note".to_owned()],
        }
    }

    /// The Monarch's Bluffs main story from `Fragments of Truth` (`12A_MSQ_09`, after `A Most
    /// Mysterious Tablet`) to its end, in the retail order of the `12a_msq_09` to `12a_msq_26`
    /// captures: each quest is taken, played and turned in; every talk and topic step finds its
    /// NPC in the open world. `12A_MSQ_24_DefeatGawain` needs a run of the `QuestGawain` story
    /// instance, which the walk does not play.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_monarchs_bluffs_story_from_fragments_of_truth_walks_to_its_end() {
        const CHAIN: [&str; 16] = [
            "12A_MSQ_09_ReturnRegent",
            "12A_MSQ_10_ConfrontLochnir",
            "12A_MSQ_12_CampTutorial",
            "12A_MSQ_13_StormBeach",
            "12A_MSQ_15_DefeatNavigator",
            "12A_MSQ_16_FastTravel",
            "12A_MSQ_17_LochnirsNotes",
            "12A_MSQ_18_InspectStatue",
            "12A_MSQ_19_MeetPercilla",
            "12A_MSQ_20_CollectCrown",
            "12A_MSQ_21_FindGrace",
            "12A_MSQ_22_DestroyShrine",
            "12A_MSQ_23_ToTower",
            "12A_MSQ_24_DefeatGawain",
            "12A_MSQ_25_CrownRegent",
            "12A_MSQ_26_ToYonas",
        ];
        const STORY_INSTANCE_QUEST: &str = "12A_MSQ_24_DefeatGawain";
        const NPC_FAULTS: [&str; 2] = ["no NPC holds its topic", "not in the open world"];
        let (level, mut world) = retail_world("quest-walk");
        let gateway = BusId::try_from(WALK_GATEWAY.to_owned()).expect("id");
        let mut now_ms = START_MS;
        for (number, quest) in (1..).zip(CHAIN) {
            let walked = world.walk_quest(
                &level.content.quest_guide,
                &gateway,
                number,
                quest,
                &mut now_ms,
            );
            let wanted = if quest == STORY_INSTANCE_QUEST {
                Outcome::NotWalked
            } else {
                Outcome::Completed
            };
            assert_eq!(walked.outcome, wanted, "{walked:?}");
            assert!(
                !walked
                    .notes
                    .iter()
                    .any(|note| NPC_FAULTS.iter().any(|fault| note.contains(fault))),
                "{walked:?}"
            );
        }
    }

    #[test]
    fn an_npc_holds_its_own_topics_and_those_of_its_conversation_states() {
        // Retail `12_MB_Moira_01` offers `12A_MSQ_10_ConfrontLochnir_TalkMoira` only through
        // its state `12_Moira_01`.
        const MOIRA: &str = "12_MB_Moira_01";
        const TALK: &str = "12A_MSQ_10_ConfrontLochnir_TalkMoira";
        const OWN: &str = "Own_Topic";
        let state_topics = HashMap::from([("12_moira_01".to_owned(), vec![TALK, ""])]);
        let holders = topic_holders(
            [
                (MOIRA, vec![OWN], vec!["12_Moira_01", "No_Such_State"]),
                (MOIRA, vec![TALK], Vec::new()),
            ],
            &state_topics,
        );
        assert_eq!(
            holders.get(&lowercase_crc32(TALK)),
            Some(&vec![MOIRA.to_owned()])
        );
        assert_eq!(
            holders.get(&lowercase_crc32(OWN)),
            Some(&vec![MOIRA.to_owned()])
        );
        assert_eq!(
            holders.len(),
            2,
            "an empty topic names nothing: {holders:?}"
        );
    }

    #[test]
    fn the_report_counts_each_outcome_and_lists_each_quest_with_its_stop() {
        let walks = vec![
            ("Journey".to_owned(), walked("A", Outcome::Completed, None)),
            (
                "Journey".to_owned(),
                walked("B", Outcome::Broken, Some("no mob that counts as Boar")),
            ),
            (
                "Mission".to_owned(),
                walked("C", Outcome::NotWalked, Some("needs a dungeon")),
            ),
        ];
        let text = report("newworld_vitaeeterna", &walks);
        assert!(text.contains("| Completed | 1 |"));
        assert!(text.contains("| Broken: a step cannot end on this server | 1 |"));
        assert!(text.contains("| Total | 3 |"));
        assert!(text.contains("| Journey | 1 | 1 | 0 | 0 | 0 |"));
        assert!(text.contains("| B | Journey | no mob that counts as Boar | a \\| note |"));
        assert!(text.contains("| C | Mission | needs a dungeon |"));
    }
}

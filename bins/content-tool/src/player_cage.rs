// SPDX-License-Identifier: AGPL-3.0-or-later
//! `player-cage`: builds the player grid table (`combat/player-cage.json`, read by
//! `nw_content::player_cage`) from the game paks and the content bundle: every action list of
//! `player.grid` in grid order with its alias map, the grid's aliases and its transition rules.
//!
//! Each list is built as the ability table builds a weapon ability list
//! ([`crate::player_abilities::list_of`]): its actions, and each entry of each fragment they play
//! that the list's tag states can pick. A weapon's list takes the tags of that weapon
//! ([`crate::player_abilities::possible_tags`]); a list with no `WeaponRequirements` (the
//! character's own actions: idle, nav, sprint, dodge, sheathe, ...) runs with every weapon and
//! none, so it takes the tags of every weapon stance and every tag an action of the grid sets.
//!
//! The table also takes the Mannequin tags of two tag sources of the lists
//! (`SetMannequinTagFromSource`, [`SourceTags`]): the gather action list sets the tag of the
//! gathering action (`InteractingGatherable`), the crafting station list the tag of the station
//! (`InteractingCraftingStation`).

use std::collections::{BTreeMap, BTreeSet};

use nw_content::emotes::EmoteTable;
use nw_content::generated::Tables;
use nw_content::player_attacks::stance_tags;
use nw_content::player_cage::{
    CageAction, CageList, FragmentRoot, GATHERABLE_SOURCE, INTERACTION_SOURCE, PlayerCage,
};
use nw_formats::mannequin::{
    ActionList, GridList, ReactionRow, StateActivity, StateCase, shared_conditions,
};
use nw_formats::mannequin_motion::BodyMotion;
use nw_formats::objectstream::{Element, lowercase_crc32};
use nw_sim_core::cage_runner::{JUMP_LANDED_FRAGMENTS, STRAFE_JUMP_LANDED_FRAGMENTS};

use crate::error::ToolError;
use crate::player_abilities::{AbilityRows, list_of, possible_tags, row_root, tags_set_in};
use crate::player_attacks::{
    AnimationSources, BundleRows, PLAYER_REACTION_TABLE, find_field, stream_root,
};
use crate::source::GameSource;

/// The gathering database: `GatheringData` (class registered at `FUN_14337a8c0`).
pub const GATHERING_DATABASE: &str = "sharedassets/genericassets/gathering/gatheringdatabase.gdb";
/// Its list of gathering actions (`GatheringAction`: `Name`, `Mannequin Tag`).
const GATHER_ACTIONS_FIELD: &str = "Gathering Actions";
const GATHER_ACTION_NAME_FIELD: &str = "Name";
const GATHER_ACTION_TAG_FIELD: &str = "Mannequin Tag";
/// The crafting station database: `CraftingStationDatabase` (`FUN_142e75dc0`).
pub const CRAFTING_STATIONS: &str = "sharedassets/genericassets/craftingstations.craftstationdb";
/// Its list of stations (`CraftingStationData`, `FUN_142e873a0`: `Name`, `CraftingTypes`,
/// `MannequinTag`, `AzothDiscountPercent`).
const STATIONS_FIELD: &str = "Crafting Stations";
const STATION_NAME_FIELD: &str = "Name";
const STATION_TAG_FIELD: &str = "MannequinTag";

/// The Mannequin tags of the tag sources `InteractingGatherable` and
/// `InteractingCraftingStation` (`TagSourceOptions`, `FUN_142b91030`), by gathering action name
/// and by station entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceTags {
    /// The tag of each gathering action ([`GATHERING_DATABASE`]).
    pub gather: BTreeMap<String, String>,
    /// The tag of each crafting station ([`CRAFTING_STATIONS`]).
    pub station: BTreeMap<String, String>,
}

/// The name and the tag of each row of list `list` in the object stream `root`: the rows with a
/// name and a tag that are not empty.
fn named_tags(root: &Element, list: &str, name: &str, tag: &str) -> BTreeMap<String, String> {
    let text = |row: &Element, field: &str| {
        row.child(lowercase_crc32(field))
            .and_then(|value| value.as_string().ok())
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    find_field(root, lowercase_crc32(list))
        .map(|rows| {
            rows.children
                .iter()
                .filter_map(|row| Some((text(row, name)?, text(row, tag)?)))
                .collect()
        })
        .unwrap_or_default()
}

/// The source tags of the gathering database `root` ([`GATHERING_DATABASE`]).
pub fn gather_tags(root: &Element) -> BTreeMap<String, String> {
    named_tags(
        root,
        GATHER_ACTIONS_FIELD,
        GATHER_ACTION_NAME_FIELD,
        GATHER_ACTION_TAG_FIELD,
    )
}

/// The source tags of the crafting station database `root` ([`CRAFTING_STATIONS`]).
pub fn station_tags(root: &Element) -> BTreeMap<String, String> {
    named_tags(root, STATIONS_FIELD, STATION_NAME_FIELD, STATION_TAG_FIELD)
}

/// The source tags of the game paks of `source`.
///
/// # Errors
///
/// Returns [`ToolError`] when a pak cannot be read.
pub fn read_source_tags(source: &GameSource) -> Result<SourceTags, ToolError> {
    let mut tags = SourceTags::default();
    source.for_each_entry(
        |path| path == GATHERING_DATABASE || path == CRAFTING_STATIONS,
        |path, bytes| {
            if let Some(root) = stream_root(&bytes) {
                if path == GATHERING_DATABASE {
                    tags.gather = gather_tags(&root);
                } else {
                    tags.station = station_tags(&root);
                }
            }
            Ok::<(), ToolError>(())
        },
    )?;
    Ok(tags)
}

/// What `player-cage` built.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PlayerCageReport {
    /// The lists.
    pub lists: usize,
    /// The actions of every list.
    pub actions: usize,
    /// The fragment entries of every list.
    pub fragments: usize,
    /// The grid's transition rules.
    pub rules: usize,
    /// The gathering actions and the crafting stations with a source tag.
    pub source_tags: (usize, usize),
    /// What was left out, and why (sorted, once each).
    pub skipped: Vec<(String, String)>,
}

/// The tags of every weapon stance of `rows`, every tag an action list of `sources` sets and
/// every tag a tag source gives (`source_tags`: the gathering actions' and the stations'): the
/// tag states a list with no weapon runs in.
fn every_tag(
    sources: &AnimationSources,
    rows: &BundleRows,
    source_tags: &SourceTags,
) -> Vec<String> {
    let mut tags: Vec<String> = rows
        .weapon_classes
        .keys()
        .flat_map(|cell| stance_tags(cell))
        .chain(sources.actions.iter().flat_map(tags_set_in))
        .chain(
            source_tags
                .gather
                .values()
                .chain(source_tags.station.values())
                .cloned(),
        )
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

/// Whether a case of `activity` holds `wanted`.
fn has_case(activity: &StateActivity, wanted: impl Fn(&StateCase) -> bool) -> bool {
    activity
        .default
        .iter()
        .chain(activity.cases.iter().map(|(_, case)| case))
        .any(wanted)
}

/// Whether an action of the state activities `activities` plays the record's emote
/// (`PlayerEmoteController`).
fn plays_emote(activities: &[StateActivity]) -> bool {
    activities
        .iter()
        .any(|activity| has_case(activity, |case| *case == StateCase::EmoteController))
}

/// The fragments the actions of `list` play in place of their own, with the action (the runner
/// plays them for the action: `nw_sim_core::cage_runner`):
/// - as they take the tags of a gatherable (`SetMannequinTagFromSource` [`GATHERABLE_SOURCE`]),
///   every gatherable's `GatheringFragment` of `tables` (`start_fragment`);
/// - as they take the tags of the interaction ([`INTERACTION_SOURCE`]), every start fragment of
///   `javelindata_interactionanimations` (`PlayerMannequinFragmentStartInteraction`): the bed,
///   chair, rug, pet and quest animations an object names (`start_fragment`). Each row's
///   transitions bring its exit (`Interact_Bed` to `Interact_Bed_Exit` on a move key or
///   `ui_interact`, `player.adb`). Without the row the runner plays no fragment entry for the
///   object (live 2026-12-09: `InteractionAnimation` played only its own `Interact_Bed`);
/// - as they play a reaction (`SetReactionFragment`), every fragment of the reaction table
///   `reactions` (`play_reaction`). Without its row the runner knows no length for the fragment,
///   so `IfFragmentDone` never holds and an action that ends only on it never ends (live
///   2026-12-07: the blocked hit's `r_B0` held the upper-body reaction for 9 minutes);
/// - as they play the record's emote (`PlayerEmoteController`, [`StateCase::EmoteController`]),
///   the fragment of every enabled emote of `tables` ([`EmoteTable`]; `start_fragment`). Without
///   its row the runner knows no length, loop or marker of the emote;
/// - as they land from the jump, the jump's landing of their own fragment
///   ([`JUMP_LANDED_FRAGMENTS`]: `Land_SprintV2` for `Land_Sprint`), and the strafe jump's
///   ([`STRAFE_JUMP_LANDED_FRAGMENTS`]: `Land_Strafe` for `Land_Sprint`; `start_fragment`).
///   Without its row the runner plays the landing on its own fragment's length and markers.
fn in_place_fragments(
    list: &ActionList,
    tables: &Tables,
    reactions: &[ReactionRow],
) -> Vec<(String, String)> {
    let emote_table = EmoteTable::from_tables(tables);
    let emoted: BTreeSet<&str> = emote_table.fragments().collect();
    let gathered: BTreeSet<&str> = tables
        .gatherable_data
        .iter()
        .flat_map(|table| &table.rows)
        .filter_map(|row| row.gathering_fragment.as_deref())
        .filter(|fragment| !fragment.is_empty())
        .collect();
    let reacted: BTreeSet<&str> = reactions.iter().map(|row| row.fragment.as_str()).collect();
    let animated: BTreeSet<&str> = tables
        .interaction_animation_data
        .iter()
        .flat_map(|table| &table.rows)
        .map(|row| row.player_mannequin_fragment_start_interaction.as_str())
        .filter(|fragment| !fragment.is_empty())
        .collect();
    let takes_gatherable = |case: &StateCase| {
        matches!(case, StateCase::SourceTags { source, .. }
            if source.eq_ignore_ascii_case(GATHERABLE_SOURCE))
    };
    let plays_reaction = |case: &StateCase| matches!(case, StateCase::ReactionFragment { .. });
    let takes_interaction = |case: &StateCase| {
        matches!(case, StateCase::SourceTags { source, .. }
            if source.eq_ignore_ascii_case(INTERACTION_SOURCE))
    };
    list.actions
        .iter()
        .flat_map(|action| {
            let activities = &action.state_activities;
            let gathers = activities
                .iter()
                .any(|activity| has_case(activity, takes_gatherable));
            let reacts = activities
                .iter()
                .any(|activity| has_case(activity, plays_reaction));
            let interacts = activities
                .iter()
                .any(|activity| has_case(activity, takes_interaction));
            let emotes = plays_emote(activities);
            gathered
                .iter()
                .filter(move |_| gathers)
                .chain(reacted.iter().filter(move |_| reacts))
                .chain(animated.iter().filter(move |_| interacts))
                .chain(emoted.iter().filter(move |_| emotes))
                .copied()
                .chain(
                    JUMP_LANDED_FRAGMENTS
                        .iter()
                        .chain(&STRAFE_JUMP_LANDED_FRAGMENTS)
                        .filter(|(own, _)| own.eq_ignore_ascii_case(&action.fragment))
                        .map(|(_, landed)| *landed),
                )
                .map(|fragment| (action.name.clone(), fragment.to_owned()))
        })
        .collect()
}

/// The grid table of `sources`, the data `tables` and the source tags `source_tags`, with what
/// it left out.
pub fn build_cage(
    sources: &AnimationSources,
    rows: &BundleRows,
    tables: &Tables,
    source_tags: SourceTags,
) -> (PlayerCage, PlayerCageReport) {
    let data = AbilityRows::of(tables);
    let mut report = PlayerCageReport::default();
    let any_weapon = every_tag(sources, rows, &source_tags);
    // The client holds one table of named conditions for all the player's lists
    // ([`shared_conditions`]): a list's open names read the other lists' conditions. Only the
    // runner's table takes them: the live ability runner of the weapon lists cannot test most of
    // the engine conditions they bring in (with them it started no ability, 2026-12-03).
    let shared = shared_conditions(&sources.actions);
    let lists: Vec<CageList> = sources
        .grid
        .iter()
        .filter_map(|grid_list: &GridList| {
            let path = grid_list.pak_path();
            let Some(index) = sources.action_paths.iter().position(|own| *own == path) else {
                report
                    .skipped
                    .push((path, "the action list is not in the paks".to_owned()));
                return None;
            };
            let possible = if grid_list.weapon_classes.is_empty() {
                any_weapon.clone()
            } else {
                possible_tags(sources, rows, grid_list)
            };
            // A list with no weapon has no weapon stance: the builder's note on it is no gap.
            let mut skipped = Vec::new();
            let action_list = sources.actions[index].clone().resolved_with(&shared);
            let list = list_of(
                (sources, rows, &data),
                grid_list,
                (&action_list, &shared),
                (
                    &possible,
                    &in_place_fragments(&action_list, tables, &sources.reactions),
                ),
                &mut skipped,
            );
            report.skipped.extend(
                skipped
                    .into_iter()
                    .filter(|_| !grid_list.weapon_classes.is_empty()),
            );
            let engine = list
                .actions
                .iter()
                .map(|listed| {
                    action_list
                        .actions
                        .iter()
                        .find(|action| action.name == listed.name)
                        .map(|action| CageAction {
                            priority: action.priority,
                        })
                        .unwrap_or_default()
                })
                .collect();
            Some(CageList {
                path,
                aliased: grid_list.aliased.clone(),
                list,
                engine,
            })
        })
        .collect();
    // The client runs the grid's virtual input lists for the inputs `<IfInput>` reads by the
    // names of their conditions ([`CageGrid::virtual_input_lists`]).
    let virtual_inputs = sources
        .virtual_input_lists
        .iter()
        .filter_map(|path| {
            let Some(index) = sources.action_paths.iter().position(|own| own == path) else {
                report.skipped.push((
                    path.clone(),
                    "the virtual input list is not in the paks".to_owned(),
                ));
                return None;
            };
            Some(
                sources.actions[index]
                    .clone()
                    .resolved_with(&shared)
                    .conditions,
            )
        })
        .flatten()
        .collect();
    report.lists = lists.len();
    report.actions = lists.iter().map(|cage| cage.list.actions.len()).sum();
    report.fragments = lists.iter().map(|cage| cage.list.fragments.len()).sum();
    report.rules = sources.grid_rules.len();
    report.source_tags = (source_tags.gather.len(), source_tags.station.len());
    for (path, tags) in [
        (GATHERING_DATABASE, &source_tags.gather),
        (CRAFTING_STATIONS, &source_tags.station),
    ] {
        if tags.is_empty() {
            report.skipped.push((
                path.to_owned(),
                "no source tags: the source sets no tag".to_owned(),
            ));
        }
    }
    if sources.player_settings.is_empty() {
        report.skipped.push((
            "slices/player.dynamicslice".to_owned(),
            "no player settings: every IfPlayerSetting is false".to_owned(),
        ));
    }
    let fragment_roots = driven_roots(
        sources,
        &lists,
        &EmoteTable::from_tables(tables),
        &mut report.skipped,
    );
    report.skipped.sort();
    report.skipped.dedup();
    (
        PlayerCage {
            aliases: sources.grid_aliases.clone(),
            rules: sources.grid_rules.clone(),
            lists,
            tag_groups: sources.tags.groups().to_vec(),
            player_settings: sources.player_settings.clone(),
            reactions: sources.reactions.clone(),
            reaction_table: PLAYER_REACTION_TABLE.to_owned(),
            gather_tags: source_tags.gather,
            station_tags: source_tags.station,
            virtual_inputs,
            fragment_roots,
        },
        report,
    )
}

/// The root motion of each fragment row of `lists` that an action with an
/// `AnimationDrivenMotion` activity plays (its own fragment, a fragment case's, or the fragment
/// of an emote of `emotes` for an action that plays the record's emote) and that strikes no hit,
/// once for each fragment name and tags ([`PlayerCage::fragment_roots`]); a root that cannot be
/// built goes to `skipped`. The emote action's `UseTranslation` motion moves the body along the
/// emote's root (`playeractions_social.actionlist`, action `Emote`).
fn driven_roots(
    sources: &AnimationSources,
    lists: &[CageList],
    emotes: &EmoteTable,
    skipped: &mut Vec<(String, String)>,
) -> Vec<FragmentRoot> {
    let mut roots: Vec<FragmentRoot> = Vec::new();
    for cage_list in lists {
        let list = &cage_list.list;
        let driven: BTreeSet<String> = list
            .actions
            .iter()
            .filter(|action| {
                action.motion_activities.iter().any(|activity| {
                    activity
                        .cases
                        .iter()
                        .map(|(_, case)| case)
                        .chain(&activity.default)
                        .any(|case| matches!(case, BodyMotion::Driven(_)))
                })
            })
            .flat_map(|action| {
                let emoted = emotes
                    .fragments()
                    .filter(|_| plays_emote(&action.state_activities));
                std::iter::once(action.fragment.as_str())
                    .chain(
                        action
                            .fragment_cases
                            .iter()
                            .map(|case| case.fragment.as_str()),
                    )
                    .chain(emoted)
                    .map(str::to_ascii_lowercase)
            })
            .collect();
        for row in &list.fragments {
            let known = roots
                .iter()
                .any(|root| root.fragment.eq_ignore_ascii_case(&row.name) && root.tags == row.tags);
            if row.hit.is_some() || known || !driven.contains(&row.name.to_ascii_lowercase()) {
                continue;
            }
            match row_root(sources, row) {
                Ok(Some((motion, yaws_rad))) => roots.push(FragmentRoot {
                    fragment: row.name.clone(),
                    tags: row.tags.clone(),
                    motion,
                    yaws_rad,
                }),
                Ok(None) => {}
                Err(why) => skipped.push((format!("{} root", row.name), why)),
            }
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    use nw_formats::mannequin::{
        ActionList, Condition, GridAction, GridRule, InputTest, ReactionRow,
    };

    use super::*;

    const CAGE: &str = "sharedassets/springboardentitites/playerdata/cage/";
    const NAV: &str = "playeractions_nav.actionlist";
    const STAFF: &str = "playeractions_ability_lifemagic.actionlist";

    fn empty_sources() -> AnimationSources {
        AnimationSources {
            player: Vec::new(),
            attach: HashMap::new(),
            actions: Vec::new(),
            action_paths: Vec::new(),
            grid: Vec::new(),
            grid_aliases: Vec::new(),
            grid_rules: Vec::new(),
            virtual_input_lists: Vec::new(),
            controller: nw_formats::mannequin::ControllerDef::default(),
            tags: nw_formats::mannequin::TagDefinition::default(),
            sheathe: None,
            reactions: Vec::new(),
            ranged: HashMap::new(),
            flights: HashMap::new(),
            slice_lastings: HashMap::new(),
            slice_blasts: HashMap::new(),
            input_files: HashMap::new(),
            bodies: crate::melee_shapes::test_support::bodies(),
            player_settings: Vec::new(),
        }
    }

    fn grid_list(file: &str, classes: &[&str]) -> GridList {
        GridList {
            path: format!("{CAGE}{file}"),
            aliased: vec![GridAction {
                name: "Act".to_owned(),
                alias: Some("Alias".to_owned()),
                ..GridAction::default()
            }],
            weapon_classes: classes.iter().map(|class| (*class).to_owned()).collect(),
        }
    }

    /// A list with no weapon and a weapon's list, both in the paks, and a list that is not: each
    /// list in the paks comes in grid order with its alias map; the grid's aliases and rules
    /// come as they are; the note of the list with no weapon stance is no gap.
    #[test]
    fn every_grid_list_comes_with_its_alias_map_and_the_grid_s_rules() {
        const LIST: &str = r#"<ActionList><Actions>
            <Action Name="Act" FragmentName="" Priority="5" ServerStarted="true"><Activities/></Action>
        </Actions></ActionList>"#;
        let list = ActionList::parse(LIST).expect("list");
        let reaction = ReactionRow {
            power_level: Some(2),
            fragment: "r_R2_F".to_owned(),
            condition: Condition::True,
        };
        let rule = GridRule {
            from: vec!["*".to_owned()],
            to: vec!["*".to_owned()],
            ..GridRule::default()
        };
        let sources = AnimationSources {
            actions: vec![list.clone(), list],
            action_paths: vec![format!("{CAGE}{NAV}"), format!("{CAGE}{STAFF}")],
            grid: vec![
                grid_list(NAV, &[]),
                grid_list("playeractions_missing.actionlist", &[]),
                grid_list(STAFF, &["LifeStaff"]),
            ],
            grid_aliases: vec!["Alias".to_owned()],
            grid_rules: vec![rule.clone()],
            reactions: vec![reaction.clone()],
            player_settings: vec!["LockedStrafeMovement".to_owned()],
            ..empty_sources()
        };
        let rows = BundleRows::with_weapon_classes(BTreeMap::from([(
            "MagicStaff,Heal".to_owned(),
            BTreeSet::from(["LifeStaff".to_owned()]),
        )]));
        let source_tags = SourceTags {
            gather: BTreeMap::from([("Mining".to_owned(), "Mining".to_owned())]),
            station: BTreeMap::new(),
        };
        let (table, report) = build_cage(&sources, &rows, &Tables::default(), source_tags);
        let paths: Vec<&str> = table.lists.iter().map(|cage| cage.path.as_str()).collect();
        assert_eq!(paths, [format!("{CAGE}{NAV}"), format!("{CAGE}{STAFF}")]);
        assert_eq!(table.alias_of(0, "Act"), Some("Alias"));
        assert!(table.lists[0].list.weapon_classes.is_empty());
        assert_eq!(table.lists[1].list.weapon_classes, ["LifeStaff"]);
        assert_eq!(
            (table.aliases.as_slice(), table.rules.as_slice()),
            (["Alias".to_owned()].as_slice(), [rule].as_slice())
        );
        assert_eq!((report.lists, report.actions, report.rules), (2, 2, 1));
        assert_eq!(table.player_settings, ["LockedStrafeMovement"]);
        assert_eq!(table.lists[0].engine, [CageAction { priority: 5 }]);
        assert_eq!(
            table.reactions,
            [reaction],
            "the reaction table comes as it is"
        );
        assert_eq!(table.reaction_table, PLAYER_REACTION_TABLE);
        assert_eq!(table.gather_tag("mining"), Some("Mining"));
        assert_eq!(report.source_tags, (1, 0));
        assert_eq!(
            report.skipped,
            [
                (
                    CRAFTING_STATIONS.to_owned(),
                    "no source tags: the source sets no tag".to_owned()
                ),
                (
                    format!("{CAGE}playeractions_missing.actionlist"),
                    "the action list is not in the paks".to_owned()
                )
            ]
        );
    }

    /// Each named condition of a virtual input list in the paks is a virtual input of the table,
    /// with the names it reads put in place; a virtual input list that is not in the paks is a
    /// gap of the report.
    #[test]
    fn the_virtual_input_lists_give_their_named_conditions() {
        const INPUTS: &str = "playerinput_combat.actionlist";
        const MISSING: &str = "playerinput_missing.actionlist";
        const INPUT_LIST: &str = r#"<ActionList><Conditions>
            <And Name="attack_primary_virtual">
              <IfInput InputName="attack_primary"/>
              <Not><IfExternalCondition ConditionName="Aiming"/></Not>
            </And>
        </Conditions></ActionList>"#;
        const OTHER_LIST: &str = r#"<ActionList><Conditions>
            <IfMannequinTag Name="Aiming" TagName="Aim"/>
        </Conditions></ActionList>"#;
        let sources = AnimationSources {
            actions: vec![
                ActionList::parse(INPUT_LIST).expect("inputs"),
                ActionList::parse(OTHER_LIST).expect("other"),
            ],
            action_paths: vec![
                format!("{CAGE}{INPUTS}"),
                format!("{CAGE}playeractions_aim.actionlist"),
            ],
            virtual_input_lists: vec![format!("{CAGE}{INPUTS}"), format!("{CAGE}{MISSING}")],
            ..empty_sources()
        };
        let source_tags = SourceTags {
            gather: BTreeMap::new(),
            station: BTreeMap::new(),
        };
        let (table, report) = build_cage(
            &sources,
            &BundleRows::with_weapon_classes(BTreeMap::new()),
            &Tables::default(),
            source_tags,
        );
        assert_eq!(
            table.virtual_inputs,
            [(
                "attack_primary_virtual".to_owned(),
                Condition::All(vec![
                    Condition::Input(InputTest::named("attack_primary")),
                    Condition::Not(Box::new(Condition::All(vec![Condition::Tag(
                        "Aim".to_owned()
                    )]))),
                ])
            )]
        );
        assert!(report.skipped.contains(&(
            format!("{CAGE}{MISSING}"),
            "the virtual input list is not in the paks".to_owned()
        )));
    }

    /// An action that plays a reaction (`SetReactionFragment`) takes each fragment of the reaction
    /// table once, so the list mines their rows; an action that plays none takes none (live
    /// 2026-12-07: with no row for the blocked hit's `r_B0`, `IfFragmentDone` never held and the
    /// upper-body reaction never ended).
    #[test]
    fn an_action_that_plays_a_reaction_takes_every_fragment_of_the_reaction_table() {
        const LIST: &str = r#"<ActionList><Actions>
            <Action Name="UpperBodyReaction" FragmentName="r_R0_F"><Activities>
              <SetReactionFragment>
                <Default ReactionTablePath="SharedAssets/springboardentitites/PlayerData/PlayerReactionTableHarness.sbs"/>
              </SetReactionFragment>
            </Activities></Action>
            <Action Name="Idle" FragmentName="Idle"><Activities/></Action>
        </Actions></ActionList>"#;
        let list = ActionList::parse(LIST).expect("list");
        let reaction = |power_level: Option<u32>, fragment: &str| ReactionRow {
            power_level,
            fragment: fragment.to_owned(),
            condition: Condition::True,
        };
        let reactions = [
            reaction(None, "r_B0"),
            reaction(Some(0), "r_R0_L"),
            reaction(Some(1), "r_R0_L"),
        ];
        let played = |fragment: &str| ("UpperBodyReaction".to_owned(), fragment.to_owned());
        assert_eq!(
            in_place_fragments(&list, &Tables::default(), &reactions),
            [played("r_B0"), played("r_R0_L")]
        );
        assert!(in_place_fragments(&list, &Tables::default(), &[]).is_empty());
    }

    /// The sprint landing (`playeractions_fall`: `Land_Sprint`) takes the jump's landing
    /// `Land_SprintV2` and the strafe jump's `Land_Strafe`, so the list mines their rows; the
    /// other landings take none (retail 2026-12-14: after `JumpV2` the client played
    /// `Land_SprintV2` in 3,903 sprint landings; after `Jump_Strafe`, `Land_Strafe` in 73).
    #[test]
    fn the_sprint_landing_takes_the_jump_s_landing() {
        const LIST: &str = r#"<ActionList><Actions>
            <Action Name="Land_Sprint" FragmentName="Land_Sprint"><Activities/></Action>
            <Action Name="Land_Soft" FragmentName="Land"><Activities/></Action>
        </Actions></ActionList>"#;
        let list = ActionList::parse(LIST).expect("list");
        assert_eq!(
            in_place_fragments(&list, &Tables::default(), &[]),
            [
                ("Land_Sprint".to_owned(), "Land_SprintV2".to_owned()),
                ("Land_Sprint".to_owned(), "Land_Strafe".to_owned())
            ]
        );
    }

    /// An action that takes the interaction's tags (`playeractions_interact`:
    /// `InteractionAnimation`, its own fragment `Interact_Bed`) takes the start fragment of each
    /// row of `javelindata_interactionanimations` once, so the list mines their rows: the inn's
    /// mirrored bed plays `Interact_Bed_Mirror`, a chair `Interact_Chair` (live 2026-12-09: the
    /// runner had only `Interact_Bed`).
    #[test]
    fn an_action_that_takes_the_interaction_takes_every_animation_start_fragment() {
        use nw_content::generated::InteractionAnimationData;
        use nw_content::table::Table;
        const LIST: &str = r#"<ActionList><Actions>
            <Action Name="InteractionAnimation" FragmentName="Interact_Bed"><Activities>
              <SetMannequinTagFromSource ResetWhenReinstalled="false">
                <Default TagSource="Interaction" OnEnter="Set" OnExit="Unset"/>
              </SetMannequinTagFromSource>
            </Activities></Action>
            <Action Name="Idle" FragmentName="Idle"><Activities/></Action>
        </Actions></ActionList>"#;
        let list = ActionList::parse(LIST).expect("list");
        let animation = |id: &str, fragment: &str| InteractionAnimationData {
            interactable_timeline_end_interaction: "Interact_End".to_owned(),
            interactable_timeline_start_interaction: "Interact_Start".to_owned(),
            interaction_animation_id: id.to_owned(),
            notes: String::new(),
            player_mannequin_fragment_start_interaction: fragment.to_owned(),
        };
        let tables = Tables {
            interaction_animation_data: vec![Table {
                source_path: String::new(),
                unique_id: String::new(),
                rows: vec![
                    animation("HousingItemLieOnBedMirror", "Interact_Bed_Mirror"),
                    animation("HousingItemSitOnChair", "Interact_Chair"),
                    animation("HousingItemSitOnChair_Snapped", "Interact_Chair"),
                    animation("Unused", ""),
                ],
            }],
            ..Tables::default()
        };
        let played = |fragment: &str| ("InteractionAnimation".to_owned(), fragment.to_owned());
        assert_eq!(
            in_place_fragments(&list, &tables, &[]),
            [played("Interact_Bed_Mirror"), played("Interact_Chair")]
        );
        assert!(in_place_fragments(&list, &Tables::default(), &[]).is_empty());
    }

    /// An action that plays the record's emote (`playeractions_social`: `Emote`, its own
    /// fragment `Emote_Wave`) takes the fragment of each enabled emote of
    /// `javelindata_emotedefinitions` once, so the list mines their rows (length, loop, markers):
    /// `Emote_DanceSwing1` plays `Emote_SwingDance_1`; the disabled `Emote_Flex1` plays nothing.
    #[test]
    fn an_action_that_plays_the_emote_takes_every_enabled_emote_fragment() {
        use nw_content::generated::EmoteData;
        use nw_content::table::Table;
        const LIST: &str = r#"<ActionList><Actions>
            <Action Name="Emote" FragmentName="Emote_Wave"><Activities>
              <PlayerEmoteController/>
            </Activities></Action>
            <Action Name="Idle" FragmentName="Idle"><Activities/></Action>
        </Actions></ActionList>"#;
        let list = ActionList::parse(LIST).expect("list");
        let emote = |unique: &str, fragment: &str, enabled: i64| EmoteData {
            attribution_id: None,
            chat_box_text: String::new(),
            display_description: String::new(),
            display_group: String::new(),
            display_name: String::new(),
            display_priority: 0,
            emote_duration: None,
            emote_store_camera_override: None,
            fragment_name: fragment.to_owned(),
            gatherable_tags: None,
            has_cooldown: 0,
            is_enabled: enabled,
            is_entitlement: 0,
            is_premium_emote: 0,
            secondary_slash_command: None,
            slash_command: None,
            status_effect_timer: None,
            ui_image: None,
            ui_image_hi_res: None,
            unique_tag_id: unique.to_owned(),
        };
        let tables = Tables {
            emote_data: vec![Table {
                source_path: String::new(),
                unique_id: String::new(),
                rows: vec![
                    emote("Emote_DanceSwing1", "Emote_SwingDance_1", 1),
                    emote("Emote_Wave", "Emote_Wave", 1),
                    emote("Emote_Flex1", "Emote_Flex1", 0),
                ],
            }],
            ..Tables::default()
        };
        let played = |fragment: &str| ("Emote".to_owned(), fragment.to_owned());
        assert_eq!(
            in_place_fragments(&list, &tables, &[]),
            [played("Emote_SwingDance_1"), played("Emote_Wave")]
        );
        assert!(in_place_fragments(&list, &Tables::default(), &[]).is_empty());
    }

    /// A row of `(field, text)` pairs.
    fn row(fields: &[(&str, &str)]) -> Element {
        Element::with_children(
            lowercase_crc32("element"),
            fields
                .iter()
                .map(|(field, text)| {
                    Element::with_value(lowercase_crc32(field), text.as_bytes().to_vec())
                })
                .collect(),
        )
    }

    /// The root of a database whose list `list` holds `rows`, under a wrapper element.
    fn database(list: &str, rows: Vec<Element>) -> Element {
        Element::with_children(
            0,
            vec![Element::with_children(
                0,
                vec![Element::with_children(lowercase_crc32(list), rows)],
            )],
        )
    }

    /// The gathering database's actions give their tags; a row with an empty tag gives none.
    #[test]
    fn each_gathering_action_gives_its_mannequin_tag() {
        let root = database(
            GATHER_ACTIONS_FIELD,
            vec![
                row(&[
                    ("Name", "ChoppingVertical"),
                    ("Mannequin Tag", "Chopping_Vertical"),
                ]),
                row(&[("Name", "None"), ("Mannequin Tag", "Handpicking")]),
                row(&[("Name", "Empty"), ("Mannequin Tag", "")]),
            ],
        );
        assert_eq!(
            gather_tags(&root),
            BTreeMap::from([
                (
                    "ChoppingVertical".to_owned(),
                    "Chopping_Vertical".to_owned()
                ),
                ("None".to_owned(), "Handpicking".to_owned()),
            ])
        );
        assert!(station_tags(&root).is_empty(), "no station list");
    }

    /// The station database's stations give their tags; a camp row with no tag gives none.
    #[test]
    fn each_crafting_station_gives_its_mannequin_tag() {
        let mut smelter = row(&[("Name", "Smelting3"), ("MannequinTag", "Smelting_Craft")]);
        smelter.children.push(Element::with_children(
            lowercase_crc32("CraftingTypes"),
            vec![Element::with_value(
                lowercase_crc32("element"),
                b"smelting1".to_vec(),
            )],
        ));
        let root = database(
            STATIONS_FIELD,
            vec![smelter, row(&[("Name", "Camp1"), ("MannequinTag", "")])],
        );
        assert_eq!(
            station_tags(&root),
            BTreeMap::from([("Smelting3".to_owned(), "Smelting_Craft".to_owned())])
        );
    }
}

/// The source tags of the pinned client's paks (`NW_GAME_DIR`).
#[cfg(all(test, feature = "local-data"))]
mod install_tests {
    use nw_formats::local_data::game_dir;

    use super::*;

    /// Observed, build 25810808: the gathering actions and stations of the retail Slayer
    /// sequences (`Gather` entries `Mining`, `Chopping_Vertical`, `Handpicking`; the craft loop
    /// entry `Smelting_Craft`); a camp has no tag.
    #[test]
    fn the_install_gives_the_gather_and_station_tags_of_the_retail_sequences() {
        let source = GameSource::open(&game_dir()).expect("game install");
        let tags = read_source_tags(&source).expect("paks");
        let gather = |action: &str| tags.gather.get(action).map(String::as_str);
        assert_eq!(gather("Mining"), Some("Mining"));
        assert_eq!(gather("ChoppingVertical"), Some("Chopping_Vertical"));
        assert_eq!(gather("None"), Some("Handpicking"));
        assert_eq!(gather("LootContainer"), Some("Handcrafting"));
        let station = |entry: &str| tags.station.get(entry).map(String::as_str);
        assert_eq!(station("Smelting3"), Some("Smelting_Craft"));
        assert_eq!(station("Cooking2"), Some("CookFire_Craft"));
        assert_eq!(station("Camp1"), None);
    }

    /// Observed, build 25810808: the reaction list (`playeractions_reaction.actionlist`) holds a
    /// row for each fragment of the player's reaction table, among them the blocked hit's `r_B0`
    /// of a drawn two-hand melee weapon (live 2026-12-07: sequence 1439,
    /// `grtaxe_2h_block_react`, played with no row and never ended).
    #[test]
    fn the_reaction_list_holds_a_row_for_each_fragment_of_the_reaction_table() {
        const REACTION_LIST: &str = "playeractions_reaction.actionlist";
        let source = GameSource::open(&game_dir()).expect("game install");
        let tables = nw_content::ContentBundle::load(&nw_content::layout::repo_layout())
            .expect("content bundle")
            .tables;
        let rows = BundleRows::of(&tables);
        let sources = crate::player_attacks::read_sources(&source, &rows).expect("paks");
        let (cage, _) = build_cage(
            &sources,
            &rows,
            &tables,
            read_source_tags(&source).expect("paks"),
        );
        let reaction_list = cage
            .lists
            .iter()
            .find(|list| list.path.ends_with(REACTION_LIST))
            .expect("the reaction list");
        let has_row = |fragment: &str| {
            reaction_list
                .list
                .fragments
                .iter()
                .any(|row| row.name.eq_ignore_ascii_case(fragment))
        };
        let missing: Vec<&str> = cage
            .reactions
            .iter()
            .map(|row| row.fragment.as_str())
            .filter(|fragment| !has_row(fragment))
            .collect();
        assert_eq!(missing, Vec::<&str>::new());
        assert!(reaction_list.list.fragments.iter().any(|row| {
            row.name == "r_B0" && row.tags.iter().any(|tag| tag == "2H_Melee") && !row.loops
        }));
    }

    /// Observed, build 25810808: the firearms list (`playeractions_firearms.actionlist`, item
    /// classes `Musket` and `Blunderbuss`) mines each entry of its shot fragment
    /// `Firearm_Shoot_Primary_UpperBody` with the stance that plays it: the musket's aimed shot
    /// `MusketAttack1` for `2H_Ranged+Aim`, the blunderbuss's mortar
    /// `Blunderbuss_ZeroDamage_Mortar` for `2H_Ranged+Blunderbuss+Aim+TEMP_WeaponMaster`.
    #[test]
    fn the_firearms_list_mines_each_shot_entry_with_the_stance_that_plays_it() {
        const FIREARMS: &str = "playeractions_firearms.actionlist";
        const SHOT: &str = "Firearm_Shoot_Primary_UpperBody";
        let source = GameSource::open(&game_dir()).expect("game install");
        let tables = nw_content::ContentBundle::load(&nw_content::layout::repo_layout())
            .expect("content bundle")
            .tables;
        let rows = BundleRows::of(&tables);
        let sources = crate::player_attacks::read_sources(&source, &rows).expect("paks");
        let (cage, _) = build_cage(
            &sources,
            &rows,
            &tables,
            read_source_tags(&source).expect("paks"),
        );
        let firearms = cage
            .lists
            .iter()
            .find(|list| list.path.ends_with(FIREARMS))
            .expect("the firearms list");
        let damage_row = |tags: &[&str]| {
            firearms
                .list
                .fragments
                .iter()
                .find(|row| row.name == SHOT && row.tags == tags)
                .and_then(|row| row.hit.as_ref())
                .map(|hit| hit.damage_row.clone())
        };
        assert_eq!(
            damage_row(&["2H_Ranged", "Aim"]).as_deref(),
            Some("MusketAttack1")
        );
        assert_eq!(
            damage_row(&["2H_Ranged", "Blunderbuss", "Aim", "TEMP_WeaponMaster"]).as_deref(),
            Some("Blunderbuss_ZeroDamage_Mortar")
        );
    }
}

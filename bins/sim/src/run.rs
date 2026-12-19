// SPDX-License-Identifier: AGPL-3.0-or-later
//! `serve`: reads the configuration, the world file and the level collision file, connects to the
//! world database and NATS, and runs the loop until Ctrl-C.

use std::path::Path;
use std::sync::Arc;

use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
use nw_ai::AiData;
use nw_bus::{Bus, BusError};
use nw_common::config::ConfigError;
use nw_common::logging::{LoggingError, PlayLog, init_logging_with_play_log};
use nw_content::ContentBundle;
use nw_content::client_build::load_client_build;
use nw_content::combat::{CombatData, CombatDataError};
use nw_content::container::ContainerError;
use nw_content::creature_animations::CreatureAnimations;
use nw_content::datatable_overrides::{self, DatatableOverrideError};
use nw_content::fragment_states::FragmentStates;
use nw_content::ftue_entities::FtueLevel;
use nw_content::gameplay_config::GameplayConfig;
use nw_content::layout::{ContentLayout, LayoutError};
use nw_content::mob_prefabs::MobPrefabs;
use nw_content::music_charts::MusicCharts;
use nw_content::player_abilities::PlayerAbilities;
use nw_content::player_attacks::PlayerAttacks;
use nw_content::player_cage::PlayerCage;
use nw_content::player_sequences::PlayerSequences;
use nw_content::player_slayer::PlayerSlayer;
use nw_content::store::store_table;
use nw_db::{DbError, GLOBAL_MIGRATOR, WORLD_MIGRATOR, check_schema};
use nw_formats::objectstream::lowercase_crc32;
use nw_sim_core::walk_map::{MOB_BODY, WalkMapGround};
use nw_sim_core::{LevelGround, level_bounds};
use nw_world::WorldFile;
use nw_world::alias_spawners::{AliasSpawners, SpawnLooks};
use nw_world::camps::CampSlices;
use nw_world::catacomb_tiles::{CatacombSolids, CatacombTiles};
use nw_world::claim_plots::ClaimPlots;
use nw_world::collision::{LevelCollision, QueryFilter};
use nw_world::collision_index::{CollisionIndex, NavMarkIndex};
use nw_world::dungeon_scripts::{DungeonScripts, Encounter, TargetSlice};
use nw_world::interaction_animations::{ObjectAnimations, SliceAnimations, start_fragments};
use nw_world::quest_volumes::LevelQuestVolumes;
use nw_world::quick_courses::QuickCoursePaths;
use nw_world::random_encounters::{EncounterSpawns, RandomEncounters};
use nw_world::records::VitalsSpawn;
use nw_world::roads::RoadMap;
use nw_world::script::{DesignData, LevelDesign};
use nw_world::territory_areas::LevelTerritoryAreas;
use nw_world::water::WaterMap;

use crate::asset_solids::{AssetSolids, SliceSolids};
use crate::combat::CombatSettings;
use crate::config::{SimConfig, SimConfigError, SimRole, load_sim_config};
use crate::gameplay::{GameplayError, load_gameplay, load_shop};
use crate::mob_ai::{LookAssets, MobAi, SliceVitals, SpawnAi, resolve_ai};
use crate::mobs::{SpawnFilter, sim_spawns, spawns_of_level};
use crate::player_content::{MobLooks, PlayerContent};
use crate::random_encounters::{day_seed, keep_picked_choices};
use crate::server::{
    Databases, LATENCY_BUCKETS_SECONDS, LoopSettings, METRIC_HANDOFF_TAKE_SECONDS,
    METRIC_SNAPSHOT_SECONDS, METRIC_TICK_PART_SECONDS, ServeError, serve as serve_loop,
};
use crate::world::WorldSettings;
use nw_common::sim_metrics::{METRIC_HANDOFF_SECONDS, METRIC_TICK_SECONDS};

/// Failure while starting or running `sim`.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The configuration file is missing or not valid.
    #[error(transparent)]
    Config(#[from] SimConfigError),
    /// The client build file cannot be read.
    #[error("client build file: {0}")]
    ClientBuild(#[source] ConfigError),
    /// The content folder does not open (its manifest names another build).
    #[error(transparent)]
    Content(#[from] LayoutError),
    /// The world file cannot be read.
    #[error("world file: {0}")]
    WorldFile(#[from] ContainerError),
    /// The level collision file cannot be read (`content-tool collision` writes it).
    #[error("level collision file: {0}")]
    Collision(#[source] ContainerError),
    /// The gameplay values of the remote config sets cannot be loaded.
    #[error(transparent)]
    Gameplay(#[from] GameplayError),
    /// A datasheet override of the remote config sets cannot be applied.
    #[error(transparent)]
    DatatableOverride(#[from] DatatableOverrideError),
    /// The content bundle cannot be read.
    #[error("content bundle: {0}")]
    Bundle(#[source] ContainerError),
    /// A combat row of the config is not in the bundle.
    #[error(transparent)]
    Combat(#[from] CombatDataError),
    /// The database password variable is missing or empty.
    #[error("environment variable {0} is not set")]
    MissingSecret(String),
    /// Logging could not start.
    #[error(transparent)]
    Logging(#[from] LoggingError),
    /// The quest walk report cannot be written.
    #[error("report: {0}")]
    Report(#[source] std::io::Error),
    /// The quest walk's bus id is not valid.
    #[error("quest walk id: {0}")]
    WalkId(#[source] nw_bus::BusIdError),
    /// The world ids cannot be made.
    #[error("world ids: {0}")]
    WorldIds(#[source] getrandom::Error),
    /// The async runtime could not start.
    #[error("runtime failed")]
    Runtime(#[source] std::io::Error),
    /// The world database cannot be reached.
    #[error("database connection failed")]
    Database(#[source] sqlx::Error),
    /// The world database schema is not current.
    #[error(transparent)]
    Schema(#[from] DbError),
    /// NATS cannot be reached.
    #[error(transparent)]
    Bus(#[from] BusError),
    /// The loop failed.
    #[error(transparent)]
    Serve(#[from] ServeError),
    /// The kept thread pool of the tick could not start.
    #[error("tick thread pool: {0}")]
    TickPool(#[source] rayon::ThreadPoolBuildError),
    /// The Prometheus listener could not start.
    #[error("metrics listener failed: {0}")]
    Metrics(String),
    /// A table of the player script runner cannot be read: the sim runs every player's input
    /// through the runner, so it does not start without them.
    #[error("player script runner table: {0}")]
    RunnerTable(String),
}

/// Runs `sim` until Ctrl-C.
///
/// # Errors
///
/// Returns [`RunError`] when the configuration, the world file, a secret, the database, NATS, or
/// the loop fails.
pub fn serve(config_path: &Path) -> Result<(), RunError> {
    let config = load_sim_config(config_path)?;
    let passwords = DatabasePasswords {
        world: secret(&config.world_database_password_env)?,
        global: secret(&config.global_database_password_env)?,
    };
    let _log_flush = init_logging_with_play_log(
        &config.log_filter,
        config.play_log_dir.clone().map(|folder| PlayLog {
            folder,
            name: config.sim_id.as_str().to_owned(),
        }),
    )?;
    crate::tick_pool::start(config.tick_threads()).map_err(RunError::TickPool)?;
    let level = load_level(&config, &nw_content::layout::content_dir())?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(RunError::Runtime)?
        .block_on(serve_async(config, passwords, level))
}

/// The data of the level a sim serves, read once at its start.
pub struct LoadedLevel {
    /// The ground: terrain, collision, water and roads.
    pub ground: Arc<LevelGround<Arc<WorldFile>>>,
    /// The mobs' ground: the solids of their `AI` filter and the navigation marks.
    pub mob_ground: Arc<LevelGround<Arc<WorldFile>>>,
    /// The combat rows of the configured mobs and the player attack tables.
    pub combat: Arc<CombatData>,
    /// The player content: kits, quests, items, places and rewards.
    pub content: Arc<PlayerContent>,
    /// The scripts and events of the level.
    pub design: LevelDesign,
    /// The mob AI data.
    pub mob_ai: Arc<MobAi>,
}

/// Reads the world file, the level collision, the content bundle and the side tables of the
/// level of `config` from the content folder `content_dir`
/// ([`nw_content::layout::content_dir`] for a server).
///
/// # Errors
///
/// Returns [`RunError`] when the client build file, the world file, the collision file, the
/// gameplay values, the bundle or a combat row is missing or not valid.
pub fn load_level(config: &SimConfig, content_dir: &Path) -> Result<LoadedLevel, RunError> {
    let build = load_client_build(&config.client_build_config).map_err(RunError::ClientBuild)?;
    let layout = ContentLayout::open(content_dir, &build)?;
    let mut world_file = WorldFile::load(&layout, &config.level)?;
    let random_encounters = match RandomEncounters::load(&layout) {
        Ok(encounters) => {
            let added = encounters.add_unlisted_spawns(&mut world_file);
            tracing::info!(
                added_spawns = added,
                "random encounters: the scene mobs the level does not list"
            );
            Some(encounters)
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "no random encounters: such a master stands the mobs of all its listed scenes; make the file with `content-tool random-encounters`"
            );
            None
        }
    };
    let world_file = Arc::new(world_file);
    let level_collision =
        LevelCollision::load(&layout, &config.level).map_err(RunError::Collision)?;
    log_memory("world file and level collision");
    let deferred = level_collision.deferred.clone();
    // The mobs' solids are the level's but the bodies that block only players, plus the bodies
    // that block only mobs. A level with neither has one set of solids: the mobs then use the
    // players' index, not a second copy of it (the open world's 2,146,861 bodies held about
    // 300 MB twice, measured 2026-11-28).
    let mob_only_bodies = level_collision.ai_bodies.len();
    let player_only_bodies = level_collision.player_only.len();
    let mob_bodies = (mob_only_bodies + player_only_bodies > 0)
        .then(|| level_collision.bodies_for(QueryFilter::Ai));
    let nav_marks = level_collision.nav_marks.clone();
    let collision = Arc::new(CollisionIndex::new(LevelCollision {
        deferred: Vec::new(),
        ..level_collision
    }));
    let mob_collision = match mob_bodies {
        Some(bodies) => Arc::new(collision.with_bodies(bodies)),
        None => Arc::clone(&collision),
    };
    let marks = Arc::new(NavMarkIndex::of(&collision, &nav_marks));
    tracing::info!(
        bodies = mob_collision.body_count(),
        mob_only_bodies,
        player_only_bodies,
        marks = marks.len(),
        closed_meshes = collision.closed_mesh_count(),
        "mob collision"
    );
    let deferred_level = LevelCollision {
        deferred,
        ..LevelCollision::default()
    };
    tracing::info!(
        bodies = collision.body_count(),
        shapes = collision.geometry_count(),
        bytes = collision.memory_bytes(),
        "level collision"
    );
    let water = match WaterMap::load(&layout, &config.level) {
        Ok(water) => {
            tracing::info!(regions = water.regions.len(), "level water");
            Some(Arc::new(water))
        }
        Err(error) => {
            tracing::warn!(%error, "no water file: the sea level is the only water");
            None
        }
    };
    let roads = match RoadMap::load(&layout, &config.level) {
        Ok(roads) => {
            tracing::info!(regions = roads.regions.len(), "level roads");
            Some(Arc::new(roads))
        }
        Err(error) => {
            tracing::warn!(%error, "no road file: no road sprint boost");
            None
        }
    };
    let ground_over = |collision: Arc<CollisionIndex>| {
        LevelGround::of_player(
            Arc::clone(&world_file),
            collision,
            water.clone(),
            roads.clone(),
        )
    };
    let ground = ground_over(Arc::clone(&collision));
    let mob_ground = ground_over(mob_collision).with_marks(marks);
    log_memory("collision indexes and ground");
    let gameplay = load_gameplay(&config.edge_config, config.world_id)?;
    let mut bundle = ContentBundle::load(&layout).map_err(RunError::Bundle)?;
    datatable_overrides::apply(&mut bundle.tables, &gameplay.datatable_overrides)?;
    log_gameplay(&gameplay);
    log_memory("content bundle");
    let player_attacks = match PlayerAttacks::load(&layout) {
        Ok(table) => {
            tracing::info!(stances = table.len(), "player attack table");
            table
        }
        Err(error) => {
            tracing::warn!(%error, "no player attack table: players cannot attack");
            PlayerAttacks::default()
        }
    };
    let runner_table = |error: &dyn std::error::Error| RunError::RunnerTable(error.to_string());
    let player_abilities = PlayerAbilities::load(&layout).map_err(|error| runner_table(&error))?;
    tracing::info!(inputs = player_abilities.inputs.len(), "player input names");
    let player_cage = PlayerCage::load(&layout).map_err(|error| runner_table(&error))?;
    let fragment_states = FragmentStates::load(&layout).map_err(|error| runner_table(&error))?;
    tracing::info!(
        lists = player_cage.lists.len(),
        "player script runner: the action lists give the players' slayer layers"
    );
    let player_sequences = match PlayerSequences::load(&layout) {
        Ok(table) => {
            tracing::info!(stances = table.len(), "player sequence table");
            table
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "no player sequence table: a bow or gun key starts attacks, not the shots of its \
                 script, and no retail follow-up names a chained charge"
            );
            PlayerSequences::default()
        }
    };
    let player_sequences = player_sequences.with_slayer(Arc::new(
        PlayerSlayer::load(&layout).map_err(|error| runner_table(&error))?,
    ));
    // Only the combat rows and the player content stay; the rest of the bundle is dropped here.
    let combat = Arc::new(
        CombatData::from_tables(&bundle.tables, &config.combat.rows())?
            .with_player_attacks(player_attacks)
            .with_player_abilities(player_abilities)
            .with_player_cage(Arc::new(player_cage), Arc::new(fragment_states))
            .with_player_sequences(player_sequences),
    );
    let creature_animations = match CreatureAnimations::load(&layout) {
        Ok(table) => {
            tracing::info!(creatures = table.len(), "creature animation table");
            table
        }
        Err(error) => {
            tracing::warn!(%error, "no creature animation table: mobs move without animations");
            CreatureAnimations::default()
        }
    };
    let (mob_looks, look_assets, slice_vitals, standing) = match MobPrefabs::load(&layout) {
        Ok(prefabs) => {
            let (looks, skipped) = MobLooks::of(&prefabs);
            let looks = looks
                .with_spawned_slices(creature_animations.spawned())
                .with_variants(
                    bundle
                        .tables
                        .vitals_level_variant_data
                        .iter()
                        .flat_map(|table| &table.rows)
                        .map(|row| {
                            (
                                nw_formats::objectstream::lowercase_crc32(&row.vitals_id),
                                nw_formats::objectstream::lowercase_crc32(&row.base_vitals_id),
                            )
                        }),
                );
            let borrowed = looks.spawned_assets().count();
            tracing::info!(prefabs = looks.len(), skipped, borrowed, "mob prefab table");
            let mut assets = prefabs.default_assets().collect::<LookAssets>();
            assets.extend(looks.spawned_assets());
            (
                looks,
                assets,
                // A summon of an object's slice spawns no mob.
                prefabs
                    .iter()
                    .filter(|(_, prefab)| !prefab.is_object())
                    .map(|((vitals_id, asset), _)| (asset, vitals_id))
                    .collect::<SliceVitals>(),
                prefabs
                    .iter()
                    .filter(|(_, prefab)| prefab.stands())
                    .map(|((_, asset), _)| asset)
                    .collect::<Vec<_>>(),
            )
        }
        Err(error) => {
            tracing::warn!(%error, "no mob prefab table: mobs are not shown to clients");
            (
                MobLooks::default(),
                LookAssets::new(),
                SliceVitals::new(),
                Vec::new(),
            )
        }
    };
    let dungeon_scripts = match DungeonScripts::load(&layout) {
        Ok(scripts) => {
            tracing::info!(game_modes = scripts.game_modes.len(), "dungeon scripts");
            scripts
        }
        Err(error) => {
            tracing::warn!(%error, "no dungeon scripts: instances run without encounters");
            DungeonScripts::default()
        }
    };
    log_memory("combat tables, mob looks and dungeon scripts");
    let mob_ai = match MobAi::load(
        &layout,
        world_file
            .waypoint_tasks()
            .chain(dungeon_scripts.waypoint_tasks()),
        config.mob_ai,
        look_assets.clone(),
    ) {
        Ok(ai) => {
            let data = ai.data();
            tracing::info!(
                trees = data.trees.len(),
                archetypes = data.archetypes.len(),
                creatures = data.creatures.len(),
                "AI data"
            );
            ai
        }
        Err(error) => {
            // Live 2026-11-27: a server ran with an AI data file of an older schema, and its mobs
            // stood still; only this line said so.
            tracing::error!(
                %error,
                "no AI data: every mob stands at its spawn; make the file again with `content-tool ai-data`"
            );
            MobAi::new(AiData::default(), config.mob_ai, look_assets)
        }
    }
    .with_slice_vitals(slice_vitals)
    .with_standing(standing);
    log_memory("AI data");
    let tutorial_level = match FtueLevel::load(&layout) {
        Ok(level) => {
            tracing::info!(
                statics = level.statics.entities.len(),
                assets = level.assets.len(),
                "tutorial level entities"
            );
            level
        }
        Err(error) => {
            tracing::warn!(%error, "no tutorial level entity table: the tutorial's level entities are not sent");
            FtueLevel::default()
        }
    };
    let mut content = PlayerContent::new(
        &bundle.tables,
        mob_looks,
        creature_animations,
        tutorial_level,
        &world_file,
        gameplay,
        config.resets,
    );
    content.asset_solids =
        AssetSolids::of(&deferred_level, &collision, &content.tutorial_level.assets);
    content.slice_solids = SliceSolids::of(&deferred_level, &collision);
    content.trading_post = config.trading_post.clone();
    content.store = store_table(&bundle.tables, &bundle.text);
    content.shop = load_shop(&config.edge_config)?;
    for entitlement in content.shop.mount_prices.keys() {
        if content.store.mount_of(entitlement).is_none() {
            tracing::warn!(
                entitlement,
                "[shop] mount_prices names no store mount: left out"
            );
        }
    }
    content.start_tools = config.start_tools()?;
    for tool in &content.start_tools {
        if content.kits.item(&tool.item).is_none() {
            tracing::warn!(item = %tool.item, "start tool is no item of the data: left out");
        }
    }
    content.dungeon_scripts = dungeon_scripts;
    content.catacomb_tiles = match CatacombTiles::load(&layout) {
        Ok(tiles) => {
            tracing::info!(variations = tiles.by_variation.len(), "catacombs tiles");
            tiles
        }
        Err(error) => {
            tracing::warn!(%error, "no catacombs tiles: a catacombs run has no tile entities");
            CatacombTiles::default()
        }
    };
    content.catacomb_solids =
        CatacombSolids::of(&deferred_level, &collision, &content.catacomb_tiles);
    if !content.catacomb_tiles.by_variation.is_empty() {
        tracing::info!(
            art_tiles = content.catacomb_solids.art_tiles(),
            "catacombs tile solids"
        );
    }
    content.camp_slices = match CampSlices::load(&layout) {
        Ok(slices) => {
            tracing::info!(
                slices = slices.len(),
                blueprints = content.camps.len(),
                "camp slices"
            );
            slices
        }
        Err(error) => {
            tracing::warn!(%error, "no camp slices: no camp can be placed");
            CampSlices::default()
        }
    };
    let slice_animations = SliceAnimations::load(&layout).map_err(|error| runner_table(&error))?;
    content.interaction_animations = ObjectAnimations::build(
        &world_file,
        &slice_animations,
        &start_fragments(&bundle.tables),
    );
    tracing::info!(
        slices = slice_animations.by_slice.len(),
        objects = content.interaction_animations.len(),
        "interaction animations: the beds, chairs, rugs and pets a player can use"
    );
    let mut spawn_looks = match AliasSpawners::load(&layout) {
        Ok(spawners) => {
            let looks = SpawnLooks::of(&spawners, &world_file.level.name, &world_file.vitals);
            tracing::info!(
                spawners = looks.merged(),
                extra_spawns = looks.dropped(),
                unmatched = looks.unmatched(),
                "alias spawners: one mob each, of a look picked at each spawn"
            );
            looks
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "no alias spawners: such a spawner spawns one mob per alias entry, all of one look; make the file with `content-tool alias-spawners`"
            );
            SpawnLooks::default()
        }
    };
    if let Some(encounters) = &random_encounters {
        let (masters, unmatched) =
            EncounterSpawns::of(encounters, &world_file.level.name, &world_file.vitals);
        let dropped = keep_picked_choices(&mut spawn_looks, &masters, day_seed());
        tracing::info!(
            masters = masters.len(),
            dropped_spawns = dropped,
            unmatched_choices = unmatched,
            "random encounters: one scene each, picked by weight"
        );
        let held = encounters.held_spawns(&world_file.level.name, &world_file.vitals);
        tracing::info!(
            spawners = encounters.held.len(),
            dropped_spawns = held.len(),
            "spawners held at load (inactive, behind a schedule or of a random encounter scene): their mobs do not stand from the start"
        );
        spawn_looks.drop_spawns(held);
    }
    content.spawn_looks = Arc::new(spawn_looks);
    content.seasonal_spawns = match nw_world::seasonal_spawns::SeasonalSpawns::load(&layout) {
        Ok(spawns) => {
            tracing::info!(groups = spawns.groups.len(), "seasonal spawn groups");
            spawns
        }
        Err(error) => {
            tracing::warn!(%error, "no seasonal spawn groups: no seasonal object spawns");
            nw_world::seasonal_spawns::SeasonalSpawns::default()
        }
    };
    content.structure_boxes = match nw_world::structure_boxes::StructureBoxes::load(&layout) {
        Ok(boxes) => {
            tracing::info!(boxes = boxes.boxes.len(), "structure hit boxes");
            boxes
        }
        Err(error) => {
            tracing::warn!(%error, "no structure hit boxes: structures take hits at their spawn");
            nw_world::structure_boxes::StructureBoxes::default()
        }
    };
    content.claim_plots = match ClaimPlots::load(&layout) {
        Ok(plots) => {
            let placed = plots.placed(&world_file.capitals);
            tracing::info!(slices = plots.len(), placed = placed.len(), "claim plots");
            placed
        }
        Err(error) => {
            tracing::warn!(%error, "no claim plots: no land claim entity is shown");
            Vec::new()
        }
    };
    content.music_charts = match MusicCharts::load(&layout) {
        Ok(charts) => {
            tracing::info!(charts = charts.len(), "music charts");
            charts
        }
        Err(error) => {
            tracing::warn!(%error, "no music charts: each played note counts as missed");
            MusicCharts::default()
        }
    };
    content.quick_course_paths = match QuickCoursePaths::load(&layout) {
        Ok(paths) => {
            tracing::info!(courses = paths.len(), "quick course paths");
            paths
        }
        Err(error) => {
            tracing::warn!(%error, "no quick course paths: no course can be ridden");
            QuickCoursePaths::default()
        }
    };
    content.town_props =
        match nw_content::town_props::TownProps::load(&layout, nw_content::layout::TOWN_PROPS) {
            Ok(props) => {
                tracing::info!(props = props.len(), "town props");
                props
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "no town props: station buildings, lights and house plots do not show"
                );
                nw_content::town_props::TownProps::default()
            }
        };
    content.town_stations = match nw_content::town_stations::TownStations::load(&layout) {
        Ok(stations) => {
            tracing::info!(slots = stations.slots().len(), "town stations");
            stations
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "no town stations: the settlements have no crafting or refining station"
            );
            nw_content::town_stations::TownStations::default()
        }
    };
    content.encounter_roots =
        match nw_content::town_props::TownProps::load(&layout, nw_content::layout::ENCOUNTER_ROOTS)
        {
            Ok(roots) => {
                tracing::info!(slices = roots.len(), "encounter roots");
                roots
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "no encounter roots: the world events show no encounter states"
                );
                nw_content::town_props::TownProps::default()
            }
        };
    content.encounter_objects = match nw_content::town_props::TownProps::load(
        &layout,
        nw_content::layout::ENCOUNTER_OBJECTS,
    ) {
        Ok(objects) => {
            tracing::info!(slices = objects.len(), "encounter start objects");
            objects
        }
        Err(error) => {
            tracing::warn!(
                %error,
                "no encounter start objects: world events that wait for one do not go on"
            );
            nw_content::town_props::TownProps::default()
        }
    };
    content.entrance_entities = match nw_content::dungeon_entrances::DungeonEntrances::load(&layout)
    {
        Ok(table) => {
            let entities = crate::player_content::entrance_entities(&world_file, &table);
            tracing::info!(
                slices = table.len(),
                entities = entities.len(),
                "dungeon entrances"
            );
            entities
        }
        Err(error) => {
            tracing::warn!(%error, "no dungeon entrances: no entrance shows its runs");
            Vec::new()
        }
    };
    content.war_boards =
        nw_world::sign_boards::sign_boards(&world_file, nw_world::sign_boards::WAR_BOARD_SLICE);
    content.town_boards =
        nw_world::sign_boards::sign_boards(&world_file, nw_world::sign_boards::TOWN_BOARD_SLICE);
    tracing::info!(
        war = content.war_boards.len(),
        town = content.town_boards.len(),
        "sign boards"
    );
    content.level_doors = match nw_content::level_doors::LevelDoors::load(&layout, &config.level) {
        Ok(doors) => {
            tracing::info!(doors = doors.len(), "level doors");
            doors
        }
        Err(error) => {
            tracing::info!(%error, "no level doors: no door capital of this level is shown");
            nw_content::level_doors::LevelDoors::default()
        }
    };
    content.level_door_frames =
        nw_world::door_frames::DoorFrames::of_level(&content.level_doors, &world_file.capitals);
    content.war_forts = match nw_content::war_forts::WarForts::load(&layout) {
        Ok(forts) => {
            tracing::info!(forts = forts.len(), "war forts");
            forts
        }
        Err(error) => {
            tracing::warn!(%error, "no war forts table: no war instance runs on this sim");
            nw_content::war_forts::WarForts::default()
        }
    };
    content.outpost_structures = match nw_content::outpost_structures::OutpostStructures::load(
        &layout,
    ) {
        Ok(structures) => {
            tracing::info!(slices = structures.len(), "outpost structures");
            structures
        }
        Err(error) => {
            tracing::warn!(%error, "no outpost structures table: Outpost Rush has no structures");
            nw_content::outpost_structures::OutpostStructures::default()
        }
    };
    content.invasion_forts = match nw_content::invasion_forts::InvasionForts::load(&layout) {
        Ok(forts) => {
            tracing::info!(forts = forts.len(), "invasion forts");
            forts
        }
        Err(error) => {
            tracing::warn!(%error, "no invasion forts table: no invasion runs on this sim");
            nw_content::invasion_forts::InvasionForts::default()
        }
    };
    content.spell_slices = match nw_content::spell_slices::SpellSlices::load(&layout) {
        Ok(slices) => {
            tracing::info!(spells = slices.len(), "spell slices");
            slices
        }
        Err(error) => {
            tracing::warn!(%error, "no spell slices: a cast spell shows nothing");
            nw_content::spell_slices::SpellSlices::default()
        }
    };
    content.effect_areas = match nw_world::effect_areas::EffectAreas::load(&layout) {
        Ok(mut areas) => {
            areas.levels.retain(|level, _| *level == config.level);
            tracing::info!(
                areas = areas.len(),
                "status effect areas of the level and spells"
            );
            areas
        }
        Err(error) => {
            tracing::warn!(%error, "no status effect areas: no level area or spell gas afflicts");
            nw_world::effect_areas::EffectAreas::default()
        }
    };
    content.ability_instances =
        match nw_content::ability_instances::AbilityInstanceTable::load(&layout) {
            Ok(table) => {
                tracing::info!(slices = table.len(), "ability instance types");
                table
            }
            Err(error) => {
                tracing::warn!(%error, "no ability instance types: no placed ability is tracked");
                nw_content::ability_instances::AbilityInstanceTable::default()
            }
        };
    content.shot_entities = match nw_content::shot_entities::ShotEntities::load(&layout) {
        Ok(shots) => {
            tracing::info!(damage_rows = shots.len(), "shot entities");
            shots
        }
        Err(error) => {
            tracing::warn!(%error, "no shot entities: no player sees a shot fly");
            nw_content::shot_entities::ShotEntities::default()
        }
    };
    content.dungeon_gates = match nw_content::dungeon_gates::DungeonGates::load(&layout) {
        Ok(gates) => {
            tracing::info!(gates = gates.gate_count(), "dungeon gates");
            gates
        }
        Err(error) => {
            tracing::warn!(%error, "no dungeon gates: an instance shows no gate or door");
            nw_content::dungeon_gates::DungeonGates::default()
        }
    };
    content.dungeon_gate_rules = match nw_content::dungeon_gates::GateRules::load(&layout) {
        Ok(rules) => {
            tracing::info!(levels = rules.levels.len(), "dungeon gate rules");
            rules
        }
        Err(error) => {
            tracing::warn!(%error, "no dungeon gate rules: every gate is open from the start");
            nw_content::dungeon_gates::GateRules::default()
        }
    };
    tracing::info!(
        tradable_items = content.trading.len(),
        trading_tax = content.trading_post.trading_tax,
        posting_fees = content.trading_post.posting_fees.len(),
        shop_offers = content.shops.len(),
        "trading post and shop rules"
    );
    if content.trading.is_empty() {
        tracing::warn!("no tradable items in the content: the trading post takes no order");
    }
    if content.shops.is_empty() {
        tracing::warn!("no shop offers in the content: the shops sell nothing");
    }
    tracing::info!(
        assets = content.asset_solids.solid_assets(),
        "tutorial asset entities with solids"
    );
    match LevelQuestVolumes::load(&layout, &config.level) {
        Ok(file) => {
            tracing::info!(
                volumes = file.volumes.len(),
                unread = file.unread.len(),
                "level quest volumes"
            );
            content.set_quest_volumes(file.volumes);
        }
        Err(error) => tracing::warn!(
            %error,
            "no quest volumes: each trigger area waits around its location"
        ),
    }
    match LevelTerritoryAreas::load(&layout, &config.level) {
        Ok(file) => {
            tracing::info!(shapes = file.areas.len(), "level territory areas");
            content.territory_map =
                crate::territory_map::TerritoryMap::of(file.areas, &bundle.tables);
        }
        Err(error) => tracing::warn!(
            %error,
            "no territory areas: no player is in a zone, area or point of interest"
        ),
    }
    content.quest_guide = crate::quest_walk::quest_guide(&world_file, &bundle.tables, &content);
    log_memory("player content");
    let content = Arc::new(content);
    tracing::info!(
        disabled_items = content.disabled_items.len(),
        "items of the disabled item classes"
    );
    if let Some(rules) = &content.loot_limits {
        tracing::info!(
            applied = rules.limits.len(),
            unknown_reset = ?rules.limits.unknown_reset(),
            "loot limits; those of an unknown reset are not applied"
        );
    }
    tracing::info!(objects = content.quest_objects.len(), "level quest objects");
    match &content.tutorial_quest {
        Some(quest) => tracing::info!(tasks = quest.len(), "tutorial quest"),
        None => tracing::warn!("no tutorial quest: the tutorial ends at its exit"),
    }
    log_memory("all content");
    let design = match DesignData::load(&layout) {
        Ok(mut data) => data.levels.remove(&config.level).unwrap_or_default(),
        Err(error) => {
            tracing::warn!(%error, "no design data: no scripts or events");
            LevelDesign::default()
        }
    };
    tracing::info!(
        scripts = design.scripts.len(),
        events = design.events.len(),
        "design scripts and events"
    );
    Ok(LoadedLevel {
        ground: Arc::new(ground),
        mob_ground: Arc::new(mob_ground),
        combat,
        content,
        design,
        mob_ai: Arc::new(mob_ai),
    })
}

/// Logs the gameplay values: those the sim applies, and those kept for systems it does not
/// have yet.
/// The memory the process holds after start step `step` goes to the log, so a start shows
/// which load takes it (2026-11-27: an open world sim holds 2.2 GB at its start, and a tester's
/// PC with four of them ran out of memory). Only where the system gives the number (Linux).
fn log_memory(step: &str) {
    if let Some(resident_mb) = resident_mb() {
        tracing::info!(step, resident_mb, "memory after start step");
    }
}

/// The resident memory of this process in MB (`VmRSS` of `/proc/self/status`).
fn resident_mb() -> Option<u64> {
    const FIELD: &str = "VmRSS:";
    const KB_PER_MB: u64 = 1024;
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix(FIELD))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(kb / KB_PER_MB)
}

fn log_gameplay(gameplay: &GameplayConfig) {
    tracing::info!(
        character_xp = gameplay.xp.character,
        progression_xp = ?gameplay.xp.progression,
        disabled_item_classes = ?gameplay.disabled_item_classes,
        wallet_cap = ?gameplay.wallet_cap,
        datatable_overrides = gameplay.datatable_overrides.len(),
        "remote config gameplay values applied"
    );
    tracing::info!(
        paid_loadouts = ?gameplay.paid_loadouts,
        territory_entry_requirement = ?gameplay.territory_entry_requirement,
        storage_search = ?gameplay.storage_search,
        house_level_reqs = ?gameplay.house_level_reqs,
        transmog_own_all = ?gameplay.transmog_own_all,
        red_button = ?gameplay.red_button,
        schedule_overrides = ?gameplay.schedule_overrides,
        seasons = ?gameplay.seasons,
        game_modes = ?gameplay.game_modes,
        company_only_war_slots = ?gameplay.company_only_war_slots,
        twitch_system = ?gameplay.twitch_system,
        "remote config gameplay values loaded for systems not built yet"
    );
}

/// The database passwords from the environment.
struct DatabasePasswords {
    world: String,
    global: String,
}

/// The value of secret variable `name`; a missing or empty one is an error.
fn secret(name: &str) -> Result<String, RunError> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RunError::MissingSecret(name.to_owned()))
}

/// The world settings, the combat settings and the design AI of the spawns of a sim.
pub type WorldParts = (WorldSettings, CombatSettings, Arc<[Option<SpawnAi>]>);

/// The world settings and the mobs of the sim of `config` on `level`: the level's spawns that
/// its role runs, with their design AI.
///
/// # Errors
///
/// Returns [`RunError`] when the world settings of `config` are not valid.
pub fn world_parts(config: &SimConfig, level: &LoadedLevel) -> Result<WorldParts, RunError> {
    let world_file = level.ground.terrain();
    let spawn_looks = &level.content.spawn_looks;
    let level_spawns = spawns_of_level(&config.level, &spawn_looks.kept(&world_file.vitals));
    let scripted_at = if config.role == SimRole::OpenMap {
        script_encounter_places(&level.content.dungeon_scripts, &config.level)
    } else {
        Vec::new()
    };
    let scripted =
        config.role == SimRole::Instance && level.content.dungeon_scripts.has_level(&config.level);
    let all_ai = spawn_looks.kept(&resolve_ai(world_file, &level.mob_ai)[..]);
    let (script_spawns, script_ai) = if scripted {
        without_script_mob_copies(
            &level_spawns,
            &all_ai,
            level
                .content
                .dungeon_scripts
                .game_modes
                .values()
                .filter(|script| script.level == config.level)
                .flat_map(|script| &script.encounters),
        )
    } else {
        (level_spawns.to_vec(), all_ai.to_vec())
    };
    let (spawns, spawn_ai) = sim_spawns(
        &script_spawns,
        &script_ai,
        SpawnFilter {
            scripted,
            open_map: config.role == SimRole::OpenMap,
            kill_types: &level.content.kill_types,
            scripted_at: &scripted_at,
        },
    );
    tracing::info!(
        spawns = spawns.len(),
        left_out = level_spawns.len() - spawns.len(),
        "mob spawns; the encounter spawns the open map does not run are left out"
    );
    tracing::info!(
        own_state_lead = config.own_state_lead_records(),
        "own state numbers"
    );
    let world = config.world_settings(
        level_bounds(&world_file.level),
        world_file.level.ocean_level,
        &level.content.instances,
    )?;
    let mut combat =
        config.combat_settings(Arc::clone(&level.combat), spawns, Arc::clone(&level.mob_ai));
    combat.world_mobs_respawn = config.world_mobs_respawn(&level.content.instances);
    Ok((world, combat, spawn_ai))
}

/// The places of the encounters of every script on `level`: the level's own script (the open
/// map runs it and spawns their mobs) and the scripts of the instances on the same level (an
/// instance sim runs them). The open map leaves the encounter spawns of their groups out.
/// Observed (retail `12a_msq_24_defeatgawain` ledger): `Lost_Monarch`, the boss of the
/// `QuestGawain` encounter at 6856.2 2932.4, shows only inside the trial (139.9 to 312.4 s);
/// before and after it only `Lost_Knight_Bow_12MB05` and `Lost_Knight_Tank_12MB05` stand there.
/// Live 2026-12-08: the open map spawned the trial's two Lost Monarchs at its door, and they hit
/// players outside it.
fn script_encounter_places(scripts: &DungeonScripts, level: &str) -> Vec<[f32; 3]> {
    scripts
        .game_modes
        .values()
        .filter(|script| script.level == level)
        .flat_map(|script| &script.encounters)
        .map(|encounter| encounter.position)
        .collect()
}

/// How near a script encounter a plain level spawn (not `IsEncounter`) of a mob of that
/// encounter stands when it is a copy of it, m. Observed: `nw_dungeon_greatcleave_00` holds two
/// plain spawns of `Evil_Knight_Heavy_CommanderLoth_Boss` at 876.58 866.99, 2.8 m from the
/// `LothBoss` encounter (873.92 867.95). Inferred: a little more than that distance.
const SCRIPT_MOB_COPY_M: f32 = 5.0;

/// The spawns of `spawns` (with their overrides `ai`, in spawn order) without the plain spawns
/// of a mob of one of `encounters` near that encounter ([`SCRIPT_MOB_COPY_M`]): the script
/// spawns that mob itself. Observed: every retail run of Glacial Tarn's last encounter shows one
/// Commander Loth beside the ice torso (`Glacial-964a...` 822.8 s; `dungeon_great_cleave-springs`
/// 1835.4, 1999.3, 2742.1 s after each reset), where an instance sim with the plain spawns had
/// three (live 2026-11-25 13:41Z: bots killed two copies of 586,328 health that ended nothing).
fn without_script_mob_copies<'a>(
    spawns: &[VitalsSpawn],
    ai: &[Option<SpawnAi>],
    encounters: impl Iterator<Item = &'a Encounter>,
) -> (Vec<VitalsSpawn>, Vec<Option<SpawnAi>>) {
    let script_mobs: Vec<(u32, [f32; 3])> = encounters
        .flat_map(|encounter| {
            encounter
                .targets
                .iter()
                .flat_map(|target| &target.slices)
                .flat_map(TargetSlice::mobs)
                .map(|mob| (lowercase_crc32(&mob.vitals_id), encounter.position))
        })
        .collect();
    spawns
        .iter()
        .enumerate()
        .filter(|(_, spawn)| {
            spawn.is_encounter
                || !script_mobs.iter().any(|(vitals, at)| {
                    *vitals == spawn.vitals_id
                        && (spawn.position[0] - at[0]).hypot(spawn.position[1] - at[1])
                            <= SCRIPT_MOB_COPY_M
                })
        })
        .map(|(index, spawn)| (spawn.clone(), ai.get(index).cloned().flatten()))
        .unzip()
}

async fn serve_async(
    config: SimConfig,
    passwords: DatabasePasswords,
    level: LoadedLevel,
) -> Result<(), RunError> {
    let db = nw_db::connect(&config.world_database, &passwords.world)
        .await
        .map_err(RunError::Database)?;
    check_schema(&db, &WORLD_MIGRATOR).await?;
    let global = nw_db::connect(&config.global_database, &passwords.global)
        .await
        .map_err(RunError::Database)?;
    check_schema(&global, &GLOBAL_MIGRATOR).await?;
    let bus = Bus::connect(&config.nats_url).await?;
    PrometheusBuilder::new()
        .with_http_listener(config.metrics_listen)
        .set_buckets_for_metric(
            Matcher::Full(METRIC_HANDOFF_SECONDS.to_owned()),
            &LATENCY_BUCKETS_SECONDS,
        )
        .and_then(|builder| {
            builder.set_buckets_for_metric(
                Matcher::Full(METRIC_HANDOFF_TAKE_SECONDS.to_owned()),
                &LATENCY_BUCKETS_SECONDS,
            )
        })
        .and_then(|builder| {
            builder.set_buckets_for_metric(
                Matcher::Full(METRIC_TICK_SECONDS.to_owned()),
                &LATENCY_BUCKETS_SECONDS,
            )
        })
        .and_then(|builder| {
            builder.set_buckets_for_metric(
                Matcher::Full(METRIC_TICK_PART_SECONDS.to_owned()),
                &LATENCY_BUCKETS_SECONDS,
            )
        })
        .and_then(|builder| {
            builder.set_buckets_for_metric(
                Matcher::Full(METRIC_SNAPSHOT_SECONDS.to_owned()),
                &LATENCY_BUCKETS_SECONDS,
            )
        })
        .and_then(PrometheusBuilder::install)
        .map_err(|error| RunError::Metrics(error.to_string()))?;
    tracing::info!(sim = %config.sim_id, world = %config.world_id, level = %config.level, "serving");
    let (world, combat, spawn_ai) = world_parts(&config, &level)?;
    let _live_settings = crate::igw_live_settings::watch(
        config.world_id, config.sim_id.to_string(), config.logging_mining_duration_percent,
    );
    let _events = crate::igw_events::watch(config.world_id.to_string(), config.sim_id.to_string());
    let settings = LoopSettings {
        sim_id: config.sim_id.clone(),
        world_id: config.world_id,
        level: config.level.clone(),
        world,
        handoff_timeout: std::time::Duration::from_millis(config.handoff_timeout_ms),
        forward_ttl_ms: config.forward_ttl_ms,
        save_interval: std::time::Duration::from_millis(config.save_interval_ms),
        heartbeat_interval: std::time::Duration::from_millis(config.heartbeat_interval_ms),
        heartbeat_misses: config.heartbeat_misses,
        mob_ai: spawn_ai,
        combat,
        design: Arc::new(level.design),
        leaderboard_calendar: config.leaderboard_calendar()?,
        content: level.content,
        snapshot_interval: (config.admin.snapshot_interval_ms != 0)
            .then(|| std::time::Duration::from_millis(config.admin.snapshot_interval_ms)),
        tail_trace: config.tail_trace.clone(),
        maintenance_marks_s: config.maintenance_marks_s.clone(),
    };
    let shutdown = async {
        // A failed signal handler means sim runs until killed.
        let _ = nw_common::shutdown::stop_signal().await;
    };
    let databases = Databases { world: db, global };
    tracing::info!(on = config.mob_walk_map, "mob walk map");
    Ok(serve_loop(
        settings,
        level.ground,
        Arc::new(WalkMapGround::new(
            level.mob_ground,
            MOB_BODY,
            config.mob_walk_map,
        )),
        bus,
        databases,
        shutdown,
    )
    .await?)
}

#[cfg(test)]
mod tests {
    use nw_world::dungeon_scripts::{Target, TargetMob};

    use super::*;

    /// Retail `12a_msq_24_defeatgawain` (see [`script_encounter_places`]): the open map leaves
    /// out the `QuestGawain` trial's Lost Monarchs at its altar and keeps the Lost Knights that
    /// stand there in the open world.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_open_map_leaves_the_soul_trial_boss_to_its_instance() {
        use nw_world::dungeon_scripts::OPEN_WORLD_LEVEL;
        /// The `QuestGawain` encounters' place (data, build 25810808).
        const GAWAIN_ALTAR: [f32; 2] = [6_856.175, 2_932.424_3];
        /// The reach of the retail ledger's mob list around the altar.
        const NEAR_M: f32 = 40.0;
        /// The vitals of both encounters' boss (`lost_monarch_instance` and its daily form).
        const LOST_MONARCHS: [&str; 1] = ["Lost_Monarch"];
        const LOST_KNIGHTS: [&str; 2] = ["Lost_Knight_Bow_12MB05", "Lost_Knight_Tank_12MB05"];
        let layout = nw_content::layout::repo_layout();
        let scripts = DungeonScripts::load(&layout).expect("dungeon scripts file");
        let world = nw_world::WorldFile::load(&layout, OPEN_WORLD_LEVEL).expect("world file");
        let places = script_encounter_places(&scripts, OPEN_WORLD_LEVEL);
        let near: Vec<&VitalsSpawn> = world
            .vitals
            .iter()
            .filter(|spawn| {
                (spawn.position[0] - GAWAIN_ALTAR[0]).hypot(spawn.position[1] - GAWAIN_ALTAR[1])
                    <= NEAR_M
            })
            .collect();
        let kept = |names: &[&str]| -> (usize, usize) {
            let crcs: Vec<u32> = names.iter().map(|name| lowercase_crc32(name)).collect();
            let of_names: Vec<&&VitalsSpawn> = near
                .iter()
                .filter(|spawn| crcs.contains(&spawn.vitals_id))
                .collect();
            let kept = of_names
                .iter()
                .filter(|spawn| !crate::mobs::in_scripted_group(spawn, &places))
                .count();
            (of_names.len(), kept)
        };
        let (monarchs, monarchs_kept) = kept(&LOST_MONARCHS);
        assert!(
            monarchs > 0,
            "the level spawns the trial's boss at its altar"
        );
        assert_eq!(monarchs_kept, 0, "no Lost Monarch stands in the open world");
        let (knights, knights_kept) = kept(&LOST_KNIGHTS);
        assert!(knights > 0, "the Lost Knights stand near the altar");
        assert_eq!(knights_kept, knights, "every Lost Knight stays");
    }

    /// Glacial Tarn's `LothBoss` (data, build 25810808): the encounter at 873.92 867.95 spawns
    /// Commander Loth; the level also holds two plain spawns of him 2.8 m from it, which go, and
    /// its encounter spawn and a plain spawn of another row stay.
    #[test]
    fn a_plain_level_copy_of_a_script_encounter_s_mob_is_left_out() {
        const LOTH: &str = "Evil_Knight_Heavy_CommanderLoth_Boss";
        const OTHER: &str = "AncientGuardian_Reaver";
        let encounter = Encounter {
            position: [873.92, 867.95, 253.76],
            targets: vec![Target {
                name: LOTH.to_owned(),
                slices: vec![TargetSlice {
                    mob: Some(TargetMob {
                        vitals_id: LOTH.to_owned(),
                        ..TargetMob::default()
                    }),
                    ..TargetSlice::default()
                }],
            }],
            ..Encounter::default()
        };
        let spawn = |vitals: &str, position: [f32; 3], is_encounter: bool| VitalsSpawn {
            vitals_id: lowercase_crc32(vitals),
            position,
            is_encounter,
            ..VitalsSpawn::default()
        };
        let copy = [876.58, 866.99, 240.52];
        let spawns = [
            spawn(LOTH, copy, false),
            spawn(LOTH, encounter.position, true),
            spawn(OTHER, copy, false),
            spawn(LOTH, copy, false),
            spawn(LOTH, [976.58, 866.99, 240.52], false),
        ];
        let ai = vec![None; spawns.len()];
        let (kept, kept_ai) = without_script_mob_copies(&spawns, &ai, std::iter::once(&encounter));
        assert_eq!(
            kept,
            [spawns[1].clone(), spawns[2].clone(), spawns[4].clone()]
        );
        assert_eq!(kept_ai.len(), kept.len());
    }
}

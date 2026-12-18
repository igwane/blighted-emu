// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only diagnostic of the installed fauna AI on a flat test surface.
//! Usage: cargo run --locked --release -p sim --example igw-fauna-check -- [content-dir] [build]

use std::path::PathBuf;

use nw_ai::AiData;
use nw_ai::node::NodeKind;
use nw_content::layout::ContentLayout;
use nw_sim_core::test_support::FlatGround;
use nw_sim_core::{Position, Seen};
use sim::mob_ai::{AiRates, LookAssets, MobAi, Surroundings, TreeMind};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let content = args
        .next()
        .or_else(|| std::env::var_os("NW_CONTENT_DIR"))
        .map_or_else(|| PathBuf::from("local-data/content"), PathBuf::from);
    let build = args
        .next()
        .map_or_else(|| "25810808".to_owned(), |arg| arg.to_string_lossy().into_owned());
    let layout = ContentLayout::new(content, &build);
    let installed = AiData::load(&layout)?;
    if std::env::var_os("IGW_FAUNA_DETAIL").is_some() {
        return detailed(&installed);
    }
    let ai = MobAi::new(installed, AiRates::default(), LookAssets::new());
    let data = ai.data();
    println!(
        "AI: {} trees, {} archetypes, {} creatures",
        data.trees.len(),
        data.archetypes.len(),
        data.creatures.len()
    );

    let start = Position { x: 100.0, y: 100.0, z: 50.0 };
    let player = Position { x: 103.0, y: 100.0, z: 50.0 };
    let seen = [Seen { entity: 7, position: player }];
    let ground = FlatGround(start.z);

    for (index, arch) in data.archetypes.iter().enumerate() {
        let slice = data.name(arch.slice);
        let basename = slice.rsplit('/').next().unwrap_or(slice);
        if !basename.contains("rabbit") && !basename.contains("turkey") {
            continue;
        }
        let archetype = u32::try_from(index)?;
        let passive = data
            .key("Is_Passive")
            .and_then(|key| arch.config_value(key));
        println!(
            "\n{slice} [arch={archetype}] passive={passive:?} ambient={:?} combat={:?}",
            arch.ambient_vision, arch.combat_vision
        );
        for tree in &arch.trees {
            let has_root = tree
                .tree
                .and_then(|index| data.trees.get(index as usize))
                .is_some_and(|tree| tree.root.is_some());
            println!(
                "  tree={} available={} root={has_root}",
                data.name(tree.path), tree.tree.is_some()
            );
        }
        for nav in &arch.nav_configs {
            let kind = data.name(nav.kind);
            if kind.to_ascii_lowercase().contains("flee") {
                println!("  nav={kind} max_speed={:.2} m/s", nav.max_speed);
            }
        }
        let Some(mut mind) = TreeMind::new(&ai, archetype, start, 0.0, 1, None) else {
            println!("  RESULT: no runnable tree");
            continue;
        };
        let mut at = start;
        let mut detected = false;
        let mut max_move = 0.0_f32;
        let mut max_separation = start.horizontal_distance(player);
        for now_ms in (0_u64..=12_000).step_by(33) {
            let around = Surroundings {
                now_ms,
                seen: &seen,
                ground: &ground,
                health_share: 1.0,
                entity: 1,
                tagged: &[],
                held: None,
                paths: None,
            };
            let _ = mind.step(&ai, &mut at, &around);
            detected |= mind.target().is_some();
            max_move = max_move.max(at.horizontal_distance(start));
            max_separation = max_separation.max(at.horizontal_distance(player));
        }
        println!(
            "  RESULT: detected={detected} max_move={max_move:.2}m max_player_distance={max_separation:.2}m"
        );
    }
    Ok(())
}

/// Compare candidate causes in memory, never writing content or changing the running sim.
fn detailed(installed: &AiData) -> Result<(), Box<dyn std::error::Error>> {
    let flee = installed.name_id("Flee").ok_or("no Flee navigation kind")?;
    let selected: Vec<u32> = installed.archetypes.iter().enumerate()
        .filter(|(_, arch)| {
            matches!(
                installed.name(arch.slice),
                "slices/characters/turkey.dynamicslice" | "slices/characters/rabbit_spotted.dynamicslice"
            )
        })
        .map(|(index, _)| u32::try_from(index))
        .collect::<Result<_, _>>()?;
    if selected.is_empty() {
        return Err("normal turkey/rabbit archetypes not found".into());
    }
    for &index in &selected {
        let arch = &installed.archetypes[index as usize];
        println!("PROFILE {}:", installed.name(arch.slice));
        for nav in &arch.nav_configs {
            if nav.kind == flee {
                println!("  FLEE_CONFIG {nav:?}");
            }
        }
    }
    for (index, node) in installed.nodes.iter().enumerate() {
        if let NodeKind::Navigation(nav) = &node.kind {
            if nav.motion.nav_config == Some(flee)
                && installed.name(node.name) == "FleeFromTarget"
            {
                println!(
                    "NODE {index} {}: nav_key={:?} task={:?} select={:?} speed={:?}",
                    installed.name(node.name),
                    nav.nav_key.map(|key| installed.key_name(key)),
                    nav.cage.task, nav.motion.select_position, nav.motion.max_speed
                );
            }
        }
    }
    for mode in ["original", "no-config-pick", "no-tree-pick", "straight-flee", "node-steering", "combat-vision"] {
        let mut data = installed.clone();
        if matches!(mode, "no-config-pick" | "straight-flee" | "node-steering") {
            for &index in &selected {
                let arch = &mut data.archetypes[index as usize];
                if mode == "node-steering" {
                    arch.nav_configs.retain(|nav| nav.kind != flee);
                } else {
                    for nav in &mut arch.nav_configs {
                        if nav.kind == flee {
                            nav.select_position = None;
                        }
                    }
                }
            }
        }
        if matches!(mode, "no-tree-pick" | "straight-flee" | "node-steering") {
            for node in &mut data.nodes {
                if let NodeKind::Navigation(nav) = &mut node.kind {
                    if nav.motion.nav_config == Some(flee) {
                        nav.nav_key = None;
                        nav.motion.select_position = None;
                    }
                }
            }
        }
        if mode == "combat-vision" {
            for &index in &selected {
                let arch = &mut data.archetypes[index as usize];
                arch.combat_vision = arch.ambient_vision;
            }
        }
        let ai = MobAi::new(data, AiRates::default(), LookAssets::new());
        for &index in &selected {
            probe(&ai, index, mode);
        }
    }
    Ok(())
}

fn probe(ai: &MobAi, index: u32, mode: &str) {
    let data = ai.data();
    let slice = data.name(data.archetypes[index as usize].slice);
    let start = Position { x: 100.0, y: 100.0, z: 50.0 };
    let player = Position { x: 103.0, y: 100.0, z: 50.0 };
    let seen = [Seen { entity: 7, position: player }];
    let ground = FlatGround(start.z);
    let Some(mut mind) = TreeMind::new(ai, index, start, 0.0, 1, None) else {
        println!("PROBE {mode} {slice}: no runnable tree");
        return;
    };
    let mut at = start;
    let mut detected = false;
    let mut max_move = 0.0_f32;
    let mut max_separation = start.horizontal_distance(player);
    let mut actions = std::collections::BTreeSet::new();
    for now_ms in (0_u64..=12_000).step_by(33) {
        let around = Surroundings {
            now_ms,
            seen: &seen,
            ground: &ground,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        };
        let _ = mind.step(ai, &mut at, &around);
        detected |= mind.target().is_some();
        max_move = max_move.max(at.horizontal_distance(start));
        max_separation = max_separation.max(at.horizontal_distance(player));
        if let Some(shown) = mind.shown()
            && let Some(action) = data.cage_actions.get(shown.action as usize)
        {
            actions.insert(data.name(action.action));
        }
    }
    println!(
        "PROBE {mode} {slice}: detected={detected} max_move={max_move:.2}m max_player_distance={max_separation:.2}m actions={actions:?}"
    );
}

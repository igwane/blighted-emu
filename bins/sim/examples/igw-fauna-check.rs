// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only diagnostic of the installed fauna AI on a flat test surface.
//! Usage: cargo run --locked --release -p sim --example igw-fauna-check -- [content-dir] [build]

use std::path::PathBuf;

use nw_ai::AiData;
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
    let ai = MobAi::new(AiData::load(&layout)?, AiRates::default(), LookAssets::new());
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

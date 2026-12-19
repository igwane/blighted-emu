// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only item relationships from the same merged content as the world and Gear.

use std::collections::{BTreeSet, HashMap, VecDeque};

use nw_content::Tables;
use nw_content::crafting::{IngredientKind, Recipes};
use nw_content::loot::LootSource;
use nw_formats::objectstream::lowercase_crc32;
use serde_json::{Value, json};

const MAX_RECIPES: usize = 40;
const MAX_CHOICES: usize = 16;
const MAX_LOOT: usize = 60;
const MAX_MOBS: usize = 40;
const TABLE_PREFIX: &str = "[LTID]";
const BUCKET_PREFIX: &str = "[LBID]";

fn key(kind: &str, id: &str) -> String {
    format!("{kind}:{}", id.trim().to_ascii_lowercase())
}

#[derive(Debug, Default)]
struct LootIndex {
    items: HashMap<String, BTreeSet<String>>,
    parents: HashMap<String, BTreeSet<String>>,
    labels: HashMap<String, String>,
    mobs: HashMap<String, BTreeSet<String>>,
}

impl LootIndex {
    fn build(tables: &Tables) -> Self {
        let mut index = Self::default();
        let source = LootSource::from_tables(tables);
        for row in source.rows {
            let id = row.id.trim().to_ascii_lowercase();
            if id.is_empty() || id.ends_with("_qty") || id.ends_with("_probs") {
                continue;
            }
            let table = key("table", &row.id);
            index.labels.insert(table.clone(), row.id);
            for item in row.cells.into_values() {
                let item = item.trim();
                let child = item.strip_prefix(TABLE_PREFIX).map(|id| key("table", id))
                    .or_else(|| item.strip_prefix(BUCKET_PREFIX).map(|id| key("bucket", id)));
                if let Some(child) = child {
                    index.parents.entry(child).or_default().insert(table.clone());
                } else if !item.is_empty() {
                    index.items.entry(item.to_ascii_lowercase()).or_default().insert(table.clone());
                }
            }
        }
        for item in source.bucket_items {
            let bucket = key("bucket", &item.bucket);
            index.labels.insert(bucket.clone(), item.bucket);
            if !item.item.trim().is_empty() {
                index.items.entry(item.item.trim().to_ascii_lowercase()).or_default().insert(bucket);
            }
        }
        for row in tables.vitals_base_data.iter().flat_map(|table| &table.rows) {
            if let Some(table) = row.loot_table_id.as_deref().filter(|id| !id.trim().is_empty()) {
                index.mobs.entry(key("table", table)).or_default().insert(row.vitals_id.clone());
            }
        }
        for row in tables.vitals_data.iter().flat_map(|table| &table.rows) {
            if let Some(table) = row.loot_table_id.as_deref().filter(|id| !id.trim().is_empty()) {
                index.mobs.entry(key("table", table)).or_default().insert(row.vitals_id.clone());
            }
        }
        index
    }

    fn sources(&self, item: &str) -> Value {
        let direct = self.items.get(&item.trim().to_ascii_lowercase());
        let mut queue: VecDeque<String> = direct.into_iter().flatten().cloned().collect();
        let mut seen = BTreeSet::new();
        // Follow reverse edges and visit every table only once, even with cyclic references.
        while let Some(node) = queue.pop_front() {
            if seen.insert(node.clone()) {
                queue.extend(self.parents.get(&node).into_iter().flatten().cloned());
            }
        }
        let mut mobs = BTreeSet::new();
        for node in &seen {
            mobs.extend(self.mobs.get(node).into_iter().flatten().cloned());
        }
        let sources: Vec<Value> = seen.iter().filter_map(|node| {
            let label = self.labels.get(node)?;
            Some(json!({
                "kind": if node.starts_with("table:") { "table" } else { "bucket" },
                "id": label,
                "direct": direct.is_some_and(|nodes| nodes.contains(node)),
            }))
        }).collect();
        json!({
            "source_count": sources.len(),
            "sources": sources.into_iter().take(MAX_LOOT).collect::<Vec<_>>(),
            "mob_count": mobs.len(),
            "mobs": mobs.into_iter().take(MAX_MOBS).collect::<Vec<_>>(),
        })
    }
}

/// Cached recipe and reverse loot data for the currently loaded world content.
#[derive(Debug, Default)]
pub(crate) struct ItemProfileData {
    recipes: Recipes,
    loot: LootIndex,
}

impl ItemProfileData {
    /// Build once on loading or reloading the merged content, not once per HTTP request.
    pub(crate) fn from_tables(tables: &Tables) -> Self {
        Self { recipes: Recipes::from_tables(tables), loot: LootIndex::build(tables) }
    }

    /// The recipes that produce this item and the potential loot references.
    pub(crate) fn relationships(&self, id: &str) -> Value {
        let mut recipes: Vec<_> = self.recipes.iter()
            .filter(|recipe| recipe.item.eq_ignore_ascii_case(id))
            .collect();
        recipes.sort_by(|a, b| a.id.cmp(&b.id));
        let count = recipes.len();
        let result: Vec<_> = recipes.into_iter().take(MAX_RECIPES).map(|recipe| {
            let details = self.recipes.details(lowercase_crc32(&recipe.id));
            let ingredients: Vec<_> = recipe.ingredients.iter().map(|ingredient| {
                let (kind, name) = match &ingredient.kind {
                    IngredientKind::Item(item) => ("item", item),
                    IngredientKind::Category(category) => ("category", category),
                };
                let choices = self.recipes.items_for(ingredient);
                json!({
                    "kind": kind, "name": name, "quantity": ingredient.quantity,
                    "choice_count": choices.len(),
                    "choices": choices.into_iter().take(MAX_CHOICES).collect::<Vec<_>>(),
                })
            }).collect();
            json!({
                "id": recipe.id, "quantity": recipe.quantity, "stations": recipe.stations,
                "tradeskill": details.tradeskill, "level": details.recipe_level,
                "base_fee": details.fee, "ingredients": ingredients,
            })
        }).collect();
        json!({"recipe_count": count, "recipes": result, "loot": self.loot.sources(id)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_loot_follows_nested_tables_and_stops_at_cycles() {
        let mut index = LootIndex::default();
        let bucket = key("bucket", "herbs");
        let inner = key("table", "inner");
        let outer = key("table", "outer");
        index.items.insert("mint".into(), BTreeSet::from([bucket.clone()]));
        index.parents.insert(bucket.clone(), BTreeSet::from([inner.clone()]));
        index.parents.insert(inner.clone(), BTreeSet::from([outer.clone()]));
        index.parents.insert(outer.clone(), BTreeSet::from([inner.clone()]));
        index.labels.insert(bucket, "Herbs".into());
        index.labels.insert(inner, "Inner".into());
        index.labels.insert(outer.clone(), "Outer".into());
        index.mobs.insert(outer, BTreeSet::from(["TestMob".into()]));
        let result = index.sources("MINT");
        assert_eq!(result["source_count"], 3);
        assert_eq!(result["mob_count"], 1);
        assert_eq!(result["mobs"][0], "TestMob");
        assert_eq!(index.sources("missing")["source_count"], 0);
    }
}

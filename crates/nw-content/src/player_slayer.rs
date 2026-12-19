// SPDX-License-Identifier: AGPL-3.0-or-later
//! The player's Slayer sequences (`combat/player-slayer.json`, written by `content-tool
//! player-slayer`, read here): which sequence number the client plays for a Mannequin fragment
//! and a tag state.
//!
//! The client's player Slayer script is compiled into the game program: 5,059 sequences, each
//! with the sequence it builds on and the set of Mannequin tags it is for
//! ([`SLAYER_RECIPES`](crate::layout::SLAYER_RECIPES), read out of the program). Of the
//! sequences of a fragment whose tags a tag state all holds, the one with the highest tag
//! priorities and the most tags plays ([`PlayerSlayer::sequence_for`]). Observed (client traces
//! of 2026-12-02): the rule gives the number the client played for the flail with a shield
//! standing, crouching and sprinting, the musket's stand, kneel, aim, reload and shot, the bow's
//! aim, no weapon and the void gauntlet.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::layout::{ContentLayout, PLAYER_SLAYER, write_atomic};

/// The separator of a fragment and each tag in a sequence's name (`Idle_1H_Melee_Flail`).
const NAME_SEPARATOR: char = '_';

/// How many sequences deep a sequence's entry is looked for along its first bases.
const BASES_DEEP: usize = 4;

/// A bad table file.
#[derive(Debug, thiserror::Error)]
pub enum PlayerSlayerError {
    /// The file cannot be read or written.
    #[error("player slayer table {path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// Why.
        source: std::io::Error,
    },
    /// The file is not the table's JSON.
    #[error("player slayer table: {0}")]
    Json(#[from] serde_json::Error),
}

/// A Mannequin fragment of the player.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlayerFragment {
    /// Its name (`Idle`).
    pub name: String,
    /// The tags of each of its entries in the player's databases, as written, in file order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<Vec<String>>,
}

/// One sequence of the client's player script: its place in the list is its number, counted
/// from 0 as the client counts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlayerRecipe {
    /// Its name, when it is one entry alone: the fragment, then each tag of the entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The sequences it builds on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bases: Vec<u32>,
    /// The tags it is for (the bits its code sets) beside those of the one it builds on; empty
    /// for a sequence that takes only the tags of the one it builds on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// The sequences of the recipes file text `text` ([`SLAYER_RECIPES`](crate::layout::SLAYER_RECIPES):
/// a map of sequence number to recipe; the other members of a row are not read), by number.
///
/// # Errors
///
/// Returns the JSON error when `text` is not the recipes file.
pub fn parse_recipes(text: &str) -> Result<Vec<SlayerRecipe>, serde_json::Error> {
    let rows: BTreeMap<u32, SlayerRecipe> = serde_json::from_str(text)?;
    let count = rows.keys().next_back().map_or(0, |last| *last as usize + 1);
    let mut sequences = vec![SlayerRecipe::default(); count];
    for (number, recipe) in rows {
        sequences[number as usize] = recipe;
    }
    Ok(sequences)
}

/// The table file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlayerTable {
    /// The priority of each tag that has one (`playermaletags.xml`), by lowercase name.
    pub tag_priorities: BTreeMap<String, u32>,
    /// The fragments.
    pub fragments: Vec<SlayerFragment>,
    /// The sequences, by number.
    pub sequences: Vec<SlayerRecipe>,
    /// The tags that say which weapon and off-hand item the player holds, lowercase (the tag
    /// groups `WeaponStance`, `WeaponType`, `WeaponStance_OH`, `Magic` and the off-hand group,
    /// and `TowerShield`): a sequence played with another weapon differs in these only
    /// ([`PlayerSlayer::replayed`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weapon_tags: Vec<String>,
    /// Per lowercase fragment of the player's locomotion actions (the idle, nav, sprint and
    /// posture change lists), the tags, lowercase, that every action of that fragment sets as it
    /// starts with no condition and no delay, and that stay while it plays: the client's tag
    /// state holds them while its first slot plays the fragment ([`PlayerSlayer::move_tags`]).
    /// Observed (`playeractions_idle.actionlist`): the `Idle` action sets `Idle`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub move_tags: BTreeMap<String, Vec<String>>,
}

/// The rank of a sequence in a tag state ([`PlayerSlayer::sequence_for`]): the sum of its tag
/// priorities, its tag count, how deep it builds on others, and whether it has no name.
type Rank = (u32, usize, usize, bool);

/// What the rule knows of one sequence.
#[derive(Debug, Clone, Default)]
struct Known {
    /// The fragment it plays (its place in the table); `None` when it is not known.
    fragment: Option<usize>,
    /// The tags it is for, lowercase: its own, else those of the sequence it builds on.
    tags: Vec<String>,
    /// How many sequences deep it builds on others.
    depth: usize,
    /// The tags of the other entry of its fragment that it builds on, as written, when its own
    /// entry's tags do not hold them ([`PlayerSlayer::body_entry_for`]).
    body_entry: Option<Vec<String>>,
}

/// The table with its lookups.
#[derive(Debug, Clone, Default)]
pub struct PlayerSlayer {
    table: SlayerTable,
    /// Lowercase fragment name to its place in the table.
    fragments: HashMap<String, usize>,
    /// Per sequence number, what the rule knows of it.
    known: Vec<Known>,
    /// Per fragment (its place in the table), its sequences in number order.
    of_fragment: Vec<Vec<u32>>,
    /// Per fragment (its place in the table), whether one of its sequences builds on another
    /// entry of it ([`Known::body_entry`]).
    builds_on_entry: Vec<bool>,
}

impl PartialEq for PlayerSlayer {
    /// Two tables are the same when their files are: the lookups come from the file.
    fn eq(&self, other: &Self) -> bool {
        self.table == other.table
    }
}

impl Eq for PlayerSlayer {}

/// The name of the sequence of the entry of `fragment` with the tags `tags`, as written.
fn sequence_name(fragment: &str, tags: &[String]) -> String {
    let mut name = fragment.to_owned();
    for tag in tags {
        name.push(NAME_SEPARATOR);
        name.push_str(tag);
    }
    name
}

/// The lowercase form the lookups compare.
fn key(name: &str) -> String {
    name.to_ascii_lowercase()
}

impl PlayerSlayer {
    /// The table `table` with its lookups.
    #[must_use]
    pub fn new(table: SlayerTable) -> Self {
        let fragments: HashMap<String, usize> = table
            .fragments
            .iter()
            .enumerate()
            .map(|(index, fragment)| (key(&fragment.name), index))
            .collect();
        let mut entries: HashMap<String, usize> = HashMap::new();
        let mut entry_tags: HashMap<String, &[String]> = HashMap::new();
        for (index, fragment) in table.fragments.iter().enumerate() {
            for tags in &fragment.entries {
                let name = key(&sequence_name(&fragment.name, tags));
                entries.entry(name.clone()).or_insert(index);
                entry_tags.entry(name).or_insert(tags);
            }
        }
        // The other entry of the same fragment that a named entry's sequence builds on, when
        // the entry's own tags do not hold its tags.
        let body_entry = |own: &SlayerRecipe| -> Option<Vec<String>> {
            let own_name = key(own.name.as_deref()?);
            let base = table.sequences.get(*own.bases.first()? as usize)?;
            let base_name = key(base.name.as_deref()?);
            let held = entry_tags.get(&own_name)?;
            let body = entry_tags.get(&base_name)?;
            let same_fragment = entries.get(&own_name) == entries.get(&base_name);
            let holds_body = body
                .iter()
                .all(|tag| held.iter().any(|own| own.eq_ignore_ascii_case(tag)));
            (same_fragment && !holds_body).then(|| body.to_vec())
        };
        let known: Vec<Known> = table
            .sequences
            .iter()
            .map(|own| {
                // A sequence built on another plays that one's fragment and needs its tags
                // beside its own, some bases deep. Observed (live 2026-12-08, the void blade):
                // the client played `4511` (`365` and `TEMP_WeaponMaster`) and `185` (`364` and
                // `TEMP_WeaponMaster`) with the tags `MagicGauntlet`, `VoidGauntlet` and
                // `TEMP_WeaponMaster` on; with its own tag alone `4511` lost to `365`'s two.
                let mut known = Known {
                    tags: own.tags.iter().map(|tag| key(tag)).collect(),
                    body_entry: body_entry(own),
                    ..Known::default()
                };
                let mut recipe = own;
                for depth in 0..BASES_DEEP {
                    known.depth = depth;
                    for tag in &recipe.tags {
                        let tag = key(tag);
                        if !known.tags.contains(&tag) {
                            known.tags.push(tag);
                        }
                    }
                    known.fragment = recipe
                        .name
                        .as_deref()
                        .and_then(|name| entries.get(&key(name)).copied());
                    let base = recipe
                        .bases
                        .first()
                        .and_then(|base| table.sequences.get(*base as usize));
                    match base {
                        Some(base) if known.fragment.is_none() || known.tags.is_empty() => {
                            recipe = base;
                        }
                        _ => break,
                    }
                }
                known.depth = if own.bases.is_empty() {
                    0
                } else {
                    known.depth.max(1)
                };
                known
            })
            .collect();
        let mut of_fragment = vec![Vec::new(); table.fragments.len()];
        let mut builds_on_entry = vec![false; table.fragments.len()];
        for (number, known) in (0_u32..).zip(&known) {
            if let Some(fragment) = known.fragment {
                of_fragment[fragment].push(number);
                builds_on_entry[fragment] |= known.body_entry.is_some();
            }
        }
        Self {
            table,
            fragments,
            known,
            of_fragment,
            builds_on_entry,
        }
    }

    /// The table of `layout`.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerSlayerError`] when the file is missing or bad.
    pub fn load(layout: &ContentLayout) -> Result<Self, PlayerSlayerError> {
        let path = layout.file(PLAYER_SLAYER);
        let text = std::fs::read_to_string(&path)
            .map_err(|source| PlayerSlayerError::Io { path, source })?;
        Ok(Self::new(serde_json::from_str(&text)?))
    }

    /// Writes `table` at `path`, creating parent folders.
    ///
    /// # Errors
    ///
    /// Returns [`PlayerSlayerError`] when the file cannot be written.
    pub fn write(table: &SlayerTable, path: &Path) -> Result<(), PlayerSlayerError> {
        let io = |source| PlayerSlayerError::Io {
            path: path.to_path_buf(),
            source,
        };
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).map_err(io)?;
        }
        write_atomic(path, &serde_json::to_vec(table)?).map_err(io)
    }

    /// Whether the table holds any sequence.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.table.sequences.is_empty()
    }

    /// The number of the sequence the client plays for `fragment` with the tags `tags` (any
    /// case), counted from 0; `None` when the fragment has no sequence whose tags `tags` all
    /// hold.
    ///
    /// Of the fragment's sequences whose every tag is in `tags`: the highest sum of tag
    /// priorities, then the most tags, then the one that builds deepest on others, then one
    /// with no name, then the lowest number. A sequence built on an entry with the same tags is
    /// that entry with the weapon in the hand (the musket's reload `887` on `4201`; the flail
    /// and shield's stand `3121`, with the weapon's own clip, beside the named `3972`).
    #[must_use]
    pub fn sequence_for(&self, fragment: &str, tags: &[&str]) -> Option<u32> {
        let fragment = *self.fragments.get(&key(fragment))?;
        let state: Vec<String> = tags.iter().map(|tag| key(tag)).collect();
        let mut best: Option<(u32, Rank)> = None;
        for number in &self.of_fragment[fragment] {
            let Some(rank) = self.rank(*number, &state) else {
                continue;
            };
            if best.is_none_or(|(_, held)| rank > held) {
                best = Some((*number, rank));
            }
        }
        best.map(|(number, _)| number)
    }

    /// Whether sequence `number` is its fragment's entry with no tags (such as the plain `Aim`,
    /// 386), the one that any tag state holds.
    #[must_use]
    pub fn is_tagless(&self, number: u32) -> bool {
        self.known
            .get(number as usize)
            .is_some_and(|known| known.tags.is_empty())
    }

    /// The tags, as written, of the entry that the sequence the client plays for `fragment` in
    /// the tag state `tags` ([`PlayerSlayer::sequence_for`]) builds on, when that is another
    /// entry of the fragment whose tags the sequence's own entry does not hold; `None`
    /// otherwise. The client plays and times such a sequence by that entry: the flail and
    /// shield's sheathe `3309` (`Offhand`, `From_1H_Melee_Flail`, `From_Shield_OH`) builds on
    /// `2698` (`From_1H_Melee`, a row of 600 ms), not on the flail's own row (800 ms).
    /// Observed (live 2026-12-14 02:15:15 UTC, patched client trace
    /// `ownaction-slayer-20261213e`): the client's own layer 1 played `3309` and rested 13 to 14
    /// records after its start, as `2698` does with its `IfFragmentDone` 0.2 s before the end
    /// (retail: 18 own sheathes of `2698`, median 400 ms).
    #[must_use]
    pub fn body_entry_for(&self, fragment: &str, tags: &[&str]) -> Option<&[String]> {
        let index = *self.fragments.get(&key(fragment))?;
        if !self.builds_on_entry[index] {
            return None;
        }
        let sequence = self.sequence_for(fragment, tags)?;
        self.known[sequence as usize].body_entry.as_deref()
    }

    /// The rank of sequence `number` in the lowercase tag state `state`
    /// ([`PlayerSlayer::sequence_for`]); `None` when the state lacks one of its tags.
    fn rank(&self, number: u32, state: &[String]) -> Option<Rank> {
        let known = self.known.get(number as usize)?;
        if !known.tags.iter().all(|tag| state.contains(tag)) {
            return None;
        }
        let priority = known
            .tags
            .iter()
            .map(|tag| {
                self.table
                    .tag_priorities
                    .get(tag)
                    .copied()
                    .unwrap_or_else(|| {
                        // `HipAim` belongs to the `Aiming` tag group alongside `Aim` and `ChargedAim`
                        // (priority 1), so `Aim_Bow_HipAim` beats generic `Aim_Stand_Idle` when idle.
                        u32::from(tag == "hipaim")
                    })
            })
            .sum();
        let unnamed = self.table.sequences[number as usize].name.is_none();
        Some((priority, known.tags.len(), known.depth, unnamed))
    }

    /// The tags the client's locomotion action of the fragment of sequence `sequence` (counted
    /// from 0) holds while it plays ([`SlayerTable::move_tags`]); empty for a sequence of
    /// another fragment or one whose fragment is not known.
    #[must_use]
    pub fn move_tags(&self, sequence: u32) -> &[String] {
        self.known
            .get(sequence as usize)
            .and_then(|known| known.fragment)
            .and_then(|fragment| {
                self.table
                    .move_tags
                    .get(&key(&self.table.fragments[fragment].name))
            })
            .map_or(&[], Vec::as_slice)
    }

    /// The fragment of sequence `sequence` (counted from 0); `None` when it is not known.
    #[must_use]
    pub fn fragment_name(&self, sequence: u32) -> Option<&str> {
        self.known
            .get(sequence as usize)
            .and_then(|known| known.fragment)
            .map(|fragment| self.table.fragments[fragment].name.as_str())
    }

    /// The lowercase tags of sequence `sequence` (counted from 0); empty when not known.
    #[must_use]
    pub fn sequence_tags(&self, sequence: u32) -> &[String] {
        self.known
            .get(sequence as usize)
            .map_or(&[], |known| known.tags.as_slice())
    }

    /// Whether sequences `one` and `other` (counted from 0) are of the same known fragment.
    #[must_use]
    pub fn same_fragment(&self, one: u32, other: u32) -> bool {
        let fragment = |sequence: u32| {
            self.known
                .get(sequence as usize)
                .and_then(|known| known.fragment)
        };
        fragment(one).is_some_and(|fragment_one| fragment(other) == Some(fragment_one))
    }

    /// The number of the sequence the client plays in the place of sequence `sequence` when
    /// the player's weapon tags are `state` (any case): the same fragment, with the tags of the
    /// sequence that name no weapon ([`SlayerTable::weapon_tags`]) and `state`
    /// ([`PlayerSlayer::sequence_for`]). `None` when the sequence's fragment is not known or
    /// the fragment has no sequence for the tags.
    #[must_use]
    pub fn replayed(&self, sequence: u32, state: &[&str]) -> Option<u32> {
        let known = self.known.get(sequence as usize)?;
        let fragment = &self.table.fragments[known.fragment?];
        let mut all: Vec<&str> = state.to_vec();
        all.extend(
            known
                .tags
                .iter()
                .filter(|tag| !self.table.weapon_tags.contains(tag))
                .map(String::as_str),
        );
        let best = self.sequence_for(&fragment.name, &all)?;
        // A sequence that ties with the best in the state stays itself: the rule cannot tell
        // the two apart (client trace 2026-12-03 03:16:47.518 UTC: the life staff's Sacred
        // Ground cast `992` and `143` both take the tags of `277`; the client played `992`).
        let state: Vec<String> = all.iter().map(|tag| key(tag)).collect();
        let ties = self
            .rank(sequence, &state)
            .is_some_and(|own| Some(own) == self.rank(best, &state));
        Some(if ties { sequence } else { best })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(name: Option<&str>, bases: &[u32], tags: &[&str]) -> SlayerRecipe {
        SlayerRecipe {
            name: name.map(str::to_owned),
            bases: bases.to_vec(),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
        }
    }

    /// The flail's and the musket's sequences of `Idle` and the musket's reload, as the game
    /// program holds them (numbers made small).
    fn table() -> PlayerSlayer {
        let entries = |entries: &[&[&str]]| {
            entries
                .iter()
                .map(|tags| tags.iter().map(|tag| (*tag).to_owned()).collect())
                .collect()
        };
        PlayerSlayer::new(SlayerTable {
            tag_priorities: [("crouch".to_owned(), 2), ("shield_oh".to_owned(), 1)].into(),
            fragments: vec![
                SlayerFragment {
                    name: "Idle".to_owned(),
                    entries: entries(&[
                        &["Offhand", "1H_Melee", "Flail", "Shield_OH"],
                        &["1H_Melee", "Flail"],
                        &["1H_Melee", "Crouch"],
                        &["2H_Ranged"],
                    ]),
                },
                SlayerFragment {
                    name: "Firearm_Reload_Start_UpperBody".to_owned(),
                    entries: entries(&[&["2H_Ranged"]]),
                },
            ],
            sequences: vec![
                recipe(Some("Idle_1H_Melee_Flail"), &[], &["1H_Melee", "Flail"]),
                recipe(
                    Some("Idle_Offhand_1H_Melee_Flail_Shield_OH"),
                    &[0],
                    &["Offhand", "1H_Melee", "Flail", "Shield_OH"],
                ),
                recipe(None, &[0], &["Flail", "1H_Melee", "Offhand", "Shield_OH"]),
                recipe(Some("Idle_1H_Melee_Crouch"), &[], &["1H_Melee", "Crouch"]),
                recipe(
                    None,
                    &[3],
                    &["Crouch", "1H_Melee", "Offhand", "Shield_OH", "Sword"],
                ),
                recipe(
                    None,
                    &[3],
                    &["Crouch", "Flail", "1H_Melee", "Offhand", "Shield_OH"],
                ),
                recipe(Some("Idle_2H_Ranged"), &[], &["2H_Ranged"]),
                recipe(
                    Some("Firearm_Reload_Start_UpperBody_2H_Ranged"),
                    &[],
                    &["2H_Ranged"],
                ),
                recipe(None, &[7], &[]),
                recipe(None, &[7], &[]),
            ],
            weapon_tags: [
                "1h_melee",
                "2h_ranged",
                "flail",
                "rifle",
                "offhand",
                "shield_oh",
            ]
            .map(str::to_owned)
            .to_vec(),
            move_tags: [("idle".to_owned(), vec!["idle".to_owned()])].into(),
        })
    }

    /// Client traces of 2026-12-02: the flail with a shield stood in `3121` (the sequence with
    /// no name beside the named one of the same tags) and crouched in the flail's sequence, not
    /// the sword's of the same clips; the musket stood in its named `604` and reloaded in
    /// `887`, the sequence built on the named reload.
    #[test]
    fn a_fragment_and_a_tag_state_give_the_sequence_the_client_plays() {
        const SHIELD: [&str; 4] = ["1H_Melee", "Flail", "Offhand", "Shield_OH"];
        let table = table();
        assert_eq!(
            table.sequence_for("Idle", &SHIELD),
            Some(2),
            "of two with the same tags, the one with no name"
        );
        assert_eq!(
            table.sequence_for("Idle", &["1H_Melee", "Flail"]),
            Some(0),
            "no shield: the named stand"
        );
        assert_eq!(
            table.sequence_for(
                "idle",
                &["1h_melee", "flail", "offhand", "shield_oh", "crouch"]
            ),
            Some(5),
            "the crouch's priority beats the weapon type, any case; the flail's, not the sword's"
        );
        assert_eq!(table.sequence_for("Idle", &["2H_Ranged", "Rifle"]), Some(6));
        assert_eq!(
            table.sequence_for("Firearm_Reload_Start_UpperBody", &["2H_Ranged", "Rifle"]),
            Some(8),
            "the sequence built on the named one plays, with that one's tags"
        );
        assert_eq!(table.sequence_for("Idle", &["Bow"]), None, "no sequence");
        assert_eq!(table.sequence_for("Dance", &[]), None, "no fragment");
        // The sequence of another weapon state: the crouched stand played with the flail and a
        // shield, the plain stand played by the musket, and each sequence in its own state.
        assert_eq!(table.replayed(3, &SHIELD), Some(5));
        assert_eq!(table.replayed(0, &["2H_Ranged", "Rifle"]), Some(6));
        assert_eq!(table.replayed(2, &SHIELD), Some(2));
        assert_eq!(table.replayed(8, &["2H_Ranged", "Rifle"]), Some(8));
        assert_eq!(
            table.replayed(9, &["2H_Ranged", "Rifle"]),
            Some(9),
            "a twin that ties with the best stays itself"
        );
    }

    /// Live 2026-12-14 (patched client trace `ownaction-slayer-20261213e`): the flail and
    /// shield's sheathe `3309` builds on the plain one-hand sheathe `2698`, and the client timed
    /// it by that entry; the sword and shield's `3298` builds on the sword's own `2191`, whose
    /// tags it holds.
    #[test]
    fn an_off_hand_sequence_names_the_other_entry_it_builds_on() {
        const SHEATHE: &str = "Sheathe_UpperBody";
        const ONE_HAND: &str = "From_1H_Melee";
        const FLAIL: &str = "From_1H_Melee_Flail";
        const SWORD: &str = "From_1H_Melee_Sword";
        const OFF_HAND: &str = "Offhand";
        const SHIELD: &str = "From_Shield_OH";
        let entry = |tags: &[&str]| tags.iter().map(|tag| (*tag).to_owned()).collect();
        let sheathes = PlayerSlayer::new(SlayerTable {
            fragments: vec![SlayerFragment {
                name: SHEATHE.to_owned(),
                entries: vec![
                    entry(&[ONE_HAND]),
                    entry(&[FLAIL]),
                    entry(&[OFF_HAND, FLAIL, SHIELD]),
                    entry(&[SWORD]),
                    entry(&[OFF_HAND, SWORD, SHIELD]),
                ],
            }],
            sequences: vec![
                recipe(Some("Sheathe_UpperBody_From_1H_Melee"), &[], &[ONE_HAND]),
                recipe(Some("Sheathe_UpperBody_From_1H_Melee_Flail"), &[], &[FLAIL]),
                recipe(
                    Some("Sheathe_UpperBody_Offhand_From_1H_Melee_Flail_From_Shield_OH"),
                    &[0],
                    &[OFF_HAND, FLAIL, SHIELD],
                ),
                recipe(Some("Sheathe_UpperBody_From_1H_Melee_Sword"), &[], &[SWORD]),
                recipe(
                    Some("Sheathe_UpperBody_Offhand_From_1H_Melee_Sword_From_Shield_OH"),
                    &[3],
                    &[OFF_HAND, SWORD, SHIELD],
                ),
            ],
            ..SlayerTable::default()
        });
        assert_eq!(
            sheathes.body_entry_for(SHEATHE, &[FLAIL, SHIELD, OFF_HAND]),
            Some([ONE_HAND.to_owned()].as_slice()),
            "the flail and shield: the plain one-hand entry"
        );
        assert_eq!(
            sheathes.body_entry_for(SHEATHE, &[SWORD, SHIELD, OFF_HAND]),
            None,
            "the sword and shield build on the sword's own entry"
        );
        assert_eq!(
            sheathes.body_entry_for(SHEATHE, &[FLAIL]),
            None,
            "no shield"
        );
        assert_eq!(
            sheathes.body_entry_for("Idle", &[FLAIL]),
            None,
            "no fragment"
        );
        assert_eq!(
            table().body_entry_for("Idle", &["1H_Melee", "Flail", "Offhand", "Shield_OH"]),
            None,
            "a fragment whose sequences build on entries they hold"
        );
    }

    /// Live 2026-12-08: with the void blade's tags and `TEMP_WeaponMaster` on, the client
    /// played the heavy's `4511`, the sequence built on the named `365` with that one tag; it
    /// played `365` with the tag off.
    #[test]
    fn a_sequence_built_on_another_needs_that_ones_tags_and_its_own() {
        const BLADE: [&str; 2] = ["MagicGauntlet", "VoidGauntlet"];
        const MASTER: &str = "TEMP_WeaponMaster";
        const HEAVY: &str = "Ability_VoidGauntlet_Blade_Attack_Heavy";
        let table = PlayerSlayer::new(SlayerTable {
            tag_priorities: BTreeMap::new(),
            fragments: vec![SlayerFragment {
                name: HEAVY.to_owned(),
                entries: vec![BLADE.map(str::to_owned).to_vec()],
            }],
            sequences: vec![
                recipe(
                    Some("Ability_VoidGauntlet_Blade_Attack_Heavy_MagicGauntlet_VoidGauntlet"),
                    &[],
                    &BLADE,
                ),
                recipe(None, &[0], &[MASTER]),
            ],
            weapon_tags: Vec::new(),
            move_tags: BTreeMap::new(),
        });
        let [gauntlet, void] = BLADE;
        assert_eq!(
            table.sequence_for(HEAVY, &[gauntlet, void, MASTER]),
            Some(1),
            "the built sequence with every tag on"
        );
        assert_eq!(
            table.sequence_for(HEAVY, &BLADE),
            Some(0),
            "the named one with its own tag off"
        );
        assert_eq!(
            table.sequence_for(HEAVY, &[MASTER]),
            None,
            "the built one needs the named one's tags too"
        );
    }

    #[test]
    fn two_sequences_of_one_fragment_are_told_from_others() {
        let table = table();
        assert!(table.same_fragment(0, 2), "two stands");
        assert_eq!(table.fragment_name(2), Some("Idle"));
        assert_eq!(table.fragment_name(99), None);
        assert!(!table.same_fragment(0, 7), "a stand and a reload");
        assert!(!table.same_fragment(0, 99), "no such sequence");
    }

    /// `playeractions_idle.actionlist`: the `Idle` action sets `Idle` as it starts; the tags
    /// go with every sequence of the fragment, named or not, and with no other fragment's.
    #[test]
    fn a_locomotion_fragment_gives_the_tags_its_action_sets() {
        let table = table();
        assert_eq!(table.move_tags(0), ["idle"]);
        assert_eq!(
            table.move_tags(2),
            ["idle"],
            "a sequence with no name of the fragment"
        );
        assert!(table.move_tags(7).is_empty(), "another fragment");
        assert!(table.move_tags(99).is_empty(), "no such sequence");
    }
}

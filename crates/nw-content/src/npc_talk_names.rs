// SPDX-License-Identifier: AGPL-3.0-or-later
//! The NPCs of each talk name (`NPCData` datasheets). A talk request (interaction kind 63)
//! names its NPC by the row's `GenericName`, which the variants of one NPC share; a
//! `TaskConversationState` names the variant's `NPCId`. Observed (2026-12-15, live): the talk
//! with Aventus at the Syndicate enclave named `@9807_Aventus` and the actor of the
//! `9807_Aventus_01` record, and `FactionIntro_Syndicate_01_TalkToAventus` waits for
//! `9807_Aventus_01` (`9807_Aventus_00` stands at the quest's start).

use std::collections::HashMap;

use crate::Tables;

/// The mark before an NPC's talk name (`@9807_Aventus`).
const TALK_NAME_MARK: char = '@';

/// The NPC ids of each talk name, and the talk name of each NPC.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NpcTalkNames {
    /// The NPC ids, by lowercase talk name without its mark.
    npcs: HashMap<String, Vec<String>>,
    /// The talk name without its mark, by lowercase NPC id.
    names: HashMap<String, String>,
}

impl NpcTalkNames {
    /// The talk names of the `NPCData` rows of `tables`, in row order.
    pub fn from_tables(tables: &Tables) -> Self {
        let mut npcs: HashMap<String, Vec<String>> = HashMap::new();
        let mut names = HashMap::new();
        for row in tables.npc_data.iter().flat_map(|table| &table.rows) {
            let name = row.generic_name.trim_start_matches(TALK_NAME_MARK);
            if !name.is_empty() {
                npcs.entry(name.to_lowercase())
                    .or_default()
                    .push(row.npc_id.clone());
                names
                    .entry(row.npc_id.to_lowercase())
                    .or_insert_with(|| name.to_owned());
            }
        }
        Self { npcs, names }
    }

    /// The talk name of NPC `npc` (any case), without its mark: the name a client's talk with
    /// it carries.
    pub fn talk_name(&self, npc: &str) -> Option<&str> {
        self.names.get(&npc.to_lowercase()).map(String::as_str)
    }

    /// The NPC ids of talk name `name` (any case, with or without its mark); empty for a name
    /// no row has.
    pub fn npcs(&self, name: &str) -> &[String] {
        self.npcs
            .get(&name.trim_start_matches(TALK_NAME_MARK).to_lowercase())
            .map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated::NPCData;
    use crate::table::Table;

    const TALK_NAME: &str = "@9807_Aventus";
    const QUEST_START_NPC: &str = "9807_Aventus_00";
    const ENCLAVE_NPC: &str = "9807_Aventus_01";
    const OTHER_TALK_NAME: &str = "@NPC_16179_name";
    const OTHER_NPC: &str = "NPC_16179";

    fn npc(id: &str, name: &str) -> NPCData {
        serde_json::from_value(serde_json::json!({
            "npc_id": id, "generic_name": name, "conversation_state_id": {}
        }))
        .expect("npc row")
    }

    fn tables() -> Tables {
        Tables {
            npc_data: vec![Table {
                source_path: String::new(),
                unique_id: "NPCs".to_owned(),
                rows: vec![
                    npc(QUEST_START_NPC, TALK_NAME),
                    npc(ENCLAVE_NPC, TALK_NAME),
                    npc(OTHER_NPC, OTHER_TALK_NAME),
                ],
            }],
            ..Tables::default()
        }
    }

    #[test]
    fn a_talk_name_gives_every_npc_variant_that_shares_it() {
        let names = NpcTalkNames::from_tables(&tables());
        assert_eq!(names.npcs("9807_aventus"), [QUEST_START_NPC, ENCLAVE_NPC]);
        assert_eq!(names.npcs(TALK_NAME), [QUEST_START_NPC, ENCLAVE_NPC]);
        assert_eq!(names.npcs("NPC_16179_name"), [OTHER_NPC]);
        assert!(names.npcs("9808_Cleo").is_empty());
        assert_eq!(names.talk_name("9807_aventus_01"), Some("9807_Aventus"));
        assert_eq!(names.talk_name(OTHER_NPC), Some("NPC_16179_name"));
        assert_eq!(names.talk_name("9808_Cleo_00"), None);
    }
}

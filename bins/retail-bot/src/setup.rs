// SPDX-License-Identifier: AGPL-3.0-or-later
//! The character at the start of a window (design 2.3 and 2.4), read from the server's
//! messages with `nw-messages` readers only.
//!
//! [`StartReader`] keeps what one side's server sent of the own player up to a time: the own
//! state ([`nw_rep_client::own_state`]), the level ([`ProgressionState`], type 899), the weapon
//! masteries and the other categorical progressions ([`CategoricalProgressionState`], type 911),
//! the health ([`VitalsState`]), the worn items ([`PaperdollState`], type 3183) and the level
//! map ([`LevelInfoChangedMsg`], type 1635). The
//! retail side gives the setup ([`StartReader::setup`]: the GM lines and one "cannot yet" line
//! per item no GM line matches); both sides give the precheck ([`StartReader::differences`]).
//!
//! The GM lines are those of the sim's chat commands (`bins/sim/src/world/gm_chat.rs`):
//! `!level <level>` (one-based), `!wear #<item index> <slot id> <gear score>`,
//! `!takeoff <slot id>`, `!tp <x> <y> <z>` (`f32` numbers), `!heal` (full health) and
//! `!take #<item index>` (one bag stack of the item, never a worn one). Before them the bot
//! takes off what it wears in a slot the retail start does not list, and empties its bag.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use nw_capture::{RawMessage, SERVER_TO_CLIENT};
use nw_messages::correction::CorrectionLimits;
use nw_messages::{
    BAG_COMPONENT, BodyCodec, CategoricalProgressionState, InputPosition, ItemRecord,
    LEVEL_INFO_CHANGED_MSG_TYPE_INDEX, LevelInfoChangedMsg, MasteryEntry, MemberState,
    ON_DAMAGE_TYPE_INDEX, PaperdollState, ProgressionState, ReplicatedList, SLAYER_LAYERS,
    SlotBits, VitalsState, paperdoll::slot,
};
use nw_reflect::Envelope;
use nw_rep_client::own_state::{
    KeptState, OwnStateReader, THROTTLE_BIT, Unread, own_members, server_envelopes,
};

use crate::judge::distance_m;
use crate::tree::TreeState;
use crate::window::NONE;

/// The health of a character that is down.
const NO_HEALTH: f32 = 0.0;
/// The one-based level of a zero-based level 0: retail sends the level only above 0
/// (`nw_messages::progression`, `ProgressionState::login_at_level`), so a side whose server
/// sent progression states but no level is at level 1 (Inferred).
const FIRST_LEVEL: u32 = 1;
/// The top weapon mastery rank: `max_rank` of all 15 weapons in the player builds table (data
/// 25810808). Each rank gives one tree point, so at the top rank a recorded tree pick has points.
const TOP_MASTERY_RANK: u16 = 20;
/// Digits after the point of a place or a gap.
const METRE_DIGITS: usize = 3;
/// The start of a "cannot yet" line.
pub const CANNOT_YET: &str = "cannot yet: ";

/// The setup items that no GM line matches, whatever the ledger holds (design 2.3).
const NO_GM_COMMAND: [&str; 2] = [
    "attributes (129): no GM command",
    "stamina, mana, stance and slayer layers: no GM command; the precheck compares the layers",
];
/// The item index of an empty paperdoll slot (`nw_messages::items::ItemRecord`: 0 is no item).
const NO_ITEM: u32 = 0;
/// Before the item index in a `!wear` line (`bins/sim/src/world/gm_chat.rs`,
/// `nw_bus::ITEM_INDEX_PREFIX`).
const ITEM_INDEX_PREFIX: char = '#';
/// The faction: the state (3152) has no `nw-messages` reader (`faction_state.rs` writes it
/// only), so the retail faction cannot be read for `!faction`.
const FACTION_CANNOT_YET: &str = "faction (3152): no nw-messages reader of the state";

/// The level map of a 1635.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LevelMap {
    /// The map name.
    pub name: String,
    /// `reserved`: 0 in the open world, the instance phase id in the tutorial.
    pub reserved: u64,
    /// The level's client context.
    pub client_context: u8,
}

/// The three lists of the categorical progression, as the last states left them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Masteries {
    seen: bool,
    ids: Kept<u32>,
    ranks: Kept<u16>,
    points: Kept<u64>,
}

impl Masteries {
    fn add(&mut self, state: &CategoricalProgressionState) {
        self.seen = true;
        self.ids.apply(state.progression_ids.as_ref());
        self.ranks.apply(state.ranks.as_ref());
        self.points.apply(state.points.as_ref());
    }

    /// The entries, when the three lists are known whole and have one length.
    fn entries(&self) -> Option<Vec<MasteryEntry>> {
        let (ids, ranks, points) = (self.ids.whole()?, self.ranks.whole()?, self.points.whole()?);
        (ids.len() == ranks.len() && ids.len() == points.len()).then(|| {
            ids.into_iter()
                .zip(ranks)
                .zip(points)
                .map(|((progression_id, rank), points)| MasteryEntry {
                    progression_id,
                    rank,
                    points,
                })
                .collect()
        })
    }
}

/// A replicated list as far as the ledger sent it (`nw_messages::list_delta`). A ledger that
/// starts after the login gets changes of lists it never got in full (retail run
/// `rapid-movement-and-weapons`: a paperdoll change at index 7 as its first list message), so
/// an element no message sent is not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kept<T> {
    pub(crate) known: BTreeMap<u32, T>,
    /// The list length: that of the last full list, or past the highest change since.
    pub(crate) len: u32,
    /// Every element below `len` was sent.
    pub(crate) whole: bool,
}

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Self {
            known: BTreeMap::new(),
            len: 0,
            whole: false,
        }
    }
}

impl<T: Copy> Kept<T> {
    /// The list after `sent`: a full list replaces it, a change sets an element or appends one
    /// at the old length; a change past the old length leaves the elements between unknown.
    pub(crate) fn apply(&mut self, sent: Option<&ReplicatedList<T>>) {
        match sent {
            None => {}
            Some(ReplicatedList::Full(full)) => {
                self.known = (0..).zip(full.elements.iter().copied()).collect();
                self.len = u32::try_from(full.elements.len()).unwrap_or(u32::MAX);
                self.whole = true;
            }
            Some(ReplicatedList::Changes(changes)) => {
                for change in changes {
                    self.whole &= change.index <= self.len;
                    self.len = self.len.max(change.index.saturating_add(1));
                    self.known.insert(change.index, change.value);
                }
            }
        }
    }

    /// The element at `index`, when it was sent.
    fn get(&self, index: u32) -> Option<T> {
        self.known.get(&index).copied()
    }

    /// The sent elements, with their index.
    pub(crate) fn sent(&self) -> impl Iterator<Item = (u32, T)> + '_ {
        self.known.iter().map(|(index, value)| (*index, *value))
    }

    /// The list, when every element was sent.
    fn whole(&self) -> Option<Vec<T>> {
        self.whole.then(|| self.known.values().copied().collect())
    }
}

/// The worn items, as the last paperdoll states left them: the visible slots (public child)
/// and their items (owner child) are parallel lists, as are the hidden slots and items.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Worn {
    seen: bool,
    visible_slots: Kept<u32>,
    visible_items: Kept<ItemRecord>,
    hidden_slots: Kept<u32>,
    hidden_items: Kept<ItemRecord>,
    /// The last `sheatheMap` (public child 0).
    sheathed: Option<SlotBits>,
    /// The last `activeMap` (public child 2).
    active: Option<SlotBits>,
    /// The slot lists came from another ledger of the character ([`StartReader::with_slots_of`]).
    slots_borrowed: bool,
    /// The visible items this ledger never sent that came from that ledger, by index.
    items_borrowed: Vec<u32>,
}

impl Worn {
    fn add(&mut self, state: &PaperdollState) {
        self.seen = true;
        if let Some(owner) = &state.owner {
            self.visible_items.apply(owner.visible_items.as_ref());
            self.hidden_slots.apply(owner.hidden_slots.as_ref());
            self.hidden_items.apply(owner.hidden_items.as_ref());
        }
        if let Some(public) = &state.public {
            self.visible_slots.apply(public.visible_slots.as_ref());
            self.sheathed = public.sheathed.or(self.sheathed);
            self.active = public.active.or(self.active);
        }
    }

    /// The visible slots whose slot id and item were both sent, with the item.
    fn visible(&self) -> impl Iterator<Item = (u32, ItemRecord)> + '_ {
        self.visible_slots
            .sent()
            .filter_map(|(index, slot_id)| Some((slot_id, self.visible_items.get(index)?)))
    }

    /// The visible slots whose item the ledger never sent.
    fn unsent_slots(&self) -> impl Iterator<Item = u32> + '_ {
        self.visible_slots
            .sent()
            .filter(|(index, _)| self.visible_items.get(*index).is_none())
            .map(|(_, slot_id)| slot_id)
    }

    /// The visible slots that hold an item, with the item.
    fn worn_items(&self) -> impl Iterator<Item = (u32, ItemRecord)> + '_ {
        self.visible()
            .filter(|(_, item)| item.item_index != NO_ITEM)
    }

    /// The first main-hand option set in the last `activeMap`, counted from 0.
    fn active_weapon(&self) -> Option<u32> {
        let active = self.active?;
        (slot::MAIN_HAND_OPTION_1..=slot::MAIN_HAND_OPTION_3)
            .find(|slot_id| {
                let bit = SlotBits::of([*slot_id]);
                bit.0.iter().zip(active.0).any(|(bit, set)| bit & set != 0)
            })
            .map(|slot_id| slot_id - slot::MAIN_HAND_OPTION_1)
    }

    /// The active weapon is in the last `sheatheMap`; `None` before both maps.
    fn weapon_sheathed(&self) -> Option<bool> {
        let bit = SlotBits::of([slot::MAIN_HAND_OPTION_1 + self.active_weapon()?]);
        let sheathed = self.sheathed?;
        Some(
            bit.0
                .iter()
                .zip(sheathed.0)
                .any(|(bit, set)| bit & set != 0),
        )
    }

    /// The GM lines that dress a character as these items: per visible slot a `!wear` of its
    /// item at its gear score, or a `!takeoff` of an empty slot; plus one "cannot yet" line per
    /// item with rolled perks and one for the hidden items.
    fn setup(&self, setup: &mut Setup) {
        if !self.seen {
            setup.cannot("worn items: no paperdoll state before the start".to_owned());
            return;
        }
        if self.slots_borrowed {
            setup.cannot(
                "worn items: the slot ids come from another ledger of the character; its slot \
                 order is taken as this one's (Inferred)"
                    .to_owned(),
            );
        }
        if !self.items_borrowed.is_empty() {
            let borrowed: Vec<String> = self
                .items_borrowed
                .iter()
                .filter_map(|index| {
                    Some((
                        self.visible_slots.get(*index)?,
                        self.visible_items.get(*index)?,
                    ))
                })
                .map(|(slot_id, item)| {
                    format!("{ITEM_INDEX_PREFIX}{} in {slot_id}", item.item_index)
                })
                .collect();
            setup.cannot(format!(
                "worn items: {} come from another ledger of the character, which this ledger \
                 never sent (Inferred)",
                borrowed.join(", ")
            ));
        }
        if self.visible_slots.whole
            && self.visible_items.whole
            && self.visible_slots.len != self.visible_items.len
        {
            setup.cannot(format!(
                "worn items: {} visible slots for {} items",
                self.visible_slots.len, self.visible_items.len
            ));
            return;
        }
        if !(self.visible_slots.whole && self.visible_items.whole) {
            let no_slot: Vec<String> = self
                .visible_items
                .sent()
                .filter(|(index, _)| self.visible_slots.get(*index).is_none())
                .map(|(index, item)| format!("{ITEM_INDEX_PREFIX}{} at {index}", item.item_index))
                .collect();
            setup.cannot(format!(
                "worn items: the ledger sent {} of {} visible slots before the start; the others \
                 are taken off, so no gear of an earlier run stays; items sent without their \
                 slot: {}",
                self.visible().count(),
                self.visible_slots.len.max(self.visible_items.len),
                if no_slot.is_empty() {
                    NONE.to_owned()
                } else {
                    no_slot.join(", ")
                }
            ));
        }
        for slot_id in self.unsent_slots() {
            setup.gm_lines.push(format!("!takeoff {slot_id}"));
        }
        for (slot_id, item) in self.visible() {
            if item.item_index == NO_ITEM {
                setup.gm_lines.push(format!("!takeoff {slot_id}"));
                continue;
            }
            setup.gm_lines.push(format!(
                "!wear {ITEM_INDEX_PREFIX}{} {slot_id} {}",
                item.item_index, item.gear_score
            ));
            if item.perks.iter().any(|perk| *perk != 0) {
                setup.cannot(format!(
                    "perks {:?} of item {ITEM_INDEX_PREFIX}{} in slot {slot_id}: `!wear` gives \
                     the item's own fixed perks only",
                    item.perks, item.item_index
                ));
            }
        }
        let hidden: Vec<String> = self
            .hidden_slots
            .sent()
            .filter_map(|(index, slot_id)| Some((slot_id, self.hidden_items.get(index)?)))
            .filter(|(_, item)| item.item_index != NO_ITEM)
            .map(|(slot_id, item)| format!("{ITEM_INDEX_PREFIX}{} in {slot_id}", item.item_index))
            .collect();
        if !hidden.is_empty() {
            setup.cannot(format!(
                "hidden slots (jewellery, tools, quick slots): {}; not set",
                hidden.join(", ")
            ));
        }
    }
}

/// What one side's server sent of the own player so far.
#[derive(Debug, Default)]
pub struct StartReader {
    own: OwnStateReader,
    progression_seen: bool,
    level: Option<u32>,
    health: Option<f32>,
    health_max: Option<f32>,
    masteries: Masteries,
    worn: Worn,
    /// The bag's slots, as the last container states of the bag left them.
    bag: Kept<ItemRecord>,
    /// The weapon trees and ability keys.
    tree: TreeState,
    map: Option<LevelMap>,
    unread: Vec<Unread>,
}

impl StartReader {
    /// This start with the slot lists of `other`, a start of the same character that has them
    /// whole, where this ledger did not send its own whole: a ledger that starts after the login
    /// sends only the changed items (retail run `rapid-movement-and-weapons`: items at indexes
    /// 5 and 7, no slot id; the character's 2026-12-14 login lists slots 0, 27, 4, 3, 48, 25,
    /// 2, 24, 1). A visible item this ledger never sent is `other`'s (Inferred: the retail run
    /// plays sword and shield moves, and only the 12-14 login names the shield). The weapon
    /// trees fill the same way ([`TreeState::fill_from`]).
    #[must_use]
    pub fn with_slots_of(mut self, other: Option<&Self>) -> Self {
        let Some(other) = other else {
            return self;
        };
        let worn = &mut self.worn;
        if !worn.visible_slots.whole && other.worn.visible_slots.whole {
            worn.visible_slots = other.worn.visible_slots.clone();
            worn.slots_borrowed = true;
        }
        if !worn.hidden_slots.whole && other.worn.hidden_slots.whole {
            worn.hidden_slots = other.worn.hidden_slots.clone();
            worn.slots_borrowed = true;
        }
        for (index, item) in other.worn.visible_items.sent() {
            if worn.visible_items.get(index).is_none() {
                worn.visible_items.known.insert(index, item);
                worn.items_borrowed.push(index);
            }
        }
        self.tree.fill_from(&other.tree);
        self
    }

    /// The retail start: the server messages of `messages` (one connection, in ledger order)
    /// before `start_ms`.
    pub fn read(messages: &[RawMessage], start_ms: u64) -> Self {
        let mut reader = Self::default();
        for message in messages
            .iter()
            .filter(|message| message.direction == SERVER_TO_CLIENT && message.time_ms < start_ms)
        {
            let read = server_envelopes(&message.payload).and_then(|envelopes| {
                envelopes
                    .iter()
                    .try_for_each(|envelope| reader.add(message.record, message.time_ms, envelope))
            });
            if let Err(reason) = read {
                reader.unread.push(Unread {
                    record: message.record,
                    reason,
                });
            }
        }
        reader
    }

    /// Adds one server envelope, of record `record` at `time_ms`.
    ///
    /// # Errors
    ///
    /// Returns the reason when a bundle, a 1635 or an own member does not read.
    pub fn add(&mut self, record: u32, time_ms: u64, envelope: &Envelope) -> Result<(), String> {
        if envelope.type_index() == Some(LEVEL_INFO_CHANGED_MSG_TYPE_INDEX) {
            let level =
                LevelInfoChangedMsg::decode(&envelope.body).map_err(|error| error.to_string())?;
            self.map = Some(LevelMap {
                name: String::from_utf8_lossy(level.level.map_name).into_owned(),
                reserved: level.reserved,
                client_context: level.client_context,
            });
            return Ok(());
        }
        let members = own_members(envelope)?;
        for member in &members {
            match &member.state {
                MemberState::Progression(progression) => self.add_progression(progression),
                MemberState::Vitals(vitals) => self.add_vitals(vitals),
                MemberState::CategoricalProgression(state) => self.masteries.add(state),
                MemberState::Paperdoll(state) => self.worn.add(state),
                MemberState::ProgressionPoints(state) => self.tree.add_points(state),
                MemberState::Abilities(state) => self.tree.add_abilities(state),
                MemberState::Container(state) if member.component == BAG_COMPONENT => {
                    self.bag.apply(state.items.as_ref());
                }
                _ => {}
            }
        }
        self.own.add_members(record, time_ms, &members)
    }

    /// The GM lines that empty the bag: one `!take` per bag stack, in bag order (a `!take` by
    /// item index takes one bag stack of the item, never a worn one). The bot sends them before
    /// the setup, so the items each `!wear` puts in the bag do not pile up from run to run until
    /// the bag weighs past the limit at which the game data stops every move (`IfEncumbered`).
    pub fn bag_take_lines(&self) -> Vec<String> {
        self.bag
            .sent()
            .map(|(_, item)| item)
            .filter(|item| item.item_index != NO_ITEM)
            .map(|item| format!("!take {ITEM_INDEX_PREFIX}{}", item.item_index))
            .collect()
    }

    /// The GM lines that take off what we wear in a visible slot that `retail` does not list
    /// (the retail setup's `!wear` and `!takeoff` lines set the listed ones): per slot a
    /// `!takeoff`, then a `!take` of its item, which the takeoff put in the bag. An item left on
    /// from an earlier run of another window changes the load (a shield turns the bow's
    /// `Dodge_Roll_Fast` into `Dodge_Roll`). A slot the retail ledger did not send counts as not
    /// listed, so each run starts from the same gear whatever the run before left on.
    pub fn unlisted_worn_lines(&self, retail: &StartReader) -> Vec<String> {
        let retail_slots: Vec<u32> = retail
            .worn
            .visible_slots
            .sent()
            .map(|(_, slot_id)| slot_id)
            .collect();
        self.worn
            .worn_items()
            .filter(|(slot_id, _)| !retail_slots.contains(slot_id))
            .flat_map(|(slot_id, item)| {
                [
                    format!("!takeoff {slot_id}"),
                    format!("!take {ITEM_INDEX_PREFIX}{}", item.item_index),
                ]
            })
            .collect()
    }

    fn add_progression(&mut self, progression: &ProgressionState) {
        self.progression_seen = true;
        self.level = progression.level.or(self.level);
    }

    fn add_vitals(&mut self, vitals: &VitalsState) {
        if let Some(slot) = &vitals.slot_0 {
            self.health = slot.health_amount.or(self.health);
            self.health_max = slot.health_max.or(self.health_max);
        }
    }

    /// What the side has after its last own state; `None` before any.
    pub fn own(&self) -> Option<&KeptState> {
        self.own.states().last().map(|state| &state.kept)
    }

    /// The weapon trees and ability keys.
    pub const fn tree(&self) -> &TreeState {
        &self.tree
    }

    /// The weapon option of the last `activeMap`, counted from 0 (the main-hand option slots,
    /// in the order of the weapon keys); `None` before a paperdoll state that sends one.
    pub fn active_weapon(&self) -> Option<u32> {
        self.worn.active_weapon()
    }

    /// Retail's active weapon is sheathed at the start ([`Self::active_weapon`] in the last
    /// `sheatheMap`); `None` before both maps.
    pub fn weapon_sheathed(&self) -> Option<bool> {
        self.worn.weapon_sheathed()
    }

    /// The number of own states read.
    pub fn own_states(&self) -> usize {
        self.own.states().len()
    }

    /// The map of the last 1635.
    pub const fn map(&self) -> Option<&LevelMap> {
        self.map.as_ref()
    }

    /// The one-based level: the last level sent, or [`FIRST_LEVEL`] when progression states
    /// came without one; `None` before any progression state.
    fn level(&self) -> Option<u32> {
        match self.level {
            Some(level) => Some(level + 1),
            None => self.progression_seen.then_some(FIRST_LEVEL),
        }
    }

    /// The setup of this start (design 2.3): the GM lines in the order to send them, then one
    /// "cannot yet" line per item that no GM line matches.
    pub fn setup(&self) -> Setup {
        let mut setup = Setup::default();
        match self.level() {
            Some(level) => setup.gm_lines.push(format!("!level {level}")),
            None => setup.cannot("level: no progression state before the start".to_owned()),
        }
        self.worn.setup(&mut setup);
        match self.active_weapon() {
            Some(option) => setup.cannot(format!(
                "active weapon option {option}: no GM line sets it; the lead-in draws it with a \
                 recorded press of its weapon key when the connection has one"
            )),
            None => setup.cannot("active weapon: no active map before the start".to_owned()),
        }
        match self.own().and_then(|own| own.place) {
            Some(place) => {
                setup
                    .gm_lines
                    .push(format!("!tp {} {} {}", place.x, place.y, place.z()))
            }
            None => setup.cannot("place: no own place before the start".to_owned()),
        }
        // `!heal` also raises a character that fell in an earlier run: a retail character that
        // stands at the start gets it even with partial health.
        match (self.health, self.health_max) {
            (Some(health), Some(max)) if health == max => setup.gm_lines.push("!heal".to_owned()),
            (Some(health), Some(max)) if health > NO_HEALTH => {
                setup.gm_lines.push("!heal".to_owned());
                setup.cannot(format!(
                    "health {health} of {max}: `!heal` sets full health only"
                ));
            }
            (Some(health), Some(max)) => setup.cannot(format!(
                "health {health} of {max}: the retail character is down at the start"
            )),
            // A retail ledger that sends no vitals before the start still has a character that
            // plays the window: `!heal` raises one that an earlier run left down.
            _ => {
                setup.gm_lines.push("!heal".to_owned());
                setup.cannot(
                    "health: no vitals before the start; `!heal` sets full health".to_owned(),
                );
            }
        }
        match (self.masteries.seen, self.masteries.entries()) {
            (false, _) => {
                setup
                    .gm_lines
                    .push(format!("!mastery all {TOP_MASTERY_RANK}"));
                setup.cannot(format!(
                    "weapon masteries: no categorical progression state before the start; every \
                     weapon gets rank {TOP_MASTERY_RANK}, so the window's tree picks have points"
                ));
            }
            (true, None) => setup.cannot(
                "weapon masteries: the id, rank and points lists differ in length or were not \
                 sent whole"
                    .to_owned(),
            ),
            // The ledger names each progression by its wire id; the server takes it as `0x` and
            // hex. The rank, then the experience inside it, as retail had them.
            (true, Some(entries)) => {
                for entry in entries {
                    let wire_id = format!("{:#010x}", entry.progression_id);
                    setup
                        .gm_lines
                        .push(format!("!mastery {wire_id} {}", u32::from(entry.rank) + 1));
                    if entry.points > 0 {
                        setup
                            .gm_lines
                            .push(format!("!masteryxp {wire_id} {}", entry.points));
                    }
                }
            }
        }
        if let Some(trees) = self.tree.cannot() {
            setup.cannot(trees);
        }
        for item in NO_GM_COMMAND {
            setup.cannot(item.to_owned());
        }
        setup.cannot(FACTION_CANNOT_YET.to_owned());
        setup.cannot(match &self.map {
            Some(map) => format!(
                "level or instance: retail is on {} (reserved {}); no GM command changes it, \
                 the precheck compares it",
                map.name, map.reserved
            ),
            None => "level or instance: no 1635 before the start".to_owned(),
        });
        for unread in &self.unread {
            setup.cannot(format!(
                "server record {} does not read ({}): a setup value in it is missing",
                unread.record, unread.reason
            ));
        }
        setup
    }

    /// The precheck of `ours` against this side's start (design 2.4): the own state's layer
    /// states and sequences (their start times count on each side's own clock), its place, its
    /// movement flags, and the level map. A layer or a map this side's ledger never holds (a
    /// capture that began after the server sent it) is a note: nothing is known to compare.
    pub fn precheck(&self, ours: &Self) -> Precheck {
        let mut out = Precheck::default();
        match (self.own(), ours.own()) {
            (Some(retail), Some(our)) => own_differences(retail, our, &mut out),
            (retail, our) => out.differs.push(format!(
                "own state: retail {}, ours {}",
                presence(retail.is_some()),
                presence(our.is_some())
            )),
        }
        let name = |map: Option<&LevelMap>| map.map(|map| map.name.clone());
        if self.map().is_none() && ours.map().is_some() {
            out.notes.push(format!(
                "level map: retail not recorded, ours {:?}",
                name(ours.map())
            ));
        } else if name(self.map()) != name(ours.map()) {
            out.differs.push(format!(
                "level map: retail {:?}, ours {:?}",
                name(self.map()),
                name(ours.map())
            ));
        }
        out
    }
}

fn presence(present: bool) -> &'static str {
    if present { "has one" } else { "has none" }
}

/// The result of the precheck (design 2.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Precheck {
    /// The start fields that differ: the window is not judged.
    pub differs: Vec<String>,
    /// The start differences that do not stop the judge, shown in the report: a place gap the
    /// retail client keeps at rest, and the input throttle, a session flag of the server.
    pub notes: Vec<String>,
}

fn own_differences(retail: &KeptState, ours: &KeptState, out: &mut Precheck) {
    for layer in 0..SLAYER_LAYERS {
        let (left, right) = (retail.layers[layer], ours.layers[layer]);
        if !left.is_sent() && right.is_sent() {
            out.notes.push(format!(
                "L{layer}: retail not recorded, ours state {:?} sequence {:?}",
                right.state, right.sequence
            ));
            continue;
        }
        if left.state != right.state {
            out.differs.push(format!(
                "L{layer} state: retail {:?}, ours {:?}",
                left.state, right.state
            ));
        }
        if left.sequence != right.sequence {
            out.differs.push(format!(
                "L{layer} sequence: retail {:?}, ours {:?}",
                left.sequence, right.sequence
            ));
        }
    }
    if retail.place != ours.place {
        place_difference(retail.place, ours.place, out);
    }
    let movement_bits = |state: &KeptState| state.data_bits.map(|bits| bits & !THROTTLE_BIT);
    if movement_bits(retail) != movement_bits(ours) {
        out.differs.push(format!(
            "data bits: retail {:?}, ours {:?}",
            retail.data_bits, ours.data_bits
        ));
    }
    if retail.throttled() != ours.throttled() {
        out.notes.push(format!(
            "input throttle (data bit 5): retail {:?}, ours {:?}: a session flag of the server, \
             a lead to study, not a setup gap",
            retail.throttled(),
            ours.throttled()
        ));
    }
}

/// The damage messages (type 3601, damage the player takes) one side's server sent from
/// `from_ms` up to `to_ms`. A record that does not read counts none (the own states name it).
pub fn damage_taken(messages: &[RawMessage], from_ms: u64, to_ms: u64) -> usize {
    messages
        .iter()
        .filter(|message| {
            message.direction == SERVER_TO_CLIENT && (from_ms..to_ms).contains(&message.time_ms)
        })
        .filter_map(|message| server_envelopes(&message.payload).ok())
        .flatten()
        .filter(|envelope| envelope.type_index() == Some(ON_DAMAGE_TYPE_INDEX))
        .count()
}

/// The difference that stops the judge when the two sides took a different number of hits in
/// their settle and window: retail and ours each meet the creatures of their own world, so a
/// hit that one side takes and the other does not is not a fault of the server's movement or
/// actions (design 2.4). A window in which both took the same number stays judged (the sword
/// control window: retail 3, ours 3).
pub fn damage_difference(retail: usize, ours: usize) -> Option<String> {
    (retail != ours).then(|| {
        format!(
            "damage taken (3601) from the settle to the window end: retail {retail}, ours \
             {ours}: the creatures of the two worlds differ"
        )
    })
}

/// A place gap the retail client keeps at rest (within its idle limits, no correction:
/// `FUN_144870090`, [`CorrectionLimits::RETAIL`]) is a note; any other place difference stops
/// the judge.
fn place_difference(
    retail: Option<InputPosition>,
    ours: Option<InputPosition>,
    out: &mut Precheck,
) {
    let line = format!(
        "place: retail {}, ours {}",
        place_text(retail),
        place_text(ours)
    );
    let Some((left, right)) = retail.zip(ours) else {
        out.differs.push(line);
        return;
    };
    let ground_m = (left.x - right.x).hypot(left.y - right.y);
    let height_m = (left.z() - right.z()).abs();
    let gap = format!(
        "{line}, gap {:.METRE_DIGITS$} m (ground {ground_m:.METRE_DIGITS$} m, height \
         {height_m:.METRE_DIGITS$} m)",
        distance_m(left, right)
    );
    if !CorrectionLimits::RETAIL.corrects(ground_m, height_m, true) {
        out.notes
            .push(format!("{gap}: within the retail client's rest limits"));
    } else {
        out.differs.push(gap);
    }
}

fn place_text(place: Option<InputPosition>) -> String {
    place.map_or_else(
        || "-".to_owned(),
        |at| format!("{},{},{}", at.x, at.y, at.z()),
    )
}

/// The setup of a window: the GM lines and what they cannot match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Setup {
    /// The GM lines, in the order to send them.
    pub gm_lines: Vec<String>,
    /// One line per item that no GM line matches.
    pub cannot_yet: Vec<String>,
}

impl Setup {
    fn cannot(&mut self, item: String) {
        self.cannot_yet.push(item);
    }

    /// The GM lines, then one `cannot yet: <item>` line per item.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for line in &self.gm_lines {
            // Writes to a `String` do not fail.
            let _ = writeln!(out, "{line}");
        }
        for item in &self.cannot_yet {
            let _ = writeln!(out, "{CANNOT_YET}{item}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use nw_capture::test_support::envelope;
    use nw_capture::{connection_messages, connections};
    use nw_messages::{
        AlcState, BundleMember, ContainerState, FullList, ListChange, MasteryChange, MasteryFields,
        REPLICATED_STATE_BUNDLE_TYPE_INDEX,
    };

    use super::*;
    use nw_rep_client::test_data::{OWN_ALC_KEY, OwnAlc, TestLedger, own_bundle_body};

    /// Member keys of the test bundles (any key reads; the class names the state).
    const PROGRESSION_KEY: u64 = 70;
    const VITALS_KEY: u64 = 3;
    const CATEGORICAL_KEY: u64 = 65;
    const LEVEL: u32 = 4;
    const EXPERIENCE: u32 = 100;
    const HEALTH_MAX: u32 = 500;
    const MASTERY: MasteryEntry = MasteryEntry {
        progression_id: 0x1234_5678,
        rank: 2,
        points: 30,
    };
    const VERSION: u64 = 1;
    const RAISED_RANK: u16 = 3;

    fn bundle(members: Vec<BundleMember>) -> Vec<u8> {
        envelope(REPLICATED_STATE_BUNDLE_TYPE_INDEX, own_bundle_body(members))
    }

    fn place() -> InputPosition {
        InputPosition::from_metres(10.5, 20.25, 30.0).expect("finite")
    }

    fn start_of(ledger: &TestLedger, start_ms: u64) -> StartReader {
        let bytes = ledger.bytes();
        let span = connections(&bytes).expect("connections")[0];
        let messages = connection_messages(&bytes, span.id)
            .expect("messages")
            .messages;
        StartReader::read(&messages, start_ms)
    }

    #[test]
    fn a_full_start_gives_level_place_and_heal_lines() {
        let mut ledger = TestLedger::default();
        ledger
            .server(&[envelope(
                LEVEL_INFO_CHANGED_MSG_TYPE_INDEX,
                LevelInfoChangedMsg::open_world(1, 1, 0)
                    .encode()
                    .expect("1635"),
            )])
            .server(&[bundle(vec![
                BundleMember {
                    component: PROGRESSION_KEY,
                    state: MemberState::Progression(ProgressionState::login_at_level(
                        LEVEL, EXPERIENCE,
                    )),
                },
                BundleMember {
                    component: VITALS_KEY,
                    state: MemberState::Vitals(VitalsState::player(HEALTH_MAX, HEALTH_MAX)),
                },
                BundleMember {
                    component: CATEGORICAL_KEY,
                    state: MemberState::CategoricalProgression(CategoricalProgressionState::full(
                        VERSION,
                        &[MASTERY],
                    )),
                },
                BundleMember {
                    component: OWN_ALC_KEY,
                    state: MemberState::Alc(AlcState::at_position(place())),
                },
            ])]);
        let setup = start_of(&ledger, u64::MAX).setup();
        let at = place();
        assert_eq!(
            setup.gm_lines,
            [
                format!("!level {}", LEVEL + 1),
                format!("!tp {} {} {}", at.x, at.y, at.z()),
                "!heal".to_owned(),
                "!mastery 0x12345678 3".to_owned(),
                "!masteryxp 0x12345678 30".to_owned()
            ]
        );
        assert!(
            !setup
                .cannot_yet
                .iter()
                .any(|item| item.contains("0x12345678")),
            "{setup:?}"
        );
        assert!(
            setup
                .cannot_yet
                .iter()
                .any(|item| item == FACTION_CANNOT_YET)
        );
        let text = setup.render();
        assert!(text.starts_with("!level 5\n"));
        assert!(
            text.lines()
                .skip(setup.gm_lines.len())
                .all(|line| line.starts_with(CANNOT_YET))
        );
    }

    #[test]
    fn the_bag_is_emptied_with_one_take_per_bag_stack() {
        /// Two item indexes; 0 is an empty slot.
        const HAMMER: u32 = 11;
        const BOOTS: u32 = 12;
        /// A container of another component than the bag.
        const OTHER_CONTAINER: u64 = 76;
        let item = |item_index| ItemRecord {
            quantity: u32::from(item_index != NO_ITEM),
            item_index,
            ..ItemRecord::default()
        };
        let container = |component, elements| BundleMember {
            component,
            state: MemberState::Container(ContainerState {
                items: Some(ReplicatedList::Full(FullList {
                    version: Some(VERSION),
                    elements,
                })),
                ..ContainerState::default()
            }),
        };
        let mut ledger = TestLedger::default();
        ledger.server(&[bundle(vec![
            container(
                BAG_COMPONENT,
                vec![item(HAMMER), item(NO_ITEM), item(BOOTS), item(HAMMER)],
            ),
            container(OTHER_CONTAINER, vec![item(HAMMER + BOOTS)]),
        ])]);
        assert_eq!(
            start_of(&ledger, u64::MAX).bag_take_lines(),
            [
                format!("!take #{HAMMER}"),
                format!("!take #{BOOTS}"),
                format!("!take #{HAMMER}")
            ]
        );
        assert!(StartReader::default().bag_take_lines().is_empty());
    }

    #[test]
    fn damage_counts_the_3601s_of_the_server_in_the_span_only() {
        /// One damage message (its body is not read).
        fn damage() -> Vec<u8> {
            envelope(ON_DAMAGE_TYPE_INDEX, Vec::new())
        }
        let mut ledger = TestLedger::default();
        ledger
            .server(&[damage()])
            .server(&[OwnAlc::default().bundle_envelope()])
            .server(&[damage(), damage()]);
        let bytes = ledger.bytes();
        let span = connections(&bytes).expect("connections")[0];
        let messages = connection_messages(&bytes, span.id)
            .expect("messages")
            .messages;
        let first_ms = messages[0].time_ms;
        let last_ms = messages[messages.len() - 1].time_ms;
        assert_eq!(damage_taken(&messages, first_ms, last_ms + 1), 3);
        assert_eq!(damage_taken(&messages, first_ms + 1, last_ms + 1), 2);
        assert_eq!(damage_taken(&messages, first_ms + 1, last_ms), 0);
        assert_eq!(damage_difference(0, 0), None);
        assert_eq!(
            damage_difference(3, 3),
            None,
            "the same hits on both sides stay judged"
        );
        assert!(
            damage_difference(0, 2).is_some_and(|line| line.contains("retail 0, ours 2")),
            "a hit on ours alone stops the judge"
        );
    }

    #[test]
    fn a_start_before_any_state_matches_nothing_and_heals() {
        let mut ledger = TestLedger::default();
        ledger.server(&[OwnAlc::default().bundle_envelope()]);
        let setup = start_of(&ledger, 0).setup();
        assert_eq!(
            setup.gm_lines,
            [
                "!heal".to_owned(),
                format!("!mastery all {TOP_MASTERY_RANK}")
            ],
            "a character an earlier run left down stands up; with no mastery state, every \
             weapon gets the top rank"
        );
        for item in [
            "level:",
            "worn items:",
            "place:",
            "health:",
            "weapon masteries:",
        ] {
            assert!(
                setup.cannot_yet.iter().any(|line| line.starts_with(item)),
                "{item}"
            );
        }
    }

    #[test]
    fn a_progression_without_a_level_is_level_one_and_health_not_full_is_named() {
        let mut ledger = TestLedger::default();
        ledger.server(&[bundle(vec![
            BundleMember {
                component: PROGRESSION_KEY,
                state: MemberState::Progression(ProgressionState::login(EXPERIENCE)),
            },
            BundleMember {
                component: VITALS_KEY,
                state: MemberState::Vitals(VitalsState::player(HEALTH_MAX - 1, HEALTH_MAX)),
            },
        ])]);
        let setup = start_of(&ledger, u64::MAX).setup();
        assert_eq!(
            setup.gm_lines,
            [
                format!("!level {FIRST_LEVEL}"),
                "!heal".to_owned(),
                format!("!mastery all {TOP_MASTERY_RANK}")
            ],
            "a standing character gets `!heal`, which also raises one that fell"
        );
        assert!(
            setup
                .cannot_yet
                .iter()
                .any(|line| line.starts_with("health 499 of 500"))
        );
    }

    #[test]
    fn a_character_down_at_the_start_gets_no_heal() {
        const DOWN: u32 = 0;
        let mut ledger = TestLedger::default();
        ledger.server(&[bundle(vec![BundleMember {
            component: VITALS_KEY,
            state: MemberState::Vitals(VitalsState::player(DOWN, HEALTH_MAX)),
        }])]);
        let setup = start_of(&ledger, u64::MAX).setup();
        assert_eq!(
            setup.gm_lines,
            [format!("!mastery all {TOP_MASTERY_RANK}")],
            "{setup:?}"
        );
        assert!(
            setup
                .cannot_yet
                .iter()
                .any(|line| line.ends_with("the retail character is down at the start"))
        );
    }

    #[test]
    fn the_active_weapon_is_the_first_main_hand_option_of_the_active_map() {
        use nw_messages::PaperdollPublic;

        const OFF_HAND_SLOT: u32 = 27;
        let mut worn = Worn::default();
        assert_eq!(worn.active_weapon(), None, "no map yet");
        let active = |slots: &[u32]| PaperdollState {
            public: Some(PaperdollPublic {
                active: Some(SlotBits::of(slots.iter().copied())),
                ..PaperdollPublic::default()
            }),
            ..PaperdollState::default()
        };
        worn.add(&active(&[slot::MAIN_HAND_OPTION_2, OFF_HAND_SLOT]));
        assert_eq!(worn.active_weapon(), Some(1));
        worn.add(&PaperdollState::default());
        assert_eq!(
            worn.active_weapon(),
            Some(1),
            "a state with no map keeps it"
        );
        worn.add(&active(&[OFF_HAND_SLOT]));
        assert_eq!(worn.active_weapon(), None, "no main-hand option set");
    }

    #[test]
    fn the_active_weapon_is_sheathed_when_the_sheathe_map_holds_its_slot() {
        use nw_messages::PaperdollPublic;

        let maps = |sheathed: &[u32]| PaperdollState {
            public: Some(PaperdollPublic {
                sheathed: Some(SlotBits::of(sheathed.iter().copied())),
                active: Some(SlotBits::of([slot::MAIN_HAND_OPTION_2])),
                ..PaperdollPublic::default()
            }),
            ..PaperdollState::default()
        };
        let mut worn = Worn::default();
        assert_eq!(worn.weapon_sheathed(), None, "no maps yet");
        worn.add(&maps(&[slot::MAIN_HAND_OPTION_1, slot::MAIN_HAND_OPTION_2]));
        assert_eq!(worn.weapon_sheathed(), Some(true));
        worn.add(&maps(&[slot::MAIN_HAND_OPTION_1]));
        assert_eq!(worn.weapon_sheathed(), Some(false), "option 2 drawn");
    }

    #[test]
    fn a_mastery_change_sets_and_appends_entries() {
        let mut masteries = Masteries::default();
        masteries.add(&CategoricalProgressionState::full(VERSION, &[MASTERY]));
        let raised = MasteryEntry {
            rank: RAISED_RANK,
            ..MASTERY
        };
        masteries.add(&CategoricalProgressionState::changes(
            VERSION,
            &[
                MasteryChange {
                    index: 0,
                    entry: raised,
                    fields: MasteryFields::RANK_AND_POINTS,
                },
                MasteryChange {
                    index: 1,
                    entry: MASTERY,
                    fields: MasteryFields::ALL,
                },
            ],
        ));
        assert_eq!(masteries.entries(), Some(vec![raised, MASTERY]));
    }

    #[test]
    fn a_list_change_past_the_end_leaves_the_elements_between_unknown() {
        let change = |index, value| {
            ReplicatedList::Changes(vec![ListChange {
                index,
                version: VERSION,
                value,
            }])
        };
        let mut list = Kept::default();
        list.apply(Some(&change(2, 3_u32)));
        assert_eq!(
            (list.get(2), list.get(0), list.whole()),
            (Some(3), None, None)
        );
        list.apply(Some(&ReplicatedList::Full(FullList {
            version: Some(VERSION),
            elements: vec![7, 8],
        })));
        assert_eq!(list.whole(), Some(vec![7, 8]));
        list.apply(Some(&change(2, 9)));
        assert_eq!(
            list.whole(),
            Some(vec![7, 8, 9]),
            "an append keeps the list whole"
        );
        list.apply(Some(&change(4, 1)));
        assert_eq!(list.whole(), None, "a gap does not");
        assert_eq!(
            list.sent().collect::<Vec<_>>(),
            [(0, 7), (1, 8), (2, 9), (4, 1)]
        );
    }

    #[test]
    fn worn_items_give_wear_and_take_off_lines() {
        use nw_messages::{PaperdollOwner, PaperdollPublic};

        const SWORD_INDEX: u32 = 1207;
        const SWORD_SCORE: u32 = 125;
        const RING_INDEX: u32 = 88;
        const RING_SLOT: u32 = 7;
        const PERK: u32 = 41;
        fn full<T>(elements: Vec<T>) -> Option<ReplicatedList<T>> {
            Some(ReplicatedList::Full(FullList {
                version: Some(VERSION),
                elements,
            }))
        }
        let sword = ItemRecord {
            item_index: SWORD_INDEX,
            gear_score: SWORD_SCORE,
            ..ItemRecord::default()
        };
        let state = PaperdollState {
            owner: Some(PaperdollOwner {
                visible_items: full(vec![
                    sword,
                    ItemRecord {
                        perks: [PERK, 0, 0, 0, 0],
                        ..sword
                    },
                    ItemRecord::default(),
                ]),
                hidden_slots: full(vec![RING_SLOT]),
                hidden_items: full(vec![ItemRecord {
                    item_index: RING_INDEX,
                    ..ItemRecord::default()
                }]),
                ..PaperdollOwner::default()
            }),
            public: Some(PaperdollPublic {
                visible_slots: full(vec![
                    slot::MAIN_HAND_OPTION_1,
                    slot::MAIN_HAND_OPTION_2,
                    slot::OFF_HAND_OPTION_1,
                ]),
                ..PaperdollPublic::default()
            }),
        };
        let mut worn = Worn::default();
        worn.add(&state);
        let mut setup = Setup::default();
        worn.setup(&mut setup);
        assert_eq!(
            setup.gm_lines,
            [
                format!("!wear #{SWORD_INDEX} 24 {SWORD_SCORE}"),
                format!("!wear #{SWORD_INDEX} 25 {SWORD_SCORE}"),
                "!takeoff 27".to_owned()
            ]
        );
        assert_eq!(setup.cannot_yet.len(), 2, "{setup:?}");
        assert!(setup.cannot_yet[0].contains("in slot 25"));
        assert!(setup.cannot_yet[1].contains(&format!("#{RING_INDEX} in {RING_SLOT}")));
    }

    #[test]
    fn a_late_start_takes_the_slot_ids_of_another_start_of_the_character() {
        use nw_messages::{PaperdollOwner, PaperdollPublic};

        /// The retail run's bow, sent as a change at index 7 only, and the paperdoll component.
        const BOW_INDEX: u32 = 19933;
        const BOW_SCORE: u32 = 600;
        const BOW_AT: u32 = 7;
        const PAPERDOLL_COMPONENT: u64 = 1;
        /// The slot list of the character's own login (2026-12-14), and its shield at index 1.
        const LOGIN_SLOTS: [u32; 9] = [0, 27, 4, 3, 48, 25, 2, 24, 1];
        const SHIELD_INDEX: u32 = 16418;
        const SHIELD_SCORE: u32 = 572;
        const SHIELD_AT: u32 = 1;
        let start = |state: PaperdollState| {
            let mut ledger = TestLedger::default();
            ledger.server(&[bundle(vec![BundleMember {
                component: PAPERDOLL_COMPONENT,
                state: MemberState::Paperdoll(Box::new(state)),
            }])]);
            start_of(&ledger, u64::MAX)
        };
        let late = start(PaperdollState {
            owner: Some(PaperdollOwner {
                visible_items: Some(ReplicatedList::Changes(vec![ListChange {
                    index: BOW_AT,
                    version: VERSION,
                    value: ItemRecord {
                        item_index: BOW_INDEX,
                        gear_score: BOW_SCORE,
                        ..ItemRecord::default()
                    },
                }])),
                ..PaperdollOwner::default()
            }),
            ..PaperdollState::default()
        });
        let login = start(PaperdollState {
            public: Some(PaperdollPublic {
                visible_slots: Some(ReplicatedList::Full(FullList {
                    version: Some(VERSION),
                    elements: LOGIN_SLOTS.to_vec(),
                })),
                ..PaperdollPublic::default()
            }),
            owner: Some(PaperdollOwner {
                visible_items: Some(ReplicatedList::Changes(
                    [
                        (SHIELD_AT, SHIELD_INDEX, SHIELD_SCORE),
                        (BOW_AT, BOW_INDEX + 1, BOW_SCORE),
                    ]
                    .into_iter()
                    .map(|(index, item_index, gear_score)| ListChange {
                        index,
                        version: VERSION,
                        value: ItemRecord {
                            item_index,
                            gear_score,
                            ..ItemRecord::default()
                        },
                    })
                    .collect(),
                )),
                ..PaperdollOwner::default()
            }),
        });
        let wear = format!(
            "!wear #{BOW_INDEX} {} {BOW_SCORE}",
            slot::MAIN_HAND_OPTION_1
        );
        let alone = late.setup();
        assert!(!alone.gm_lines.contains(&wear), "{alone:?}");
        let setup = late.with_slots_of(Some(&login)).setup();
        assert!(setup.gm_lines.contains(&wear), "{setup:?}");
        let shield = format!("!wear #{SHIELD_INDEX} {} {SHIELD_SCORE}", LOGIN_SLOTS[1]);
        assert!(
            setup.gm_lines.contains(&shield),
            "an item this ledger never sent is the other ledger's: {setup:?}"
        );
        for (index, slot_id) in (0..).zip(LOGIN_SLOTS) {
            let takeoff = format!("!takeoff {slot_id}");
            assert_eq!(
                setup.gm_lines.contains(&takeoff),
                index != BOW_AT && index != SHIELD_AT,
                "a slot neither ledger sent is taken off, this ledger's bow stays: {setup:?}"
            );
        }
        assert!(
            setup
                .cannot_yet
                .iter()
                .any(|line| line.contains("slot ids come from another ledger")),
            "{setup:?}"
        );
    }

    #[test]
    fn a_worn_slot_retail_does_not_list_is_taken_off_and_its_item_taken() {
        use nw_messages::{PaperdollOwner, PaperdollPublic};

        /// A bow and a shield, by item index, and the paperdoll component (any is read).
        const BOW_INDEX: u32 = 39427;
        const SHIELD_INDEX: u32 = 16048;
        const PAPERDOLL_COMPONENT: u64 = 1;
        let worn = |slots: Vec<u32>, items: Vec<u32>| {
            let mut ledger = TestLedger::default();
            ledger.server(&[bundle(vec![BundleMember {
                component: PAPERDOLL_COMPONENT,
                state: MemberState::Paperdoll(Box::new(PaperdollState {
                    owner: Some(PaperdollOwner {
                        visible_items: Some(ReplicatedList::Full(FullList {
                            version: Some(VERSION),
                            elements: items
                                .into_iter()
                                .map(|item_index| ItemRecord {
                                    item_index,
                                    ..ItemRecord::default()
                                })
                                .collect(),
                        })),
                        ..PaperdollOwner::default()
                    }),
                    public: Some(PaperdollPublic {
                        visible_slots: Some(ReplicatedList::Full(FullList {
                            version: Some(VERSION),
                            elements: slots,
                        })),
                        ..PaperdollPublic::default()
                    }),
                })),
            }])]);
            start_of(&ledger, u64::MAX)
        };
        let retail = worn(vec![slot::MAIN_HAND_OPTION_2], vec![BOW_INDEX]);
        let ours = worn(
            vec![
                slot::MAIN_HAND_OPTION_2,
                slot::OFF_HAND_OPTION_1,
                slot::CHEST,
            ],
            vec![BOW_INDEX, SHIELD_INDEX, NO_ITEM],
        );
        assert_eq!(
            ours.unlisted_worn_lines(&retail),
            [
                format!("!takeoff {}", slot::OFF_HAND_OPTION_1),
                format!("!take #{SHIELD_INDEX}")
            ],
            "the listed bow slot and the empty chest slot get no line"
        );
        assert!(retail.unlisted_worn_lines(&retail).is_empty());
        assert_eq!(
            ours.unlisted_worn_lines(&StartReader::default()),
            [
                format!("!takeoff {}", slot::MAIN_HAND_OPTION_2),
                format!("!take #{BOW_INDEX}"),
                format!("!takeoff {}", slot::OFF_HAND_OPTION_1),
                format!("!take #{SHIELD_INDEX}")
            ],
            "a slot the retail ledger did not send is taken off"
        );
    }

    #[test]
    fn the_precheck_names_each_field_that_differs() {
        const NEAR_M: f32 = 0.2;
        const FAR_M: f32 = 1.0;
        let start = |body_state, data_bits, place: InputPosition| {
            let mut ledger = TestLedger::default();
            ledger.server(&[bundle(vec![BundleMember {
                component: OWN_ALC_KEY,
                state: MemberState::Alc(AlcState::at_position(place)),
            }])]);
            ledger.server(&[OwnAlc {
                body_state: Some(body_state),
                data_bits: Some(data_bits),
                ..OwnAlc::default()
            }
            .bundle_envelope()]);
            start_of(&ledger, u64::MAX)
        };
        let moved = |metres: f32| {
            let at = place();
            InputPosition::from_metres(at.x + metres, at.y, at.z()).expect("finite")
        };
        let retail = start(2, 1, place());
        assert_eq!(
            retail.precheck(&retail),
            Precheck::default(),
            "the same start"
        );
        let ours = start(3, 1 | THROTTLE_BIT, moved(NEAR_M));
        let precheck = retail.precheck(&ours);
        assert_eq!(precheck.differs, ["L0 state: retail Some(2), ours Some(3)"]);
        assert_eq!(precheck.notes.len(), 2, "{precheck:?}");
        assert!(precheck.notes[0].ends_with("within the retail client's rest limits"));
        assert!(precheck.notes[1].starts_with("input throttle"));
        let far = retail.precheck(&start(2, 1, moved(FAR_M)));
        assert_eq!(far.differs.len(), 1, "{far:?}");
        assert!(far.differs[0].starts_with("place:"));
        assert_eq!(
            retail.precheck(&StartReader::default()).differs,
            ["own state: retail has one, ours has none"]
        );
        let unrecorded = StartReader::default().precheck(&retail);
        assert_eq!(
            unrecorded.differs,
            ["own state: retail has none, ours has one"]
        );
    }

    /// Body states (layer 0) of the unrecorded-field test.
    const BODY_STATE: u64 = 31;
    const OTHER_STATE: u64 = 27;

    /// A capture that began after the login holds no layer the server sent before it, and no
    /// 1635: those are notes, and the fields retail holds still count.
    #[test]
    fn a_layer_or_map_retail_never_recorded_is_a_note() {
        let start = |body_state: Option<u64>, map: bool| {
            let mut ledger = TestLedger::default();
            if map {
                ledger.server(&[envelope(
                    LEVEL_INFO_CHANGED_MSG_TYPE_INDEX,
                    LevelInfoChangedMsg::open_world(1, 1, 0)
                        .encode()
                        .expect("1635"),
                )]);
            }
            ledger.server(&[bundle(vec![BundleMember {
                component: OWN_ALC_KEY,
                state: MemberState::Alc(AlcState::at_position(place())),
            }])]);
            ledger.server(&[OwnAlc {
                body_state,
                ..OwnAlc::default()
            }
            .bundle_envelope()]);
            start_of(&ledger, u64::MAX)
        };
        let retail = start(None, false);
        let ours = start(Some(BODY_STATE), true);
        let map_name = ours.map().map(|map| map.name.clone());
        assert!(map_name.is_some());
        let precheck = retail.precheck(&ours);
        assert!(precheck.differs.is_empty(), "{precheck:?}");
        assert_eq!(
            precheck.notes,
            [
                format!("L0: retail not recorded, ours state Some({BODY_STATE}) sequence None"),
                format!("level map: retail not recorded, ours {map_name:?}"),
            ]
        );
        let changed = start(Some(BODY_STATE), false).precheck(&start(Some(OTHER_STATE), false));
        assert_eq!(
            changed.differs,
            [format!(
                "L0 state: retail Some({BODY_STATE}), ours Some({OTHER_STATE})"
            )]
        );
    }

    #[cfg(feature = "local-data")]
    #[test]
    fn the_newchar_ledger_gives_a_setup() {
        let Some(ledger) = nw_rep_client::retail_ledgers::read_retail_ledger(
            nw_rep_client::retail_ledgers::NEWCHAR_LEDGER,
        ) else {
            return;
        };
        let span = connections(&ledger).expect("connections")[0];
        let read = connection_messages(&ledger, span.id).expect("messages");
        let states = nw_rep_client::own_state::own_states(&read.messages).states;
        let found = crate::window::candidates(span.id, &read.messages, &states);
        let Some(window) = found
            .iter()
            .find(|candidate| candidate.check.is_ok())
            .map(|candidate| candidate.window)
        else {
            panic!("no clean window");
        };
        let setup = StartReader::read(&read.messages, window.from_ms).setup();
        println!("{}", setup.render());
        assert!(
            setup.gm_lines.iter().any(|line| line.starts_with("!tp ")),
            "the place is read"
        );
        assert!(
            setup
                .gm_lines
                .iter()
                .any(|line| line.starts_with("!level ")),
            "the level is read"
        );
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! `ActionListComponentServerFacet_ReceiveInputFromClient` (type 1589): the client's input
//! (replication note section 3, movement message note sections 1 to 4, both checked on every
//! captured body). Unmarshal `FUN_144867c70`, head `FUN_142a2e6b0`, record `FUN_142a25d90`.
//!
//! A record starts with a 24-bit mask. Mask bits 0 to 8 gate fixed fields. The later rows depend
//! on the record's prefix integer (mask bit 0) and on a gate byte (row 4); a record that does not
//! set them keeps the previous record's values. Most rows are gated by a mask bit at a moving
//! cursor. Parts whose meaning is Unknown are kept as raw bytes, so a body encodes back to the
//! same bytes; `encode` refuses a record whose fixed fields do not match its mask.
//!
//! The input history (Observed, five shared retail captures, 366,519 inputs: a long playthrough,
//! an expedition, a 3v3 match, an open world zone and a capture app recording): the records come
//! newest first, their counters fall by one, and no counter comes twice in one input. An input
//! holds 1 to 5 records: the newest and the older ones back to the newest record the server has
//! answered (the newest record's counter minus the newest own state number the client had
//! received was the record count minus 1 in most inputs; 2 or 3 records at a normal latency, 4
//! or 5 in the 3v3 match, never more than 5).
//!
//! The copy rule ([`ClientInputMsg::filled_records`], [`ClientInputMsg::history`]): a record
//! leaves out a field with its own mask bit (bits 0 to 8 and the rows with a cursor bit) when the
//! field equals that of the record written before it, the newer one; the first record leaves
//! out a field that equals the cleared record's (zero or `false`; bit 8 Unknown). Observed on the
//! same captures: of 4,251,293 left-out fields of older records whose value another input of
//! the same counter held, 4,249,965 equalled the newer record's; of the other 1,328, 1,303 were
//! row 16 and 18 row 5 (rows the newer record's prefix or gate left out of its own layout:
//! Inferred, the client copies the whole record before it, rows outside its layout too). A
//! present field of bits 0 to 3, 5 and 8 never equalled the newer record's, of bit 6 in 18 of
//! 637,994. Bits 4 and 7 are sometimes written again with an equal wire value (Inferred: the
//! client compares the unquantized value). Rows 1, 12 and 13 have no mask bit: they are written
//! in every record whose prefix holds them. The slots and the tag after the position are
//! written in every record.

pub use crate::client_keys::GAMEPAD_FLAG_BIT;
use crate::client_keys::{ClientControls, ClientKey};
use crate::position::{height_from_raw, height_to_raw};
use crate::wire::{BodyCodec, MessageError, RAW_ID_LEN, Reader, Writer, entity_of_raw_id};

/// File slot of `ReceiveInputFromClient`.
pub const RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX: u64 = 1589;
/// Height of a raw `z` of 0 in an input position, in metres.
pub const INPUT_Z_MIN: f32 = -100.0;
/// Height of a raw `z` of `u16::MAX` in an input position, in metres.
pub const INPUT_Z_MAX: f32 = 1000.0;
/// Bytes of the record mask.
const MASK_LEN: usize = 3;
/// The mask bits with a fixed field (0 to 8).
const FIXED_BITS: u32 = 9;
/// Head step 15: most pairs.
const MAX_HEAD_PAIRS: u64 = 16;
/// Most elements in one element list (`0x2000000`).
const MAX_ELEMENTS: u64 = 0x200_0000;
/// Longest string in the bit 8 body (`FUN_14087a3d0`).
const MAX_STRING: u64 = 0x2_FFFF;
/// The tag of the group after the position that ends the group at once.
pub const AFTER_POSITION_END: u8 = 3;
/// Bytes of the group after the position, after its tag: a `u8`, two `f32`, four `u16`.
pub const AFTER_POSITION_LEN: usize = 17;
/// Raw bytes before the `u64` of the row 3 id.
const ROW_3_RAW_LEN: usize = 16;
/// Bytes of the row 5 block (`FUN_1415acf00`).
const ROW_5_BLOCK_LEN: usize = 32;
/// Bytes of row 6.
const ROW_6_LEN: usize = 8;
/// Scaled bytes after the slots (`FUN_142a15ae0`, four calls).
const SLOT_BYTES: usize = 4;
/// Bytes of one element of the three element lists (`FUN_142a1a310`, `FUN_142a1a0d0`,
/// `FUN_142a19e60`).
pub const ELEMENT_LENS: [usize; 3] = [104, 192, 96];
/// Binary16 values of row 11.
const ROW_11_VALUES: usize = 3;
/// The emote id of row 15 that names no emote (a full record carries it).
const NO_EMOTE: u32 = 0;
/// The cursor of the rows after bit 8.
const FIRST_CURSOR: u32 = 9;
/// The cursor after row 2.
const ROW_2_CURSOR: u32 = 10;
/// Prefix bits that turn rows on.
const PREFIX_ROW_1: u32 = 0;
const PREFIX_ROW_2: u32 = 11;
const PREFIX_ROW_3: u32 = 8;
const PREFIX_ROW_6: u32 = 14;
const PREFIX_ROW_10: u32 = 15;
const PREFIX_ROW_12: u32 = 16;
const PREFIX_ROW_13: u32 = 18;
const PREFIX_ROW_16: u32 = 0;
/// Mask bits of the fixed fields.
const BIT_0: u32 = 0;
const BIT_1: u32 = 1;
const BIT_2: u32 = 2;
const BIT_3: u32 = 3;
const BIT_4: u32 = 4;
const BIT_5: u32 = 5;
const BIT_6: u32 = 6;
const BIT_7: u32 = 7;
const BIT_8: u32 = 8;
/// The client's input rate, records a second. Observed: the local step `FUN_14486d870` sets the
/// rate `0x1e` (30), or `0x14` (20) while the server throttles the input
/// (`ActionListComponentServerFacet_SetInputsThrottled`), and adds 1 to the record counter
/// (`+0x1622`) once a step.
pub const INPUT_RATE_HZ: u32 = 30;
/// The frame time of one record at [`INPUT_RATE_HZ`], s. Observed: bit 5 of the newest record
/// was `0x3d088889` (1/30 as `f32`) in 315,182 of the 366,519 inputs of the five retail captures
/// (module text), `0x3d4ccccd` (0.05 s, the throttled rate) in 49,244, absent in 2,093.
pub const INPUT_FRAME_S: f32 = 1.0 / INPUT_RATE_HZ as f32;
/// Most records in one input. Observed: no retail input of the five captures held more.
pub const MAX_HISTORY_RECORDS: usize = 5;
/// Row 14 (a `u8`, meaning Unknown) of the newest retail record. Observed: 1 in all 364,426
/// newest records of the five retail captures that held row 14; 2,093 held no row 14 (as many
/// as held no frame time).
pub const ROW_14_VALUE: u8 = 1;

/// A position in an input record: big-endian `f32` world x and y, and a `u16` height from
/// [`INPUT_Z_MIN`] to [`INPUT_Z_MAX`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputPosition {
    /// East, in metres.
    pub x: f32,
    /// North, in metres.
    pub y: f32,
    /// Height, from [`INPUT_Z_MIN`] (0) to [`INPUT_Z_MAX`] (`u16::MAX`).
    pub z_raw: u16,
}

impl InputPosition {
    /// A position from metres; the height is clamped to the encoded range. `None` when a value
    /// is not finite.
    pub fn from_metres(x: f32, y: f32, z: f32) -> Option<Self> {
        if !(x.is_finite() && y.is_finite() && z.is_finite()) {
            return None;
        }
        Some(Self {
            x,
            y,
            z_raw: height_to_raw(z, INPUT_Z_MIN, INPUT_Z_MAX),
        })
    }

    /// The height in metres.
    pub fn z(&self) -> f32 {
        height_from_raw(self.z_raw, INPUT_Z_MIN, INPUT_Z_MAX)
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, MessageError> {
        Ok(Self {
            x: reader.f32()?,
            y: reader.f32()?,
            z_raw: reader.u16()?,
        })
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.f32(self.x).f32(self.y).u16(self.z_raw);
    }
}

/// Head step 9 (`FUN_1461ac530`): a flag, a prefix-coded integer when the flag is 1, a `u64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeadStep9 {
    /// The integer after a flag of 1.
    pub prefixed: Option<u64>,
    /// The big-endian `u64` at the end.
    pub u64_at_end: u64,
}

/// The fixed head (`FUN_142a2e6b0`), steps numbered as in the replication note.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InputHead {
    /// Steps 1 to 4.
    pub bytes_1_to_4: [u8; 4],
    /// Step 5, a wide prefix-coded integer.
    pub step_5: u64,
    /// Steps 6 and 7.
    pub steps_6_7: [u64; 2],
    /// Step 8.
    pub step_8: u8,
    /// Step 9.
    pub step_9: HeadStep9,
    /// Step 10.
    pub step_10: u8,
    /// Steps 11 to 13.
    pub steps_11_to_13: [u64; 3],
    /// Step 14.
    pub step_14: u8,
    /// Step 15: at most 16 pairs.
    pub step_15_pairs: Vec<[u64; 2]>,
    /// Step 15: the two integers after the pairs.
    pub step_15_tail: [u64; 2],
    /// Steps 16 and 17.
    pub steps_16_17: [u64; 2],
}

/// The slots after mask bit 4 (`FUN_142a2ea20`): a count, the packed values, four scaled bytes.
/// Its default holds no slot and both sticks at rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputSlots {
    /// Slots.
    pub count: u8,
    /// One wide integer per two slots, then one narrow integer for an odd last slot.
    pub values: Vec<u64>,
    /// The four scaled bytes: the left stick's right and forward, then the right stick's
    /// ([`InputRecord::left_stick`]).
    pub bytes: [u8; SLOT_BYTES],
}

impl Default for InputSlots {
    fn default() -> Self {
        Self {
            count: 0,
            values: Vec::new(),
            bytes: NEUTRAL_SLOT_BYTES,
        }
    }
}

impl InputSlots {
    /// The action slots of a client record with no input on and both sticks at rest.
    pub(crate) fn no_action() -> Self {
        Self {
            count: ACTION_SLOTS,
            values: vec![0; usize::from(ACTION_SLOTS).div_ceil(2)],
            bytes: NEUTRAL_SLOT_BYTES,
        }
    }

    /// Turns on input number `number` ([`InputRecord::input_on`]); a number past the slots stays
    /// off.
    pub fn set_input(&mut self, number: u32) {
        let value = (number / INPUT_BITS_PER_VALUE) as usize;
        if let Some(slot) = self.values.get_mut(value) {
            *slot |= 1 << (number % INPUT_BITS_PER_VALUE);
        }
    }

    /// Turns off input number `number` ([`InputRecord::input_on`]).
    pub fn clear_input(&mut self, number: u32) {
        let value = (number / INPUT_BITS_PER_VALUE) as usize;
        if let Some(slot) = self.values.get_mut(value) {
            *slot &= !(1 << (number % INPUT_BITS_PER_VALUE));
        }
    }

    /// Puts the left stick at `axes` (right, forward; -1 to 1) in the scaled bytes, by the
    /// client's own scaling ([`STICK_SCALE`]); the cast saturates at 0 and 255.
    pub(crate) fn set_left_stick(&mut self, axes: [f32; 2]) {
        for (index, axis) in LEFT_STICK_BYTES.into_iter().zip(axes) {
            self.bytes[index] = ((axis + 1.0) * STICK_SCALE) as u8;
        }
    }
}

/// Mask bit 8 (`FUN_1435ebc30`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bit8 {
    /// Flag 0.
    Empty,
    /// Flag 1: the long body, as raw bytes.
    Body(Vec<u8>),
}

/// The interaction kind of a gather.
pub const GATHER_KIND: u8 = 14;
/// The interaction kind of a camp build (`InteractionUIActions` `ApplyAllResources`).
pub const APPLY_ALL_RESOURCES_KIND: u8 = 16;
/// The interaction kind of a water gather (`InteractionUIActions` `GatherWaterResource`; retail
/// `Hive_Dye`: two requests, their gatherable CRC 0).
pub const WATER_GATHER_KIND: u8 = 15;
/// The interaction kind of a loot bag (retail 2026-09-18: the bag of a killed boar and the
/// tutorial's beach bag).
pub const LOOT_KIND: u8 = 28;
/// The interaction kind of a crafting station (beach-quests note: Urda's Campfire).
pub const CRAFTING_STATION_KIND: u8 = 20;
/// The interaction kind of a talk to an NPC (beach-quests note: Aelstrom and Urda).
pub const TALK_KIND: u8 = 63;
/// The interaction kind of a town project board (retail board capture 2026-06-13: name
/// `@ui_territory_board_town_project`).
pub const TOWN_BOARD_KIND: u8 = 51;
/// The interaction name of a town project board (the same retail capture). A faction
/// representative's board has the same kind and the representative's NPC name.
pub const TOWN_BOARD_NAME: &[u8] = b"@ui_territory_board_town_project";
/// The interaction kind of a revive of a downed player (the client's `InteractionUIActions`
/// value 30, `RevivePlayer`, registered by `FUN_1435eaa20`).
pub const REVIVE_PLAYER_KIND: u8 = 30;
/// The interaction kind of a trigger object (`InteractionUIActions` value 33, `Trigger`).
pub const TRIGGER_KIND: u8 = 33;
/// The interaction kind of the menu of an instance entrance (`InteractionUIActions` value 71,
/// `OpenDungeonMenu`).
pub const OPEN_DUNGEON_MENU_KIND: u8 = 71;
/// The interaction kind of the entry at an instance entrance (`InteractionUIActions` value 72,
/// `EnterDungeon`): it activates the entrance's game mode.
pub const ENTER_DUNGEON_KIND: u8 = 72;
/// The interaction kind of the exit of a dungeon (`InteractionUIActions` value 74,
/// `ExitDungeon`).
pub const EXIT_DUNGEON_KIND: u8 = 74;
/// The interaction kind of an object that plays a cinematic video (`InteractionUIActions` value
/// 81, `PlayCinematicVideo`; retail `99B_MSQ_02_meetgalahad`: the Galahad journal, answered with
/// 3743 status 1, then the client's 2473 after the video).
pub const PLAY_CINEMATIC_VIDEO_KIND: u8 = 81;
/// The interaction kind of an object the player lies, sits or pets on (`InteractionUIActions`
/// value 64, `PlayInteractionAnimation`; retail `sitting_and_lying_down`: a chair's request at
/// 15.14 s, answered with 3743 kind 64 status 1 at 15.73 s; `20261008-195114-465`: a pig's at
/// 2801.36 s).
pub const PLAY_INTERACTION_ANIMATION_KIND: u8 = 64;
/// The interaction kind of a lore note the player reads (retail 2026-09-18: Kubikiri's
/// Occupation and La Rousette's Manifest on the start beach).
pub const LORE_KIND: u8 = 47;
/// The interaction kind of a lore note the player adds to the journal without the reading view
/// (`InteractionUIActions` value 50, `AddToJournal`, the T key). Retail answers it as
/// [`LORE_KIND`]: 3743 status 1 with the title, the `Lore_unlock_` achievement and its game
/// event (175 of 175 requests in 53 retail ledgers).
pub const ADD_TO_JOURNAL_KIND: u8 = 50;
/// The interaction kind of a town's war board (retail `sign_up_for_invasion` 26.047 s, name
/// `@ui_territory_board_war`).
pub const WAR_BOARD_KIND: u8 = 61;
/// The interaction name of a war board (the same retail capture).
pub const WAR_BOARD_NAME: &[u8] = b"@ui_territory_board_war";
/// Where a gather's body holds the CRC-32 of its gatherable (after the kind, the kind and the
/// facet entity again).
const GATHERABLE_AT: usize = 42;
/// Bytes of a CRC-32.
const CRC_LEN: usize = 4;
/// Where a bit-8 body holds the wide prefix-coded length of the object's name, which follows it
/// (retail 2026-09-18: `@KubikirisBurden_Title_01_01` for a lore note, `@01_Grace` for a talk,
/// empty for a gather).
const NAME_LENGTH_AT: usize = 60;

/// The start of a bit-8 body: the object the client uses (ftue-static-entities note, section 5).
/// The client sends it in the first record of every input until the interaction ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionRequest {
    /// The entity id of the object.
    pub target: [u8; RAW_ID_LEN],
    /// Its facet entity.
    pub target_entity: u64,
    /// The interaction id (the server's answer and the client's cancel carry it).
    pub interaction: u64,
    /// The interaction kind ([`GATHER_KIND`], [`LOOT_KIND`], ...).
    pub kind: u8,
    /// A gather's gatherable: the CRC-32 of its lowercase `GatherableID` (gather note: retail
    /// flint `a417137f` = `SingleStone`).
    pub gatherable: Option<u32>,
}

/// The fields of a bit-8 body that the client fills by the kind of its interaction, not from
/// the object (retail, every type 1589 body of the own and open-world ledgers: 4,964 gathers,
/// 2 water gathers, 165 crafting stations, 1,767 loot bags, 115 revives, 46 triggers, 199 lore
/// notes, 45 town boards, 2,552 talks, 97 dungeon exits).
#[derive(Debug, Clone, Copy, PartialEq)]
struct KindShape {
    /// Whether the body names the kind a second time (step 5) and sets the flag of step 10.
    /// Observed: the two go together; both are clear on every dungeon exit and on 29 of the
    /// 46 triggers, set on every other body. Their meaning is Unknown.
    names_kind: bool,
    /// The `f32` of step 15 (Observed: 3.0 on every revive, 0.5 on every dungeon exit, 0.0 on
    /// every body of the other kinds here). Its meaning is Unknown.
    step_15: f32,
    /// The `u32` after the first five bytes of steps 19 to 25. Observed: one value per kind on
    /// 4,964 of 4,964 gathers, 157 of 165 crafting stations, 1,743 of 1,767 loot bags and every
    /// body of the other kinds here. It is the CRC-32 of a lowercase action name where one is
    /// known: `openconversation` (talk), `readlore` (lore), `exitdungeon` (dungeon exit).
    action_crc: u32,
}

/// The shape of a kind not in [`KIND_SHAPES`]: the kind named twice, a zero step 15 and a zero
/// action CRC. Inferred: such a kind has no one retail shape (the 46 triggers show three step 15
/// values and seven action CRCs, one per object) or no name in this crate.
const DEFAULT_SHAPE: KindShape = KindShape {
    names_kind: true,
    step_15: 0.0,
    action_crc: 0,
};

/// The retail shape of each kind with one shape in the captures (see [`KindShape`]).
const KIND_SHAPES: [(u8, KindShape); 10] = [
    (
        GATHER_KIND,
        KindShape {
            action_crc: 0xa6e4_c280,
            ..DEFAULT_SHAPE
        },
    ),
    (
        WATER_GATHER_KIND,
        KindShape {
            action_crc: 0xa973_ea31,
            ..DEFAULT_SHAPE
        },
    ),
    (
        CRAFTING_STATION_KIND,
        KindShape {
            action_crc: 0xb09a_0ccc,
            ..DEFAULT_SHAPE
        },
    ),
    (
        LOOT_KIND,
        KindShape {
            action_crc: 0xe9fb_092e,
            ..DEFAULT_SHAPE
        },
    ),
    (
        REVIVE_PLAYER_KIND,
        KindShape {
            step_15: 3.0,
            action_crc: 0x813f_c3ce,
            ..DEFAULT_SHAPE
        },
    ),
    (
        LORE_KIND,
        KindShape {
            action_crc: 0xef69_6db1,
            ..DEFAULT_SHAPE
        },
    ),
    (
        TOWN_BOARD_KIND,
        KindShape {
            action_crc: 0xd183_d760,
            ..DEFAULT_SHAPE
        },
    ),
    (
        WAR_BOARD_KIND,
        KindShape {
            action_crc: 0x4070_6885,
            ..DEFAULT_SHAPE
        },
    ),
    (
        TALK_KIND,
        KindShape {
            action_crc: 0x507c_ac68,
            ..DEFAULT_SHAPE
        },
    ),
    (
        EXIT_DUNGEON_KIND,
        KindShape {
            names_kind: false,
            step_15: 0.5,
            action_crc: 0xd5d6_2681,
        },
    ),
];

/// The second kind (step 5) of a body that does not name its kind twice (Observed: every
/// dungeon exit and 29 of 46 triggers).
const NO_SECOND_KIND: u8 = 0;
/// Bytes of steps 19 to 25 before the action CRC: a `u32` and a `u8`.
const LONG_COUNTERS_BEFORE_ACTION: usize = 5;
/// Bytes of steps 19 to 25 after the action CRC: four `u32`.
const LONG_COUNTERS_AFTER_ACTION: usize = 16;
/// Bytes of step 33 (after its string) and step 34 before their last `u32`: a `u32`, a `u64`.
const LONG_TAIL_BEFORE_ECHO: usize = 12;

impl KindShape {
    /// The shape the client writes for `kind`.
    fn of(kind: u8) -> Self {
        KIND_SHAPES
            .iter()
            .find(|(shaped, _)| *shaped == kind)
            .map_or(DEFAULT_SHAPE, |(_, shape)| *shape)
    }
}

impl Bit8 {
    /// The long body of interaction `request` with the object named `name` (the talk name like
    /// `@01_Grace`, the lore title, a loot bag's `@ui_loot`; empty for an object with none),
    /// laid out as the retail requests are (see [`KindShape`] for the fields the kind sets):
    ///
    /// - the object, its facet entity, the interaction id and the kind (the request);
    /// - the kind again, then the facet entity again. Observed: a gather's second entity is
    ///   its facet entity (4,848 of 4,964); the other kinds write an entity id close to it
    ///   that the request does not hold. Inferred: the facet entity for every kind; the
    ///   server does not read it;
    /// - the gatherable CRC (step 7), written again as the last `u32` of step 34 (Observed on
    ///   the retail gathers); 0 for a request without one (Observed on the other kinds but
    ///   the crafting stations, whose `u32` here has an Unknown source);
    /// - an empty step 8 string and zero steps 8 and 9, the step 10 flag, the name (step 11),
    ///   empty steps 12 to 14, no vectors, zero counters but the action CRC, and empty or zero
    ///   steps 26 to 35. Observed on most retail bodies; the set values have an Unknown
    ///   meaning, for example other counters of steps 19 to 25 on 1,913 of 4,964 gathers, the
    ///   last `u32` of step 34 (`ef5b4fe0`) on 1,440 of 2,552 talks, a step 29 string on 93
    ///   gathers.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::CountTooLarge`] when `name` is longer than the decoder's longest
    /// string (`MAX_STRING`).
    pub fn of_interaction(request: InteractionRequest, name: &[u8]) -> Result<Self, MessageError> {
        const EMPTY: u64 = 0;
        let name_len = u64::try_from(name.len()).unwrap_or(u64::MAX);
        if name_len > MAX_STRING {
            return Err(MessageError::CountTooLarge {
                count: name_len,
                limit: MAX_STRING,
            });
        }
        let shape = KindShape::of(request.kind);
        let gatherable = request.gatherable.unwrap_or_default();
        let second_kind = if shape.names_kind {
            request.kind
        } else {
            NO_SECOND_KIND
        };
        let mut writer = Writer::new();
        writer
            .bytes(&request.target)
            .u64(request.target_entity)
            .u64(request.interaction)
            .u8(request.kind)
            .u8(second_kind)
            .u64(request.target_entity)
            .u32(gatherable)
            .prefixed(EMPTY)?
            .bytes(&[0; LONG_AFTER_NAME_LEN])
            .boolean(shape.names_kind)
            .prefixed(name_len)?
            .bytes(name);
        for _ in 1..LONG_STRINGS_11_TO_14 {
            writer.prefixed(EMPTY)?;
        }
        writer
            .f32(shape.step_15)
            .boolean(false)
            .boolean(false)
            .bytes(&[0; LONG_COUNTERS_BEFORE_ACTION])
            .u32(shape.action_crc)
            .bytes(&[0; LONG_COUNTERS_AFTER_ACTION])
            .prefixed(EMPTY)?
            .u32(0)
            .prefixed(EMPTY)?
            .prefixed(EMPTY)?
            .bytes(&[0; LONG_STEPS_30_31_LEN])
            .boolean(false)
            .u32(0)
            .prefixed(EMPTY)?
            .bytes(&[0; LONG_TAIL_BEFORE_ECHO])
            .u32(gatherable)
            .boolean(false);
        Ok(Self::Body(writer.finish()))
    }

    /// The body of a gather of the object `target` (facet entity `target_entity`) of gatherable
    /// `gatherable` (CRC-32 of its lowercase `GatherableID`), interaction `interaction`, with
    /// no name ([`Bit8::of_interaction`]; retail flint request, gather note, newchar 739603).
    pub fn gather(
        target: [u8; RAW_ID_LEN],
        target_entity: u64,
        interaction: u64,
        gatherable: u32,
    ) -> Result<Self, MessageError> {
        Self::of_interaction(
            InteractionRequest {
                target,
                target_entity,
                interaction,
                kind: GATHER_KIND,
                gatherable: Some(gatherable),
            },
            &[],
        )
    }

    /// The interaction of a body; `None` for an empty one or a body too short.
    pub fn interaction(&self) -> Option<InteractionRequest> {
        let Self::Body(body) = self else {
            return None;
        };
        let mut reader = Reader::new(body);
        let target = reader.raw_id().ok()?;
        let target_entity = reader.u64().ok()?;
        let interaction = reader.u64().ok()?;
        let kind = reader.u8().ok()?;
        let gatherable = (kind == GATHER_KIND)
            .then(|| body.get(GATHERABLE_AT..GATHERABLE_AT + CRC_LEN))
            .flatten()
            .and_then(|bytes| <[u8; CRC_LEN]>::try_from(bytes).ok())
            .map(u32::from_be_bytes);
        Some(InteractionRequest {
            target,
            target_entity,
            interaction,
            kind,
            gatherable,
        })
    }

    /// The name of the object of the interaction of a body; `None` for an empty one or a body
    /// too short.
    pub fn interaction_name(&self) -> Option<Vec<u8>> {
        let Self::Body(body) = self else {
            return None;
        };
        let mut reader = Reader::new(body.get(NAME_LENGTH_AT..)?);
        let length = usize::try_from(reader.wide_prefixed().ok()?).ok()?;
        reader.bytes(length).ok().map(<[u8]>::to_vec)
    }

    /// The item and the action of a body's steps 19 to 25 (after the name, steps 12 to 14,
    /// the `f32` of step 15 and two flags): `None` for an empty body or one too short.
    ///
    /// Observed (`opr_match_4` 724.499 s, interaction kind 53 `InteractWithItemCost` on a
    /// summoning circle): the item CRC `e861084d` (`or_summonstonebear`), the count 1 and the
    /// action CRC `2b339e09` (`addsummoningstonebear`); the kind 76 request before it names the
    /// same item, count 0 and the action `6e652796` (`addsummoningstone`).
    pub fn interaction_action(&self) -> Option<InteractionAction> {
        let Self::Body(body) = self else {
            return None;
        };
        let mut reader = Reader::new(body.get(NAME_LENGTH_AT..)?);
        for _ in 0..LONG_STRINGS_11_TO_14 {
            let length = usize::try_from(reader.wide_prefixed().ok()?).ok()?;
            reader.bytes(length).ok()?;
        }
        reader.f32().ok()?;
        reader.u8().ok()?;
        reader.u8().ok()?;
        Some(InteractionAction {
            item: reader.u32().ok()?,
            count: reader.u8().ok()?,
            action: reader.u32().ok()?,
        })
    }
}

/// The item and the action a bit-8 body names ([`Bit8::interaction_action`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionAction {
    /// The CRC-32 of the lowercase item id.
    pub item: u32,
    /// The count beside it (Observed: 1 on a use of the item, 0 on the opening of the choice).
    pub count: u8,
    /// The CRC-32 of the lowercase action name.
    pub action: u32,
}

/// One record (`FUN_142a25d90`). `None` means the field is not in the record.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InputRecord {
    /// The 24-bit mask.
    pub mask: u32,
    /// The big-endian `u16` after the mask.
    pub u16_after_mask: u16,
    /// Bit 0: the record's prefix integer (wide form).
    pub bit_0: Option<u64>,
    /// Bit 1.
    pub bit_1: Option<u8>,
    /// Bit 2.
    pub bit_2: Option<bool>,
    /// Bit 3.
    pub bit_3: Option<u8>,
    /// Bit 4.
    pub bit_4: Option<u16>,
    /// The slots, always present.
    pub slots: InputSlots,
    /// Bit 5.
    pub bit_5: Option<f32>,
    /// Bit 6.
    pub bit_6: Option<[f32; 2]>,
    /// Bit 7: the position.
    pub bit_7: Option<InputPosition>,
    /// The group after the position (`FUN_14416eb00`): `None` for the end tag 3, else the tag and
    /// its 17 bytes.
    pub after_position: Option<(u8, [u8; AFTER_POSITION_LEN])>,
    /// Bit 8.
    pub bit_8: Option<Bit8>,
    /// Row 1: three integers (prefix bit 0).
    pub row_1: Option<[u64; 3]>,
    /// Row 2: a position (prefix bit 11, mask bit 9).
    pub row_2: Option<InputPosition>,
    /// Row 3: a position (prefix bit 8, cursor bit).
    pub row_3_position: Option<InputPosition>,
    /// Row 3: 16 raw bytes and a `u64` (prefix bit 8, next cursor bit).
    pub row_3_id: Option<([u8; ROW_3_RAW_LEN], u64)>,
    /// Row 4: the gate byte (cursor bit).
    pub row_4: Option<u8>,
    /// Row 5: a position (gate byte not 0, cursor bit).
    pub row_5_position: Option<InputPosition>,
    /// Row 5: the 32-byte block (gate byte not 0, next cursor bit).
    pub row_5_block: Option<[u8; ROW_5_BLOCK_LEN]>,
    /// Row 6: 8 raw bytes (prefix bit 14, cursor bit).
    pub row_6: Option<[u8; ROW_6_LEN]>,
    /// Row 7: elements of 104 bytes, raw.
    pub elements_104: Vec<u8>,
    /// Row 8: elements of 192 bytes, raw.
    pub elements_192: Vec<u8>,
    /// Row 9: elements of 96 bytes, raw.
    pub elements_96: Vec<u8>,
    /// Row 10: a position (prefix bit 15, cursor bit).
    pub row_10: Option<InputPosition>,
    /// Row 11: three binary16 values (cursor bit).
    pub row_11: Option<[u16; ROW_11_VALUES]>,
    /// Row 12: a `u64` (prefix bit 16).
    pub row_12: Option<u64>,
    /// Row 13: a `u8` (prefix bit 18).
    pub row_13: Option<u8>,
    /// Row 14: a `u8` (cursor bit + 1).
    pub row_14: Option<u8>,
    /// Row 15: a `u32` (cursor bit + 2): the emote id ([`InputRecord::emote_id`]).
    pub row_15: Option<u32>,
    /// Row 16: a binary16 (prefix bit 0, cursor bit + 3).
    pub row_16: Option<u16>,
}

/// The whole message.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClientInputMsg {
    /// The first big-endian `u64`.
    pub component: u64,
    /// The second big-endian `u64`.
    pub u64_at_8: u64,
    /// The fixed head.
    pub head: InputHead,
    /// The records; at most 255 (a `u8` count).
    pub records: Vec<InputRecord>,
}

/// What a record leaves to the next one.
#[derive(Debug, Clone, Copy, Default)]
struct Carried {
    prefix: u64,
    gate: u8,
}

impl Carried {
    fn prefix_bit(self, bit: u32) -> bool {
        (self.prefix >> bit) & 1 == 1
    }
}

const fn mask_bit(mask: u32, bit: u32) -> bool {
    (mask >> bit) & 1 == 1
}

/// Which rows after bit 8 a record holds (`FUN_142a25d90`, the bit cursor): from its mask, its
/// prefix integer and the gate byte after row 4. `decode` reads by it and `encode` checks by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RowLayout {
    row_1: bool,
    row_2: bool,
    row_3_position: bool,
    row_3_id: bool,
    row_4: bool,
    row_5_position: bool,
    row_5_block: bool,
    row_6: bool,
    row_10: bool,
    row_11: bool,
    row_12: bool,
    row_13: bool,
    row_14: bool,
    row_15: bool,
    row_16: bool,
}

impl RowLayout {
    /// The rows of a record with `mask`, the prefix integer `prefix` and the gate byte `gate`
    /// that row 5 sees. Rows 1 to 4 do not depend on `gate`.
    fn new(mask: u32, prefix: u64, gate: u8) -> Self {
        let carried = Carried { prefix, gate };
        let bits = RowBits::new(carried);
        let on = |bit: Option<u32>| bit.is_some_and(|bit| mask_bit(mask, bit));
        Self {
            row_1: carried.prefix_bit(PREFIX_ROW_1),
            row_2: on(bits.row_2),
            row_3_position: on(bits.row_3_position),
            row_3_id: on(bits.row_3_id),
            row_4: on(Some(bits.row_4)),
            row_5_position: on(bits.row_5_position),
            row_5_block: on(bits.row_5_block),
            row_6: on(bits.row_6),
            row_10: on(bits.row_10),
            row_11: on(Some(bits.row_11)),
            row_12: carried.prefix_bit(PREFIX_ROW_12),
            row_13: carried.prefix_bit(PREFIX_ROW_13),
            row_14: on(Some(bits.row_14)),
            row_15: on(Some(bits.row_15)),
            row_16: on(bits.row_16),
        }
    }
}

/// The mask bit of each row after bit 8 that has one (`FUN_142a25d90`, the bit cursor), for a
/// record that sees the prefix integer and the gate byte `carried`; `None` for a row that the
/// prefix or the gate leaves out of the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RowBits {
    row_2: Option<u32>,
    row_3_position: Option<u32>,
    row_3_id: Option<u32>,
    row_4: u32,
    row_5_position: Option<u32>,
    row_5_block: Option<u32>,
    row_6: Option<u32>,
    row_10: Option<u32>,
    row_11: u32,
    row_14: u32,
    row_15: u32,
    row_16: Option<u32>,
}

impl RowBits {
    fn new(carried: Carried) -> Self {
        let mut bits = Self::default();
        let mut cursor = FIRST_CURSOR;
        if carried.prefix_bit(PREFIX_ROW_2) {
            bits.row_2 = Some(FIRST_CURSOR);
            cursor = ROW_2_CURSOR;
        }
        if carried.prefix_bit(PREFIX_ROW_3) {
            bits.row_3_position = Some(cursor);
            bits.row_3_id = Some(cursor + 1);
            cursor += 2;
        }
        bits.row_4 = cursor;
        cursor += 1;
        if carried.gate != 0 {
            bits.row_5_position = Some(cursor);
            bits.row_5_block = Some(cursor + 1);
            cursor += 2;
        }
        if carried.prefix_bit(PREFIX_ROW_6) {
            bits.row_6 = Some(cursor);
            cursor += 1;
        }
        if carried.prefix_bit(PREFIX_ROW_10) {
            bits.row_10 = Some(cursor);
            cursor += 1;
        }
        bits.row_11 = cursor;
        bits.row_14 = cursor + 1;
        bits.row_15 = cursor + 2;
        bits.row_16 = carried.prefix_bit(PREFIX_ROW_16).then_some(cursor + 3);
        bits
    }
}

/// Which way the copy rule (module text) goes between a record and the record written before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyRule {
    /// A field the record leaves out takes the value of the record before: the reader's side.
    Fill,
    /// A field equal to that of the record before is left out: the writer's side.
    LeaveOut,
}

impl CopyRule {
    fn apply<T: PartialEq + Clone>(self, own: &mut Option<T>, before: &Option<T>) {
        match self {
            Self::Fill => {
                if own.is_none() {
                    own.clone_from(before);
                }
            }
            Self::LeaveOut => {
                if own.is_some() && own == before {
                    *own = None;
                }
            }
        }
    }
}

/// The slot value and its bit that are set while the player holds the dodge key. Live capture of
/// the tutorial: each press that started a roll cost the dodge stamina (45 on land, 50 in the
/// water) 33 ms later (xp-potion-exit note, section 5).
const DODGE_SLOT_VALUE: usize = 1;
const DODGE_SLOT_BIT: u32 = 3;
/// The input numbers of the quick slot keys 1 to 4 (`Use_Quickslot_1` to `Use_Quickslot_4`,
/// [`nw_formats::input_profile`]), each set in one record per press. Observed: the retail potion
/// press of `newchar-linux-2026-09-12` (516.87 s) set `Use_Quickslot_1` and the server used the
/// potion of quick slot 1 (xp-potion-exit note, section 2.1); the mount food press of
/// `9401_tutorialfood-Hungry-as-a-horse` (67.12 s) set `Use_Quickslot_3` and the server used the
/// food of quick slot 3 690 ms later.
pub const QUICK_SLOT_KEYS: [u32; 4] = [404, 117, 140, 513];
/// The slot value and bit of the attack key's release: set in one record only.
const ATTACK_RELEASE_VALUE: usize = 2;
const ATTACK_RELEASE_BIT: u32 = 31;
/// The slot value and bit set while the attack key is held (the packet catalog input 191, `primary
/// attack (held)`; fishing study, run 15: set from the record after each press until the
/// release in all 9 casts and 7 reels of `open-world/Fishing`).
const ATTACK_HELD_KEY: (usize, u32) = (2, 63);
/// The slot value and bit of a press of the fishing key (fishing study, run 15: in
/// `open-world/Fishing` each of its 4 presses took the pole out or put it away, 63 to 68 ms
/// later, with no other key).
const FISHING_TOGGLE_KEY: (usize, u32) = (4, 49);
/// The slot value and bit of a press of the bait window key (fishing study, run 15: each of the
/// 4 presses with the pole out opened or closed the bait window, the state `ApplyingBait` and
/// back).
const BAIT_WINDOW_KEY: (usize, u32) = (4, 9);
/// The slot value and bit of the forward navigation input (the action lists' `ForwardNav`, the
/// forward input of every move): set while the forward key is held and while the autorun is on.
/// Observed: in the newchar capture it is set in all 12,756 records with the forward key and in no
/// other; in the autorun capture (`brim_runtoggle_spam`) each press of the autorun key (value 1
/// bit 24) turned it on or off with no movement key held, and the own place moved forward at the
/// sprint speed while it was on. (The replication note read it as a run toggle.)
const FORWARD_NAV_KEY: (usize, u32) = (0, 14);
/// The slot values and bits of the presses of the first and second weapon keys: the inputs
/// `Use_MainHandSlot_1` (9) and `Use_MainHandSlot_2` (355) of the client's input profile (input
/// `n` is value `n / 64` bit `n % 64`; input note: the weapon in the hand changed 331 to 418 ms
/// after each). Observed, 400 retail ledgers: with the default keys a press of the second key set
/// input 355 together with input 205 (`dialogueOption2`, the same key) in 1,136 records; input
/// 355 came alone in 19 (a weapon key bound elsewhere) and input 205 alone in 8 (a dialogue
/// choice). Reading input 205 switched weapons at a dialogue choice and missed the swaps of a
/// player with other keys (live 2026-11-12: the server took the life staff while the client held
/// the void gauntlet).
const WEAPON_KEYS: [(usize, u32); 2] = [(0, 9), (5, 35)];
/// The slot value and bit of a press of the swap weapon key: input 563 (`swap_weapon`). Observed,
/// 1,195 retail ledgers: 537 presses, each in one record, each with input 218
/// (`quickslot-weaponSwap`, the same key) in the same record.
const SWAP_WEAPON_KEY: (usize, u32) = (8, 51);
/// The slot value and bit of the sheathe key (the packet catalog input 428, `sheathe`: input `n` is
/// value `n / 64` bit `n % 64`). Retail, 721 ledgers: with every weapon sheathed the server
/// drew the selected option 42 ms (median) after it, 106 of 109 presses.
const SHEATHE_KEY: (usize, u32) = (6, 44);
/// The slot value and bit of the summon mount key (the packet catalog input 26, `summon mount`).
/// Retail, 20 mount ledgers: each press got its 5747, 5937 or 5752 within 40 ms (Mount-quest
/// capture: 13 summons, 13 dismounts, 1 refusal); one record per press.
const SUMMON_MOUNT_KEY: (usize, u32) = (0, 26);
/// The slot values and bits of the movement keys (`playeractions_nav.actionlist` /
/// `playeractions_sprint.actionlist`: `ForwardNav`, `moveback`, `moveleft`, `moveright`;
/// `player-abilities.json` inputs 416 `moveforward`, 327 `moveback`, 288 `moveleft`, 540
/// `moveright`), set while the key is held. Earlier `(6, 5)` (`move_backward`) and `(4, 1)`
/// (`move_right`) stayed set for one extra tick after release (live 2026-12-04 `live-20261204g`
/// records 6423, 6581, 7848, 7942, 8766, 8858, 8875, 8957, 9141, 9270, 9350, 9409: every `D` and
/// `S` release lagged by one tick, and a same-tick `D -> A` reversal at record 9350 read
/// `right=0` and sent `Nav_Stop` while the client entered `Sprint_RightToLeft_180_Bow`).
const FORWARD_KEY: (usize, u32) = (6, 32);
const BACK_KEY: (usize, u32) = (5, 7);
const LEFT_KEY: (usize, u32) = (4, 32);
const RIGHT_KEY: (usize, u32) = (8, 28);
/// The slot values and bits of the jump key: input 391 (`jump`, set on the press record) and
/// input 411 (`jump_hold`, set on each held record that follows). Earlier `(1, 9)` (`sprint_hold`,
/// input 73) was only set from the second record on (live 2026-12-05 `live-20261205e`, 31 of 31
/// jump presses: `jump` (6, 7) fired on tick `T` when the client played `JumpV2_ForwardNav`, while
/// `sprint_hold` (1, 9) and `jump_hold` (6, 27) lagged by one tick to `T + 1`, causing a `Sprint`
/// `REPL` mid-wind-up that dropped jump air speed from `5.50` to `3.70 m/s`).
const JUMP_KEY: (usize, u32) = (6, 7);
const JUMP_HOLD_KEY: (usize, u32) = (6, 27);
/// The slot value and bit of a press of the walk toggle (movement study: set in one record per
/// press with value 4 bit 3; in the clean toggle captures each of the 20 presses while running
/// switched the speed between 5.5 and 3.25 m/s forward, 4.0 and 3.25 m/s back).
const WALK_TOGGLE_KEY: (usize, u32) = (4, 22);
/// The slot value and bit of a press of the crouch toggle by any device: input 543
/// (`crouch_toggle_virtual`). The client sets it in the record of each press of the keys'
/// toggle (input 277, `crouch_toggle`, `c`) and of the pad's (input 298, `crouch_toggle_pad`:
/// the left stick clicked with the left shoulder held, `defaultprofile.xml`). Observed: the
/// retail crouch press of the posture study (2026-09-20; `walk_running_crouch_prone_2` record
/// 902) holds 277 and 543; live 2026-11-20, each of 9 crouch presses held 543 with its device's
/// input (4 keys, 5 pad). Input 277 alone missed every pad press: other players saw no crouch.
/// Each press is one record; the crouch speeds follow it (2.50 m/s forward, the sprint action
/// list's `Crouch` `Speed` 2.5).
const CROUCH_TOGGLE_KEY: (usize, u32) = (8, 31);
/// The slot value and bit of a press of the prone toggle by any device: input 251
/// (`prone_toggle_virtual`), set with the keys' toggle (input 331, `prone_toggle`, `z`) and the
/// pad's (input 521, `prone_toggle_pad`: the left stick held with the left shoulder held).
/// Observed: the retail prone press of the posture study (record 1328) holds 331 and 251; live
/// 2026-11-20, each of 5 prone presses held 251 with its device's input (4 keys, 1 pad). Each
/// press is one record; after the first of each pair the own place went 1.23 to 1.26 m/s
/// forward, the sprint action list's `Prone` `Speed` 1.25.
const PRONE_TOGGLE_KEY: (usize, u32) = (3, 59);
/// The slot value and bit of the walk key, set while it is held (the packet catalog input 313,
/// `walk`; posture study: set in every record of the 4 slow periods of the
/// `walk_running_crouch_prone` captures and in no record of their running periods).
const WALK_KEY: (usize, u32) = (4, 57);
/// Slots of a client record (19 words of the action set, as 10 values).
const ACTION_SLOTS: u8 = 19;
/// A stick axis at rest in a scaled byte: the axis value 0 (Observed, every one of the
/// 52,552,599 retail input records of 1,194 ledgers, keyboard players all).
const STICK_AT_REST: u8 = 128;
/// The scale of a stick axis in its byte: the client writes `clamp((value + 1) x 128, 0, 255)`
/// (`FUN_142a29250`) and reads `byte / 128 - 1` (`FUN_142a16a80`).
const STICK_SCALE: f32 = 128.0;
/// The scaled bytes of the left stick: its right and its forward axis (the client's input
/// state +0xa8 and +0xac, the axis set `LeftAnalog` of `AnalogStickInput`, `FUN_142a25ab0`).
const LEFT_STICK_BYTES: [usize; 2] = [0, 1];
/// The neutral scaled bytes of a record: both sticks at rest.
const NEUTRAL_SLOT_BYTES: [u8; SLOT_BYTES] = [STICK_AT_REST; SLOT_BYTES];
/// Input bits in one slot value: an input number is its value x 64 + its bit.
const INPUT_BITS_PER_VALUE: u32 = u64::BITS;

impl InputRecord {
    fn slot_bit(&self, value: usize, bit: u32) -> bool {
        self.slots
            .values
            .get(value)
            .is_some_and(|slots| slots >> bit & 1 == 1)
    }

    /// Whether the player holds the block key in this record: its `block_depressed`
    /// ([`crate::client_keys::BLOCK_HELD_INPUT`]), never the aim key's `aim_draw`.
    pub fn block_held(&self) -> bool {
        self.input_on(crate::client_keys::BLOCK_HELD_INPUT)
    }

    /// Whether the player holds the aim key in this record: its `aim_draw`
    /// ([`crate::client_keys::AIM_HELD_INPUT`]), the draw of a weapon that aims.
    pub fn aim_held(&self) -> bool {
        self.input_on(crate::client_keys::AIM_HELD_INPUT)
    }

    /// Whether the player holds the dodge key in this record.
    pub fn dodging(&self) -> bool {
        self.slot_bit(DODGE_SLOT_VALUE, DODGE_SLOT_BIT)
    }

    /// The quick slot key (0 to 3) whose press this record holds ([`QUICK_SLOT_KEYS`]).
    pub fn quick_slot_key(&self) -> Option<usize> {
        QUICK_SLOT_KEYS
            .iter()
            .position(|number| self.input_on(*number))
    }

    /// The emote the player plays or asks for in this record: the CRC-32 of the emote's
    /// lowercase `UniqueTagID` (`javelindata_emotedefinitions`), from the chat command or the
    /// emote wheel, with keys or a pad; `None` (or 0) while it plays none. Observed (retail
    /// capture `Emotes`, 2026-10-30): in each of the 127 emote starts with input records (125
    /// emotes), row 15 held the id of the emote whose fragment played, from the record before
    /// the own layer went to the emote state, until the emote ended (a one-shot at its end, a
    /// loop at a move key); it held no other value.
    /// Observed (`NewWorld.exe` build 25810808): the record builder `FUN_142a24660` fills the
    /// emote id at `+0x474` of the record (context method 0x738), which `IsEmoteEnabled`
    /// (`FUN_142c5c4e0`) and the `PlayerEmoteController` activity (`FUN_142b495f0`) read.
    /// Inferred: row 15 carries that field (the values match the emote ids).
    pub fn emote_id(&self) -> Option<u32> {
        self.row_15.filter(|id| *id != NO_EMOTE)
    }

    /// Whether this record holds input number `number` (the place of its action name in the
    /// client's input actions, [`nw_formats::input_profile`]).
    pub fn input_on(&self, number: u32) -> bool {
        self.slot_bit(
            (number / INPUT_BITS_PER_VALUE) as usize,
            number % INPUT_BITS_PER_VALUE,
        )
    }

    /// The ability key (0, 1 or 2) pressed in this record ([`crate::ABILITY_KEYS`]).
    pub fn ability_key(&self) -> Option<usize> {
        crate::ABILITY_KEYS
            .iter()
            .position(|number| self.input_on(*number))
    }

    /// The ability key (0, 1 or 2) down in this record: pressed in it, or held from a press
    /// before it ([`crate::ABILITY_HOLD_KEYS`]).
    pub fn ability_key_down(&self) -> Option<usize> {
        self.ability_key().or_else(|| {
            crate::ABILITY_HOLD_KEYS
                .iter()
                .position(|number| self.input_on(*number))
        })
    }

    /// Whether the player pressed the attack key in this record: its `attack_primary`, which
    /// the press of each device sets in one record ([`crate::client_keys::ATTACK_PRESS_INPUT`]).
    pub fn attack_pressed(&self) -> bool {
        self.input_on(crate::client_keys::ATTACK_PRESS_INPUT)
    }

    /// Whether the player let go of the attack key in this record.
    pub fn attack_released(&self) -> bool {
        self.slot_bit(ATTACK_RELEASE_VALUE, ATTACK_RELEASE_BIT)
    }

    /// Whether the player holds the attack key in this record.
    pub fn attack_held(&self) -> bool {
        self.slot_bit(ATTACK_HELD_KEY.0, ATTACK_HELD_KEY.1)
    }

    /// The attack key's press, hold and release bits in this record.
    pub fn attack_key(&self) -> AttackKeyBits {
        AttackKeyBits {
            pressed: self.attack_pressed(),
            held: self.attack_held(),
            released: self.attack_released(),
        }
    }

    /// Whether the player pressed the fishing key in this record.
    pub fn fishing_toggle_pressed(&self) -> bool {
        self.slot_bit(FISHING_TOGGLE_KEY.0, FISHING_TOGGLE_KEY.1)
    }

    /// Whether the player pressed the bait window key in this record.
    pub fn bait_window_pressed(&self) -> bool {
        self.slot_bit(BAIT_WINDOW_KEY.0, BAIT_WINDOW_KEY.1)
    }

    /// The entity the player locked on in this record: the id of row 3 (lock-on note: retail
    /// sent it only while locked on a target).
    pub fn lock_target(&self) -> Option<u64> {
        entity_of_raw_id(&self.row_3_id?.0)
    }

    /// The slayer action the client starts in this record (row 1), when it starts one.
    pub fn slayer_input(&self) -> Option<SlayerInput> {
        let [sequence, states, second_sequence] = self.row_1?;
        (sequence != 0).then_some(SlayerInput {
            sequence,
            state: (states & STATE_MASK) as u16,
            second_state: ((states >> SECOND_STATE_SHIFT) & STATE_MASK) as u16,
            second_sequence,
        })
    }

    /// Whether the player pressed the swap weapon key in this record.
    pub fn weapon_swap_pressed(&self) -> bool {
        self.slot_bit(SWAP_WEAPON_KEY.0, SWAP_WEAPON_KEY.1)
    }

    /// The weapon key the player pressed in this record: 0 for the first, 1 for the second.
    pub fn weapon_key_pressed(&self) -> Option<u32> {
        (0_u32..)
            .zip(WEAPON_KEYS)
            .find(|(_, (value, bit))| self.slot_bit(*value, *bit))
            .map(|(key, _)| key)
    }

    /// The left stick of a game pad in this record: right and forward, each -1 to 1 (the
    /// client gives a pad's move as the stick, not as the move keys, and the stick's move
    /// replaces the keys' then: `FUN_142565c50`, the action lists' `AnalogInputOverride=
    /// "LeftAnalog"`); `None` at rest.
    pub fn left_stick(&self) -> Option<[f32; 2]> {
        let [right, forward] = LEFT_STICK_BYTES.map(|index| self.slots.bytes[index]);
        let axis = |byte: u8| f32::from(byte) / STICK_SCALE - 1.0;
        (right != STICK_AT_REST || forward != STICK_AT_REST).then(|| [axis(right), axis(forward)])
    }

    /// The movement keys the player holds in this record.
    pub fn move_keys(&self) -> MoveKeys {
        let held = |(value, bit): (usize, u32)| self.slot_bit(value, bit);
        MoveKeys {
            forward: held(FORWARD_KEY) || held(FORWARD_NAV_KEY),
            back: held(BACK_KEY),
            left: held(LEFT_KEY),
            right: held(RIGHT_KEY),
            jump: held(JUMP_KEY) || held(JUMP_HOLD_KEY),
        }
    }

    /// Whether the player presses the walk toggle in this record.
    pub fn walk_toggle_pressed(&self) -> bool {
        self.slot_bit(WALK_TOGGLE_KEY.0, WALK_TOGGLE_KEY.1)
    }

    /// Whether the player presses the crouch toggle in this record.
    pub fn crouch_toggle_pressed(&self) -> bool {
        self.slot_bit(CROUCH_TOGGLE_KEY.0, CROUCH_TOGGLE_KEY.1)
    }

    /// Whether the player presses the prone toggle in this record.
    pub fn prone_toggle_pressed(&self) -> bool {
        self.slot_bit(PRONE_TOGGLE_KEY.0, PRONE_TOGGLE_KEY.1)
    }

    /// Whether the player holds the walk key in this record.
    pub fn walk_held(&self) -> bool {
        self.slot_bit(WALK_KEY.0, WALK_KEY.1)
    }

    /// Whether the player presses the sheathe key in this record.
    pub fn sheathe_pressed(&self) -> bool {
        self.slot_bit(SHEATHE_KEY.0, SHEATHE_KEY.1)
    }

    /// Whether the player presses the summon mount key in this record: a summon, or a
    /// dismount while riding.
    pub fn summon_mount_pressed(&self) -> bool {
        self.slot_bit(SUMMON_MOUNT_KEY.0, SUMMON_MOUNT_KEY.1)
    }
}

/// The attack key's bits in one input record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttackKeyBits {
    /// The key's press.
    pub pressed: bool,
    /// The key is held.
    pub held: bool,
    /// The key's release.
    pub released: bool,
}

impl AttackKeyBits {
    /// Whether the key goes down in this record, `down` before it: its press, or the first
    /// record that holds it since its last release (a press record the server did not read).
    /// Live 2026-11-17: the press reader then read `musicnote_chord_1` (168), which a
    /// controller's trigger press does not set (94 releases and 5 presses of one controller
    /// player, no attack started); this hold rule read such a press one record late. The press
    /// reader now reads the input both devices set ([`InputRecord::attack_pressed`]).
    pub const fn goes_down(self, down: bool) -> bool {
        self.pressed || (self.held && !down)
    }

    /// Whether the key is down after this record, `down` before it: up after its release, down
    /// after its press or hold.
    pub const fn down_after(self, down: bool) -> bool {
        !self.released && (self.pressed || self.held || down)
    }

    /// Whether this record holds the key as the client's action lists test it: its
    /// `attack_primary` (the press) or its `attack_primary_hold` input is on
    /// (`Attack_Heavy_NotHeld` and `CanAttack_Light_LifeStaff` are both off). The hold input
    /// can go off while the button stays down (Observed, live 2026-12-03 00:23:47 UTC, a life
    /// staff: `fishing_primary_hold` was on in every record of a 39-record hold,
    /// `attack_primary_hold` in one of them).
    pub const fn held_now(self) -> bool {
        self.pressed || self.held
    }
}

/// The movement keys of one input record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MoveKeys {
    /// Forward.
    pub forward: bool,
    /// Back.
    pub back: bool,
    /// Left.
    pub left: bool,
    /// Right.
    pub right: bool,
    /// Jump.
    pub jump: bool,
}

/// A slayer action the client starts: row 1 of an input record (slayer note, 2026-09-18: in the
/// retail newchar capture, each of the 73 non-zero rows came back in the next own ALC state, its
/// sequence as child 15, its state as child 13, its second state plus one as child 16 and its
/// second sequence as child 18, started in the state numbered with the record's counter). The
/// server adds its own follow-ups and the movement states; the client sends only these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlayerInput {
    /// Row 1 value 0: the slayer sequence (`slayerSequenceId`).
    pub sequence: u64,
    /// Row 1 value 1, low 16 bits: the slayer state (`slayerStateId`).
    pub state: u16,
    /// Row 1 value 1, bits 16 to 31: the second slot's state, `0xffff` for none.
    pub second_state: u16,
    /// Row 1 value 2: the second slot's sequence, 0 for none.
    pub second_sequence: u64,
}

impl InputRecord {
    /// One frame record of a client, as the game client sends its newest record: the counter
    /// `counter` (one per frame), the frame time `frame_s` (bit 5), the view's yaw and pitch
    /// `view` (bit 6), the camera point `camera` (bit 7), the action slots of `controls` after
    /// the record `before` ([`ClientControls::slots_after`]), the record flags of its device
    /// (bit 0, the prefix integer: Observed in all 366,519 newest records of the five retail
    /// captures) and row 14 ([`ROW_14_VALUE`]). The mask names them.
    pub fn frame(
        counter: u16,
        frame_s: f32,
        view: [f32; 2],
        camera: InputPosition,
        controls: &ClientControls,
        before: &ClientControls,
    ) -> Self {
        let mut record = Self {
            bit_5: Some(frame_s),
            bit_6: Some(view),
            bit_7: Some(camera),
            row_14: Some(ROW_14_VALUE),
            ..Self::of_controls(counter, controls, before)
        };
        record.mask = record.mask_of_fields(Carried::default());
        record
    }

    /// Record `counter` of a client whose controls are `controls` after its record `before`,
    /// with no frame time, view or camera and no mask: the record flags of its device (bit 0,
    /// [`crate::InputDevice::record_flags`]) and its action slots
    /// ([`ClientControls::slots_after`]). [`Self::frame`] adds the rest of a newest record.
    pub fn of_controls(counter: u16, controls: &ClientControls, before: &ClientControls) -> Self {
        Self {
            u16_after_mask: counter,
            bit_0: Some(controls.device.record_flags()),
            slots: controls.slots_after(before),
            ..Self::default()
        }
    }

    /// The cleared record the client compares its first record with (module text): every field
    /// with a mask bit at zero or `false`. Observed: the left-out fields of first records held
    /// these values in later inputs of the same counter (bits 1 to 7, rows 4, 11, 14 and 15),
    /// and no first record of the five retail captures held a zero view; the other rows are
    /// Inferred alike. Bit 8 has none: 20,532 first records held it empty, and 118 that left it
    /// out held it empty in a later input (Unknown), so a first record keeps its bit 8.
    fn cleared() -> Self {
        let origin = InputPosition::from_metres(0.0, 0.0, 0.0);
        Self {
            bit_0: Some(0),
            bit_1: Some(0),
            bit_2: Some(false),
            bit_3: Some(0),
            bit_4: Some(0),
            bit_5: Some(0.0),
            bit_6: Some([0.0; 2]),
            bit_7: origin,
            row_2: origin,
            row_3_position: origin,
            row_3_id: Some(([0; ROW_3_RAW_LEN], 0)),
            row_4: Some(0),
            row_5_position: origin,
            row_5_block: Some([0; ROW_5_BLOCK_LEN]),
            row_6: Some([0; ROW_6_LEN]),
            row_10: origin,
            row_11: Some([0; ROW_11_VALUES]),
            row_14: Some(0),
            row_15: Some(0),
            row_16: Some(0),
            ..Self::default()
        }
    }

    /// Applies the copy rule `rule` (module text) between this record and `before`, the record
    /// written before it: to every field with a mask bit of its own.
    fn copy_fields(&mut self, before: &Self, rule: CopyRule) {
        rule.apply(&mut self.bit_0, &before.bit_0);
        rule.apply(&mut self.bit_1, &before.bit_1);
        rule.apply(&mut self.bit_2, &before.bit_2);
        rule.apply(&mut self.bit_3, &before.bit_3);
        rule.apply(&mut self.bit_4, &before.bit_4);
        rule.apply(&mut self.bit_5, &before.bit_5);
        rule.apply(&mut self.bit_6, &before.bit_6);
        rule.apply(&mut self.bit_7, &before.bit_7);
        rule.apply(&mut self.bit_8, &before.bit_8);
        rule.apply(&mut self.row_2, &before.row_2);
        rule.apply(&mut self.row_3_position, &before.row_3_position);
        rule.apply(&mut self.row_3_id, &before.row_3_id);
        rule.apply(&mut self.row_4, &before.row_4);
        rule.apply(&mut self.row_5_position, &before.row_5_position);
        rule.apply(&mut self.row_5_block, &before.row_5_block);
        rule.apply(&mut self.row_6, &before.row_6);
        rule.apply(&mut self.row_10, &before.row_10);
        rule.apply(&mut self.row_11, &before.row_11);
        rule.apply(&mut self.row_14, &before.row_14);
        rule.apply(&mut self.row_15, &before.row_15);
        rule.apply(&mut self.row_16, &before.row_16);
    }

    /// Which fixed fields (mask bits 0 to 8) the record holds.
    fn fixed_present(&self) -> [bool; FIXED_BITS as usize] {
        [
            self.bit_0.is_some(),
            self.bit_1.is_some(),
            self.bit_2.is_some(),
            self.bit_3.is_some(),
            self.bit_4.is_some(),
            self.bit_5.is_some(),
            self.bit_6.is_some(),
            self.bit_7.is_some(),
            self.bit_8.is_some(),
        ]
    }

    /// The mask of the fields this record holds after the records that left `carried`: the bit
    /// of each fixed field and the cursor bit of each row ([`RowBits`]). Its own prefix integer
    /// and gate byte replace the carried ones, as the reader takes them.
    fn mask_of_fields(&self, carried: Carried) -> u32 {
        let carried = Carried {
            prefix: self.bit_0.map_or(carried.prefix, low_prefix),
            gate: self.row_4.unwrap_or(carried.gate),
        };
        let bits = RowBits::new(carried);
        let fixed = (0..FIXED_BITS)
            .zip(self.fixed_present())
            .filter_map(|(bit, present)| present.then_some(bit));
        let rows = [
            (self.row_2.is_some(), bits.row_2),
            (self.row_3_position.is_some(), bits.row_3_position),
            (self.row_3_id.is_some(), bits.row_3_id),
            (self.row_4.is_some(), Some(bits.row_4)),
            (self.row_5_position.is_some(), bits.row_5_position),
            (self.row_5_block.is_some(), bits.row_5_block),
            (self.row_6.is_some(), bits.row_6),
            (self.row_10.is_some(), bits.row_10),
            (self.row_11.is_some(), Some(bits.row_11)),
            (self.row_14.is_some(), Some(bits.row_14)),
            (self.row_15.is_some(), Some(bits.row_15)),
            (self.row_16.is_some(), bits.row_16),
        ]
        .into_iter()
        .filter_map(|(present, bit)| bit.filter(|_| present));
        fixed.chain(rows).fold(0, |mask, bit| mask | 1 << bit)
    }
}

/// The part of a prefix integer the reader keeps: it tests the low 32 bits.
const fn low_prefix(prefix: u64) -> u64 {
    prefix & u32::MAX as u64
}

/// The low 16 bits of row 1 value 1: one slot's state.
const STATE_MASK: u64 = 0xffff;
/// Where the second slot's state starts in row 1 value 1.
const SECOND_STATE_SHIFT: u32 = 16;

impl ClientInputMsg {
    /// An input with an empty head and one record that holds only `position` (a camera point and
    /// no view): the live server moves nothing by it; a test build of the sim puts the body there.
    pub fn position(position: InputPosition) -> Self {
        Self {
            records: vec![InputRecord {
                mask: 1 << BIT_7,
                bit_7: Some(position),
                ..InputRecord::default()
            }],
            ..Self::default()
        }
    }

    /// A light attack of a keyboard player at `position`: the attack key's press in the record
    /// of counter `counter`, its release in the next, newest first, as the client sends them
    /// ([`ClientControls::slots_after`]).
    pub fn attack(position: InputPosition, counter: u16) -> Self {
        let rest = ClientControls::default();
        let attacking = rest.clone().with_keys(&[ClientKey::Attack]);
        let record = |counter, slots| InputRecord {
            mask: 1 << BIT_7,
            u16_after_mask: counter,
            bit_7: Some(position),
            slots,
            ..InputRecord::default()
        };
        Self {
            records: vec![
                record(counter.wrapping_add(1), rest.slots_after(&attacking)),
                record(counter, attacking.slots_after(&rest)),
            ],
            ..Self::default()
        }
    }

    /// The same input with the interaction `interaction` (bit 8) in its first record: the
    /// client sends its interaction in every input until the interaction ends.
    #[must_use]
    pub fn interacting(mut self, interaction: Bit8) -> Self {
        if let Some(record) = self.records.first_mut() {
            record.mask |= 1 << BIT_8;
            record.bit_8 = Some(interaction);
        }
        self
    }

    /// The same input with the view `view` (yaw and pitch, bit 6) in every record: the client
    /// looks that way.
    #[must_use]
    pub fn looking(mut self, view: [f32; 2]) -> Self {
        for record in &mut self.records {
            record.mask |= 1 << BIT_6;
            record.bit_6 = Some(view);
        }
        self
    }

    /// An input of the full records `records` (newest first, the counters falling by one), as
    /// the client writes it (the copy rule, module text): each record leaves out the fields
    /// equal to those of the record before it, the first record those equal to the cleared
    /// record's, and each mask names the fields left in. It holds at most
    /// [`MAX_HISTORY_RECORDS`] records: older ones are not sent.
    pub fn history(records: Vec<InputRecord>) -> Self {
        let mut written = Vec::with_capacity(records.len().min(MAX_HISTORY_RECORDS));
        let mut carried = Carried::default();
        let mut before = InputRecord::cleared();
        for full in records.into_iter().take(MAX_HISTORY_RECORDS) {
            let mut record = full.clone();
            record.copy_fields(&before, CopyRule::LeaveOut);
            record.mask = record.mask_of_fields(carried);
            if let Some(prefix) = record.bit_0 {
                carried.prefix = low_prefix(prefix);
            }
            if let Some(gate) = record.row_4 {
                carried.gate = gate;
            }
            written.push(record);
            before = full;
        }
        Self {
            records: written,
            ..Self::default()
        }
    }

    /// The records, newest first, each with the fields it leaves out taken from the record
    /// before it (the copy rule, module text): the values the client's own records held. The
    /// first record's left-out fields stay `None`; they hold the cleared record's values (zero
    /// or `false`). The masks stay those of the wire, so the records are for
    /// reading, not for [`BodyCodec::encode`].
    pub fn filled_records(&self) -> Vec<InputRecord> {
        let mut filled: Vec<InputRecord> = Vec::with_capacity(self.records.len());
        for record in &self.records {
            let mut record = record.clone();
            if let Some(newer) = filled.last() {
                record.copy_fields(newer, CopyRule::Fill);
            }
            filled.push(record);
        }
        filled
    }

    /// The newest position: that of the first record that has one. The client sends the newest
    /// record first (the counter after the mask falls by one per record in the live capture);
    /// the later records repeat older inputs.
    pub fn newest_position(&self) -> Option<InputPosition> {
        self.records.iter().find_map(|record| record.bit_7)
    }

    /// The newest position, the two view values (bit 6) and the counter (`u16` after the mask,
    /// the client's own clock: one record per frame step, input note: 34 ms apart, median) of the
    /// same record: the client's camera point, its yaw and pitch, and when it was. The counter is
    /// that record's, not the newest record's: 3% of retail inputs (762 of 23,932, newchar
    /// capture) have a newest record without a position, and timing their older position by the
    /// newer counter made the camera look still, then too fast (live 2026-09-18: the body
    /// estimate flipped by 1.87 m between two inputs and moves were refused).
    pub fn newest_view(&self) -> Option<(InputPosition, Option<[f32; 2]>, u16)> {
        self.records
            .iter()
            .find_map(|record| Some((record.bit_7?, record.bit_6, record.u16_after_mask)))
    }

    /// The interaction of the first record that carries one.
    pub fn interaction(&self) -> Option<InteractionRequest> {
        self.records
            .iter()
            .find_map(|record| record.bit_8.as_ref()?.interaction())
    }

    /// The object name of the interaction of [`ClientInputMsg::interaction`]; empty when its
    /// body is too short to name one.
    pub fn interaction_name(&self) -> Vec<u8> {
        self.records
            .iter()
            .find_map(|record| {
                let bit_8 = record.bit_8.as_ref()?;
                bit_8.interaction()?;
                Some(bit_8.interaction_name().unwrap_or_default())
            })
            .unwrap_or_default()
    }

    /// The item and the action of the interaction of [`ClientInputMsg::interaction`]
    /// ([`Bit8::interaction_action`]).
    pub fn interaction_action(&self) -> Option<InteractionAction> {
        self.records.iter().find_map(|record| {
            let bit_8 = record.bit_8.as_ref()?;
            bit_8.interaction()?;
            bit_8.interaction_action()
        })
    }
}

impl BodyCodec for ClientInputMsg {
    const TYPE_INDEX: u64 = RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX;

    fn encode(&self) -> Result<Vec<u8>, MessageError> {
        let mut writer = Writer::new();
        writer.u64(self.component).u64(self.u64_at_8);
        self.head.write(&mut writer)?;
        let count = u8::try_from(self.records.len()).map_err(|_| MessageError::CountTooLarge {
            count: u64::try_from(self.records.len()).unwrap_or(u64::MAX),
            limit: u64::from(u8::MAX),
        })?;
        writer.u8(count);
        let mut carried = Carried::default();
        for record in &self.records {
            record.write(&mut writer, &mut carried)?;
        }
        Ok(writer.finish())
    }

    fn decode(body: &[u8]) -> Result<Self, MessageError> {
        let mut reader = Reader::new(body);
        let component = reader.u64()?;
        let u64_at_8 = reader.u64()?;
        let head = InputHead::read(&mut reader)?;
        let count = reader.u8()?;
        let mut carried = Carried::default();
        let records = (0..count)
            .map(|_| InputRecord::read(&mut reader, &mut carried))
            .collect::<Result<Vec<_>, _>>()?;
        reader.finish()?;
        Ok(Self {
            component,
            u64_at_8,
            head,
            records,
        })
    }
}

impl InputHead {
    fn read(reader: &mut Reader<'_>) -> Result<Self, MessageError> {
        let bytes_1_to_4 = reader.array()?;
        let step_5 = reader.wide_prefixed()?;
        let steps_6_7 = [reader.prefixed()?, reader.prefixed()?];
        let step_8 = reader.u8()?;
        let prefixed = if reader.boolean()? {
            Some(reader.prefixed()?)
        } else {
            None
        };
        let step_9 = HeadStep9 {
            prefixed,
            u64_at_end: reader.u64()?,
        };
        let step_10 = reader.u8()?;
        let steps_11_to_13 = [reader.prefixed()?, reader.prefixed()?, reader.prefixed()?];
        let step_14 = reader.u8()?;
        let pairs = reader.prefixed()?;
        if pairs > MAX_HEAD_PAIRS {
            return Err(MessageError::CountTooLarge {
                count: pairs,
                limit: MAX_HEAD_PAIRS,
            });
        }
        let step_15_pairs = (0..pairs)
            .map(|_| Ok([reader.prefixed()?, reader.prefixed()?]))
            .collect::<Result<Vec<_>, MessageError>>()?;
        let step_15_tail = [reader.prefixed()?, reader.prefixed()?];
        let steps_16_17 = [reader.prefixed()?, reader.prefixed()?];
        Ok(Self {
            bytes_1_to_4,
            step_5,
            steps_6_7,
            step_8,
            step_9,
            step_10,
            steps_11_to_13,
            step_14,
            step_15_pairs,
            step_15_tail,
            steps_16_17,
        })
    }

    fn write(&self, writer: &mut Writer) -> Result<(), MessageError> {
        let pairs = u64::try_from(self.step_15_pairs.len()).unwrap_or(u64::MAX);
        if pairs > MAX_HEAD_PAIRS {
            return Err(MessageError::CountTooLarge {
                count: pairs,
                limit: MAX_HEAD_PAIRS,
            });
        }
        writer.bytes(&self.bytes_1_to_4).wide_prefixed(self.step_5);
        for value in self.steps_6_7 {
            writer.prefixed(value)?;
        }
        writer
            .u8(self.step_8)
            .boolean(self.step_9.prefixed.is_some());
        if let Some(value) = self.step_9.prefixed {
            writer.prefixed(value)?;
        }
        writer.u64(self.step_9.u64_at_end).u8(self.step_10);
        for value in self.steps_11_to_13 {
            writer.prefixed(value)?;
        }
        writer.u8(self.step_14).prefixed(pairs)?;
        for value in self.step_15_pairs.iter().flatten() {
            writer.prefixed(*value)?;
        }
        for value in self.step_15_tail.iter().chain(&self.steps_16_17) {
            writer.prefixed(*value)?;
        }
        Ok(())
    }
}

impl InputSlots {
    fn read(reader: &mut Reader<'_>) -> Result<Self, MessageError> {
        let count = reader.u8()?;
        let mut values = Vec::new();
        let mut left = count;
        while left > 0 {
            if left == 1 {
                values.push(reader.prefixed()?);
                left = 0;
            } else {
                values.push(reader.wide_prefixed()?);
                left -= 2;
            }
        }
        Ok(Self {
            count,
            values,
            bytes: reader.array()?,
        })
    }

    fn write(&self, writer: &mut Writer) -> Result<(), MessageError> {
        let expected = usize::from(self.count).div_ceil(2);
        if self.values.len() != expected {
            return Err(MessageError::LengthMismatch { field: "slots" });
        }
        writer.u8(self.count);
        let odd = self.count % 2 == 1;
        for (index, value) in self.values.iter().enumerate() {
            if odd && index + 1 == self.values.len() {
                writer.prefixed(*value)?;
            } else {
                writer.wide_prefixed(*value);
            }
        }
        writer.bytes(&self.bytes);
        Ok(())
    }
}

impl InputRecord {
    fn read(reader: &mut Reader<'_>, carried: &mut Carried) -> Result<Self, MessageError> {
        let mask_bytes: [u8; MASK_LEN] = reader.array()?;
        let mask = u32::from_le_bytes([mask_bytes[0], mask_bytes[1], mask_bytes[2], 0]);
        let bit = |n| mask_bit(mask, n);
        let mut record = Self {
            mask,
            u16_after_mask: reader.u16()?,
            ..Self::default()
        };
        if bit(BIT_0) {
            let prefix = reader.wide_prefixed()?;
            record.bit_0 = Some(prefix);
            carried.prefix = low_prefix(prefix);
        }
        record.bit_1 = bit(BIT_1).then(|| reader.u8()).transpose()?;
        record.bit_2 = bit(BIT_2).then(|| reader.boolean()).transpose()?;
        record.bit_3 = bit(BIT_3).then(|| reader.u8()).transpose()?;
        record.bit_4 = bit(BIT_4).then(|| reader.u16()).transpose()?;
        record.slots = InputSlots::read(reader)?;
        record.bit_5 = bit(BIT_5).then(|| reader.f32()).transpose()?;
        record.bit_6 = bit(BIT_6)
            .then(|| Ok::<_, MessageError>([reader.f32()?, reader.f32()?]))
            .transpose()?;
        record.bit_7 = read_position(reader, bit(BIT_7))?;
        let tag = reader.u8()?;
        if tag != AFTER_POSITION_END {
            record.after_position = Some((tag, reader.array()?));
        }
        if bit(BIT_8) {
            record.bit_8 = Some(if reader.boolean()? {
                Bit8::Body(read_long_body(reader)?.to_vec())
            } else {
                Bit8::Empty
            });
        }
        record.read_rows(reader, carried)?;
        Ok(record)
    }

    /// The rows after bit 8, as [`RowLayout`] gives them.
    fn read_rows(
        &mut self,
        reader: &mut Reader<'_>,
        carried: &mut Carried,
    ) -> Result<(), MessageError> {
        let first = RowLayout::new(self.mask, carried.prefix, carried.gate);
        if first.row_1 {
            self.row_1 = Some([reader.prefixed()?, reader.prefixed()?, reader.prefixed()?]);
        }
        self.row_2 = read_position(reader, first.row_2)?;
        self.row_3_position = read_position(reader, first.row_3_position)?;
        self.row_3_id = first
            .row_3_id
            .then(|| Ok::<_, MessageError>((reader.array()?, reader.u64()?)))
            .transpose()?;
        if first.row_4 {
            let gate = reader.u8()?;
            self.row_4 = Some(gate);
            carried.gate = gate;
        }
        let layout = RowLayout::new(self.mask, carried.prefix, carried.gate);
        self.row_5_position = read_position(reader, layout.row_5_position)?;
        self.row_5_block = layout.row_5_block.then(|| reader.array()).transpose()?;
        self.row_6 = layout.row_6.then(|| reader.array()).transpose()?;
        let [len_104, len_192, len_96] = ELEMENT_LENS;
        self.elements_104 = read_elements(reader, len_104)?;
        self.elements_192 = read_elements(reader, len_192)?;
        self.elements_96 = read_elements(reader, len_96)?;
        self.row_10 = read_position(reader, layout.row_10)?;
        self.row_11 = layout
            .row_11
            .then(|| Ok::<_, MessageError>([reader.u16()?, reader.u16()?, reader.u16()?]))
            .transpose()?;
        self.row_12 = layout.row_12.then(|| reader.u64()).transpose()?;
        self.row_13 = layout.row_13.then(|| reader.u8()).transpose()?;
        self.row_14 = layout.row_14.then(|| reader.u8()).transpose()?;
        self.row_15 = layout.row_15.then(|| reader.u32()).transpose()?;
        self.row_16 = layout.row_16.then(|| reader.u16()).transpose()?;
        Ok(())
    }

    /// The rows this record holds, in the shape of [`RowLayout`].
    fn present_rows(&self) -> RowLayout {
        RowLayout {
            row_1: self.row_1.is_some(),
            row_2: self.row_2.is_some(),
            row_3_position: self.row_3_position.is_some(),
            row_3_id: self.row_3_id.is_some(),
            row_4: self.row_4.is_some(),
            row_5_position: self.row_5_position.is_some(),
            row_5_block: self.row_5_block.is_some(),
            row_6: self.row_6.is_some(),
            row_10: self.row_10.is_some(),
            row_11: self.row_11.is_some(),
            row_12: self.row_12.is_some(),
            row_13: self.row_13.is_some(),
            row_14: self.row_14.is_some(),
            row_15: self.row_15.is_some(),
            row_16: self.row_16.is_some(),
        }
    }

    /// Writes the record after the records that left `carried`. Refuses a record whose fields
    /// do not match its mask, or whose rows are not the ones `decode` would read.
    fn write(&self, writer: &mut Writer, carried: &mut Carried) -> Result<(), MessageError> {
        self.check_mask()?;
        if let Some(prefix) = self.bit_0 {
            carried.prefix = low_prefix(prefix);
        }
        if let Some(gate) = self.row_4 {
            carried.gate = gate;
        }
        if self.present_rows() != RowLayout::new(self.mask, carried.prefix, carried.gate) {
            return Err(MessageError::RowsMismatch);
        }
        let mask_bytes = self.mask.to_le_bytes();
        writer
            .bytes(&mask_bytes[..MASK_LEN])
            .u16(self.u16_after_mask);
        if let Some(prefix) = self.bit_0 {
            writer.wide_prefixed(prefix);
        }
        if let Some(value) = self.bit_1 {
            writer.u8(value);
        }
        if let Some(value) = self.bit_2 {
            writer.boolean(value);
        }
        if let Some(value) = self.bit_3 {
            writer.u8(value);
        }
        if let Some(value) = self.bit_4 {
            writer.u16(value);
        }
        self.slots.write(writer)?;
        if let Some(value) = self.bit_5 {
            writer.f32(value);
        }
        if let Some([first, second]) = self.bit_6 {
            writer.f32(first).f32(second);
        }
        if let Some(position) = &self.bit_7 {
            position.write(writer);
        }
        match &self.after_position {
            None => {
                writer.u8(AFTER_POSITION_END);
            }
            Some((AFTER_POSITION_END, _)) => {
                return Err(MessageError::BadTag {
                    field: "after_position",
                    tag: AFTER_POSITION_END,
                });
            }
            Some((tag, bytes)) => {
                writer.u8(*tag).bytes(bytes);
            }
        }
        match &self.bit_8 {
            None => {}
            Some(Bit8::Empty) => {
                writer.boolean(false);
            }
            Some(Bit8::Body(body)) => {
                let mut check = Reader::new(body);
                read_long_body(&mut check)?;
                check.finish()?;
                writer.boolean(true).bytes(body);
            }
        }
        self.write_rows(writer)
    }

    fn write_rows(&self, writer: &mut Writer) -> Result<(), MessageError> {
        if let Some(values) = self.row_1 {
            for value in values {
                writer.prefixed(value)?;
            }
        }
        for position in [&self.row_2, &self.row_3_position].into_iter().flatten() {
            position.write(writer);
        }
        if let Some((raw, value)) = &self.row_3_id {
            writer.bytes(raw).u64(*value);
        }
        if let Some(gate) = self.row_4 {
            writer.u8(gate);
        }
        if let Some(position) = &self.row_5_position {
            position.write(writer);
        }
        if let Some(block) = &self.row_5_block {
            writer.bytes(block);
        }
        if let Some(raw) = &self.row_6 {
            writer.bytes(raw);
        }
        for (elements, len) in [&self.elements_104, &self.elements_192, &self.elements_96]
            .into_iter()
            .zip(ELEMENT_LENS)
        {
            write_elements(writer, elements, len)?;
        }
        if let Some(position) = &self.row_10 {
            position.write(writer);
        }
        if let Some(values) = self.row_11 {
            for value in values {
                writer.u16(value);
            }
        }
        if let Some(value) = self.row_12 {
            writer.u64(value);
        }
        for value in [self.row_13, self.row_14].into_iter().flatten() {
            writer.u8(value);
        }
        if let Some(value) = self.row_15 {
            writer.u32(value);
        }
        if let Some(value) = self.row_16 {
            writer.u16(value);
        }
        Ok(())
    }

    /// Each fixed field is present exactly when its mask bit is set.
    fn check_mask(&self) -> Result<(), MessageError> {
        let present = self.fixed_present();
        match (0..FIXED_BITS).find(|&bit| mask_bit(self.mask, bit) != present[bit as usize]) {
            Some(bit) => Err(MessageError::MaskMismatch {
                // `bit` is below 9.
                bit: bit as u8,
            }),
            None => Ok(()),
        }
    }
}

fn read_position(
    reader: &mut Reader<'_>,
    present: bool,
) -> Result<Option<InputPosition>, MessageError> {
    present.then(|| InputPosition::read(reader)).transpose()
}

fn read_elements(reader: &mut Reader<'_>, len: usize) -> Result<Vec<u8>, MessageError> {
    let count = reader.prefixed()?;
    if count > MAX_ELEMENTS {
        return Err(MessageError::CountTooLarge {
            count,
            limit: MAX_ELEMENTS,
        });
    }
    let total = usize::try_from(count)
        .ok()
        .and_then(|count| count.checked_mul(len))
        .ok_or(MessageError::CountTooLarge {
            count,
            limit: MAX_ELEMENTS,
        })?;
    Ok(reader.bytes(total)?.to_vec())
}

fn write_elements(writer: &mut Writer, elements: &[u8], len: usize) -> Result<(), MessageError> {
    if !elements.len().is_multiple_of(len) {
        return Err(MessageError::LengthMismatch { field: "elements" });
    }
    writer.prefixed(u64::try_from(elements.len() / len).unwrap_or(u64::MAX))?;
    writer.bytes(elements);
    Ok(())
}

/// A string of the bit 8 body (`FUN_14087a3d0`): a prefix-coded length and the bytes.
fn skip_string(reader: &mut Reader<'_>) -> Result<(), MessageError> {
    let len = reader.prefixed()?;
    if len > MAX_STRING {
        return Err(MessageError::CountTooLarge {
            count: len,
            limit: MAX_STRING,
        });
    }
    // `len` is at most `MAX_STRING`.
    reader.bytes(len as usize)?;
    Ok(())
}

/// Long body steps 1 to 7: 16 raw bytes, `u64`, `u64`, `u8`, `u8`, `u64`, `u32`.
const LONG_START_LEN: usize = 46;
/// Steps 8 (after its string) and 9: two `u32`, then an `f32`.
const LONG_AFTER_NAME_LEN: usize = 12;
/// Step 17: two groups of three `f32`, when step 16 is 1.
const LONG_VECTORS_LEN: usize = 24;
/// Steps 19 to 25: a `u32`, a `u8`, five `u32`.
const LONG_COUNTERS_LEN: usize = LONG_COUNTERS_BEFORE_ACTION + CRC_LEN + LONG_COUNTERS_AFTER_ACTION;
/// Steps 30 and 31: a `u32` and a `u8`.
const LONG_STEPS_30_31_LEN: usize = 5;
/// Step 33 after its string, and step 34: a `u32`, a `u64`, a `u32`.
const LONG_TAIL_LEN: usize = LONG_TAIL_BEFORE_ECHO + CRC_LEN;
/// Steps 11 to 14 are strings.
const LONG_STRINGS_11_TO_14: usize = 4;

/// Reads the long body of bit 8 (the `FUN_1435ebc30` table of the widths that the movement
/// message note cites) and returns its bytes.
fn read_long_body<'a>(reader: &mut Reader<'a>) -> Result<&'a [u8], MessageError> {
    let start = reader.rest();
    let before = reader.remaining();
    reader.bytes(LONG_START_LEN)?;
    skip_string(reader)?;
    reader.bytes(LONG_AFTER_NAME_LEN)?;
    reader.boolean()?;
    for _ in 0..LONG_STRINGS_11_TO_14 {
        skip_string(reader)?;
    }
    reader.f32()?;
    if reader.boolean()? {
        reader.bytes(LONG_VECTORS_LEN)?;
    }
    reader.boolean()?;
    reader.bytes(LONG_COUNTERS_LEN)?;
    reader.prefixed()?;
    reader.u32()?;
    reader.prefixed()?;
    skip_string(reader)?;
    reader.bytes(LONG_STEPS_30_31_LEN)?;
    reader.boolean()?;
    reader.u32()?;
    skip_string(reader)?;
    reader.bytes(LONG_TAIL_LEN)?;
    reader.boolean()?;
    let used = before - reader.remaining();
    Ok(&start[..used])
}

/// A retail input of three records, for tests: one input of a shared retail capture of an
/// expedition, with its component, its second integer, its head and its places changed to plain
/// values. The newest record holds the record flags `0x20004f0`, bits 1 and 4 to 7 and row 14
/// (mask `0x8f3`); the next one bits 4, 6 and 7 (`0xd0`); the oldest bit 7 (`0x80`).
#[cfg(any(test, feature = "test-util"))]
pub const RETAIL_HISTORY_SAMPLE: &str = concat!(
    "0000000000000001000000000000000200000000000000000000000000000000000000000000000000000003",
    "f308005008e04f00200f007e13fc402000000004fc000000000004fc000000000004000000fe000000000100",
    "80ff0000000800000204ff00000040000000028008808080803d088889bfe6d6783eda8722447a000044fa00",
    "00e8ab0300000001d000005007007613fc402000000004fc00000000000400000000fe00000000010080ff00",
    "00000800000204ff00000040000000020080808080bfe7e9d83eda87224479f4ad44fa0248e8ab0300000080",
    "0000500613fc0020000000040000000000f000000020ff0000000800000204ff000000400000000200808080",
    "804479e93f44fa03b0e8ab03000000",
);

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::client_keys::{ClientKey, InputDevice, KEYBOARD_FLAGS};

    /// A frame record with a key pressed while the forward key stays down keeps its walk and
    /// reads the key back as the server reads it, after an encode and a decode.
    #[test]
    fn a_frame_record_with_a_key_reads_back_its_key_and_its_walk() {
        let camera = InputPosition::from_metres(100.0, 200.0, 50.0).expect("camera");
        let walking = ClientControls::default().with_keys(&[ClientKey::Forward]);
        type ReadsKey = fn(&InputRecord) -> bool;
        let checks: [(ClientKey, ReadsKey); 5] = [
            (ClientKey::Jump, |record| record.move_keys().jump),
            (ClientKey::Attack, InputRecord::attack_pressed),
            (ClientKey::Block, InputRecord::block_held),
            (ClientKey::SummonMount, InputRecord::summon_mount_pressed),
            (ClientKey::Fishing, InputRecord::fishing_toggle_pressed),
        ];
        for (key, read) in checks {
            let pressing = walking.clone().with_keys(&[ClientKey::Forward, key]);
            let record = InputRecord::frame(7, 0.033, [0.5, 0.1], camera, &pressing, &walking);
            let input = ClientInputMsg {
                records: vec![record],
                ..ClientInputMsg::default()
            };
            let back = ClientInputMsg::decode(&input.encode().expect("encode")).expect("decode");
            let record = &back.records[0];
            assert!(read(record), "{key:?}");
            assert!(record.move_keys().forward, "{key:?} keeps the walk");
            assert_eq!(record.u16_after_mask, 7);
        }
    }

    /// A weapon key is its `Use_MainHandSlot_N` input; the dialogue choice that shares the
    /// second key's default binding (`dialogueOption2`, input 205) switches no weapon.
    #[test]
    fn a_weapon_key_is_its_main_hand_slot_input() {
        const DIALOGUE_OPTION_2: u32 = 205;
        let record = |number: u32| {
            let mut slots = InputSlots::no_action();
            slots.set_input(number);
            InputRecord {
                slots,
                ..InputRecord::default()
            }
        };
        let [first, second] = WEAPON_KEYS
            .map(|(value, bit)| u32::try_from(value).expect("value") * INPUT_BITS_PER_VALUE + bit);
        assert_eq!(record(first).weapon_key_pressed(), Some(0));
        assert_eq!(record(second).weapon_key_pressed(), Some(1));
        assert_eq!(record(DIALOGUE_OPTION_2).weapon_key_pressed(), None);
        let (value, bit) = SWAP_WEAPON_KEY;
        let swap = record(u32::try_from(value).expect("value") * INPUT_BITS_PER_VALUE + bit);
        assert!(swap.weapon_swap_pressed());
        assert_eq!(swap.weapon_key_pressed(), None);
        assert!(!record(first).weapon_swap_pressed());
    }

    /// Row 15 is the emote id; the 0 of a full record names no emote.
    #[test]
    fn row_15_is_the_emote_the_record_asks_for() {
        // Retail `Emotes` capture, record 40565: row 15 is the CRC-32 of `emote_danceswing1`
        // (`Emote_DanceSwing1`, whose fragment `Emote_SwingDance_1` played next).
        const RETAIL_EMOTE_ID: u32 = 2_999_674_720;
        let emote = InputRecord {
            row_15: Some(RETAIL_EMOTE_ID),
            ..InputRecord::default()
        };
        assert_eq!(emote.emote_id(), Some(RETAIL_EMOTE_ID));
        let full = InputRecord {
            row_15: Some(NO_EMOTE),
            ..InputRecord::default()
        };
        assert_eq!(full.emote_id(), None);
        assert_eq!(InputRecord::default().emote_id(), None);
        let camera = InputPosition::from_metres(100.0, 200.0, 50.0).expect("camera");
        let standing = ClientControls::default();
        let mut record = InputRecord {
            row_15: Some(RETAIL_EMOTE_ID),
            ..InputRecord::frame(7, 0.033, [0.5, 0.1], camera, &standing, &standing)
        };
        record.mask = record.mask_of_fields(Carried::default());
        let back = ClientInputMsg::decode(
            &ClientInputMsg {
                records: vec![record],
                ..ClientInputMsg::default()
            }
            .encode()
            .expect("encode"),
        )
        .expect("decode");
        assert_eq!(back.records[0].emote_id(), Some(RETAIL_EMOTE_ID));
    }

    #[test]
    fn row_1_is_the_slayer_action_the_client_starts() {
        // Retail newchar capture, record 2286: row 1 `[1038, 0x0024001b, 5008]`.
        let record = InputRecord {
            row_1: Some([1038, 0x0024_001b, 5008]),
            ..InputRecord::default()
        };
        assert_eq!(
            record.slayer_input(),
            Some(SlayerInput {
                sequence: 1038,
                state: 0x1b,
                second_state: 0x24,
                second_sequence: 5008,
            })
        );
        let idle = InputRecord {
            row_1: Some([0, 0, 0]),
            ..InputRecord::default()
        };
        assert_eq!(idle.slayer_input(), None, "a zero row starts nothing");
        assert_eq!(InputRecord::default().slayer_input(), None);
    }

    const X: f32 = 11_132.5;
    const Y: f32 = 7_305.9;
    const Z: f32 = 170.0;
    const HEIGHT_STEP_M: f32 = 0.02;
    const PREFIX_MASK_ROW_1: u64 = 1;
    const PREFIX_MASK_ROW_2: u64 = 1 << 11;
    const GATE: u8 = 5;
    const ELEMENT_COUNT: usize = 2;

    fn position() -> InputPosition {
        InputPosition::from_metres(X, Y, Z).expect("finite")
    }

    /// A record with every mask bit 0 to 8 set and the rows of prefix bits 0 and 11.
    fn full_record() -> InputRecord {
        InputRecord {
            mask: 0x1FF | (1 << 9) | (1 << 10),
            u16_after_mask: 7,
            bit_0: Some(PREFIX_MASK_ROW_1 | PREFIX_MASK_ROW_2),
            bit_1: Some(1),
            bit_2: Some(true),
            bit_3: Some(3),
            bit_4: Some(4),
            slots: InputSlots {
                count: 3,
                values: vec![u64::MAX, 9],
                bytes: [1, 2, 3, 4],
            },
            bit_5: Some(1.5),
            bit_6: Some([2.5, 3.5]),
            bit_7: Some(position()),
            after_position: Some((0, [6; AFTER_POSITION_LEN])),
            bit_8: Some(Bit8::Empty),
            row_1: Some([1, 2, 3]),
            row_2: Some(position()),
            row_4: Some(GATE),
            elements_104: vec![8; ELEMENT_LENS[0] * ELEMENT_COUNT],
            ..InputRecord::default()
        }
    }

    #[test]
    fn an_ability_key_is_its_input_number() {
        // Input 402 (key 1) is value 6 bit 18; 139 (key 3) is value 2 bit 11.
        let mut values = [0_u64; 10];
        values[6] = 1 << 18;
        assert_eq!(with_slots(values).ability_key(), Some(0));
        assert_eq!(with_slots(values).ability_key_down(), Some(0));
        let mut values = [0_u64; 10];
        values[2] = 1 << 11;
        assert_eq!(with_slots(values).ability_key(), Some(2));
        assert_eq!(with_slots([0; 10]).ability_key(), None);
        assert_eq!(with_slots([0; 10]).ability_key_down(), None);
    }

    #[test]
    fn a_held_ability_key_is_down_and_not_pressed() {
        // Input 332 (key 2 held) is value 5 bit 12; 39 (key 1 held) is value 0 bit 39.
        let mut values = [0_u64; 10];
        values[5] = 1 << 12;
        assert_eq!(with_slots(values).ability_key(), None);
        assert_eq!(with_slots(values).ability_key_down(), Some(1));
        let mut values = [0_u64; 10];
        values[0] = 1 << 39;
        assert_eq!(with_slots(values).ability_key_down(), Some(0));
    }

    /// A record with the retail slot values `values`.
    fn with_slots(values: [u64; 10]) -> InputRecord {
        InputRecord {
            slots: InputSlots {
                count: ACTION_SLOTS,
                values: values.to_vec(),
                bytes: NEUTRAL_SLOT_BYTES,
            },
            ..InputRecord::default()
        }
    }

    /// The slot values of a standing retail record: values 7 and 8 are set in every record.
    const STANDING: [u64; 10] = [
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0x0402_0000_0800_0000,
        0x0200_0000_0000_0000,
        0,
    ];

    /// [`STANDING`] with `extra` set in each value.
    fn standing_with(extra: [u64; 10]) -> InputRecord {
        let mut values = STANDING;
        for (value, more) in values.iter_mut().zip(extra) {
            *value |= more;
        }
        with_slots(values)
    }

    #[test]
    fn the_movement_keys_read_as_in_the_retail_records() {
        // Retail records (movement study): forward (running forward capture, every record),
        // back (walking back capture), right and left (newchar records 1903 and 4880), forward
        // with right (newchar 2594) and forward with the jump (newchar open world 22640).
        const FORWARD: [u64; 10] = [
            0x0800_0000_4000,
            0,
            0,
            0,
            0,
            0,
            0x1_0000_0000,
            0,
            0x4000_0000,
            0,
        ];
        const BACK: [u64; 10] = [0, 0, 0, 0x0400_0000_0000_0000, 0, 0x80, 0x20, 0, 0, 0];
        const RIGHT: [u64; 10] = [0, 0, 0, 0, 2, 0, 0, 0, 0x0100_0000_1000_0000, 0];
        const LEFT: [u64; 10] = [0, 0, 0, 0x0100_0000_0080_0000, 0x1_0000_0000, 0, 0, 0, 0, 0];
        const FORWARD_RIGHT: [u64; 10] = [
            0x0800_0000_4000,
            0,
            0,
            0,
            2,
            0,
            0x1_0000_0000,
            0,
            0x0100_0000_5000_0000,
            0,
        ];
        const FORWARD_JUMP: [u64; 10] = [
            0x0040_0800_0000_4000,
            0x0040_0000_0200,
            0,
            0,
            0,
            0x1_0000_0000,
            0x1_0800_0000,
            0,
            0x4000_0000,
            0,
        ];
        let keys = |forward, back, left, right, jump| MoveKeys {
            forward,
            back,
            left,
            right,
            jump,
        };
        let cases = [
            ([0; 10], keys(false, false, false, false, false)),
            (FORWARD, keys(true, false, false, false, false)),
            (BACK, keys(false, true, false, false, false)),
            (RIGHT, keys(false, false, false, true, false)),
            (LEFT, keys(false, false, true, false, false)),
            (FORWARD_RIGHT, keys(true, false, false, true, false)),
            (FORWARD_JUMP, keys(true, false, false, false, true)),
        ];
        for (extra, expected) in cases {
            assert_eq!(standing_with(extra).move_keys(), expected, "{extra:x?}");
        }
        assert_eq!(InputRecord::default().move_keys(), MoveKeys::default());
    }

    #[test]
    fn move_keys_uses_clean_held_bits_without_one_tick_release_lag() {
        // Live 2026-12-04 (`live-20261204g` record 9350): releasing D and pressing A on the same
        // tick leaves `move_right` (4, 1) set for one extra tick while `moveright` (8, 28) is
        // already cleared and `moveleft` (4, 32) is set. Likewise `move_backward` (6, 5) lags one
        // tick behind `moveback` (5, 7) (record 9274).
        const D_TO_A_REVERSAL: [u64; 10] = [0, 0, 0, 0, (1 << 32) | (1 << 1), 0, 0, 0, 0, 0];
        assert_eq!(
            standing_with(D_TO_A_REVERSAL).move_keys(),
            MoveKeys {
                left: true,
                right: false,
                ..MoveKeys::default()
            }
        );
        const S_RELEASE_LAG: [u64; 10] = [0, 0, 0, 0, 0, 0, 1 << 5, 0, 0, 0];
        assert_eq!(
            standing_with(S_RELEASE_LAG).move_keys(),
            MoveKeys::default()
        );
    }

    #[test]
    fn jump_reads_press_bit_on_first_tick_and_hold_bit_while_held() {
        // Live 2026-12-05 (`live-20261205e`, 31 of 31 jumps, e.g. c=713 -> 714): `jump` (6, 7) is
        // set on the press tick while `jump_hold` (6, 27) and `sprint_hold` (1, 9) lag to tick +1.
        const JUMP_PRESS: [u64; 10] = [0, 0, 0, 0, 0, 0, 1 << 7, 0, 0, 0];
        const JUMP_HOLD: [u64; 10] = [0, 0, 0, 0, 0, 0, 1 << 27, 0, 0, 0];
        const SPRINT_HOLD_ONLY: [u64; 10] = [0, 1 << 9, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(standing_with(JUMP_PRESS).move_keys().jump);
        assert!(standing_with(JUMP_HOLD).move_keys().jump);
        assert!(!standing_with(SPRINT_HOLD_ONLY).move_keys().jump);
    }

    #[test]
    fn the_autorun_moves_forward_without_the_forward_key() {
        // Retail autorun capture (`brim_runtoggle_spam`): record 187 presses the autorun key,
        // records 188 on carry the forward navigation bit alone.
        const PRESS: [u64; 10] = [0, 0x100_0000, 0, 0, 0, 0, 0, 0, 0, 0];
        const AUTORUN: [u64; 10] = [0x4000, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(standing_with(PRESS).move_keys(), MoveKeys::default());
        let running = standing_with(AUTORUN);
        assert_eq!(
            running.move_keys(),
            MoveKeys {
                forward: true,
                ..MoveKeys::default()
            }
        );
    }

    #[test]
    fn the_walk_toggle_reads_as_in_the_retail_records() {
        // A walk toggle press while running forward (toggle capture record 321), and three
        // other presses that are no walk toggle (newchar 6453, 7042 and 4521).
        const TOGGLE: [u64; 10] = [
            0x0800_0000_4000,
            0,
            0,
            0,
            0x40_0008,
            0,
            0x1_0000_0000,
            0,
            0x4000_0000,
            0,
        ];
        const LONGER: [u64; 10] = [
            0,
            0x1000_0000_0000,
            0x0808_0000_0000,
            0,
            0,
            0x100_0000,
            0,
            0,
            0,
            0,
        ];
        const SHORTER: [u64; 10] = [
            0x80,
            0x0800_0000_0000,
            0x0800_0000_0000,
            0x8000_0000_0000,
            0,
            0x0200_0000_0000_0000,
            0x0080_0000_0000_0000,
            0,
            0,
            0x200,
        ];
        const SHORT: [u64; 10] = [0, 0, 0, 0, 0, 0x0008_0000_0000_0000, 0, 0, 0, 0];
        let toggle = standing_with(TOGGLE);
        assert!(toggle.walk_toggle_pressed());
        assert!(toggle.move_keys().forward);
        for other in [LONGER, SHORTER, SHORT] {
            assert!(!standing_with(other).walk_toggle_pressed(), "{other:x?}");
        }
        assert!(!with_slots(STANDING).walk_toggle_pressed());
    }

    #[test]
    fn the_posture_toggles_and_the_walk_key_read_as_in_the_retail_records() {
        // Retail `walk_running_crouch_prone_2` record 902 (a crouch press), 1328 (a prone press)
        // and `walk_running_crouch_prone` record 600 (running forward with the walk key held).
        const CROUCH: [u64; 10] = [
            0x100_0000_0000_0000,
            0x80_0000_0000_0000,
            0x2000_0000,
            0x4000_0000_0000,
            0x20_0000,
            0,
            0,
            0x402_0000_0800_0000,
            0x200_0000_8000_0000,
            0,
        ];
        const PRONE: [u64; 10] = [
            0,
            0,
            0x40_0000_0000_0000,
            0x800_0000_0000_0000,
            0,
            0x800,
            0x2_0000_0000_0000,
            0x402_0000_0808_0000,
            0x200_0000_0000_0000,
            0,
        ];
        const WALKING: [u64; 10] = [
            0x800_0000_4000,
            0,
            0x800_0000_0000,
            0,
            0x200_0000_0000_0000,
            0,
            0x4001_0000_0000,
            0x402_0000_0800_0000,
            0x200_0004_4000_0000,
            0x200,
        ];
        let crouch = standing_with(CROUCH);
        assert!(crouch.crouch_toggle_pressed());
        assert!(!crouch.prone_toggle_pressed() && !crouch.walk_held());
        let prone = standing_with(PRONE);
        assert!(prone.prone_toggle_pressed());
        assert!(!prone.crouch_toggle_pressed() && !prone.walk_held());
        let walking = standing_with(WALKING);
        assert!(walking.walk_held() && walking.move_keys().forward);
        assert!(!walking.crouch_toggle_pressed() && !walking.prone_toggle_pressed());
        assert!(!walking.walk_toggle_pressed());
    }

    #[test]
    fn the_pad_posture_presses_read_as_the_toggles() {
        // Live 2026-11-20 pad records (23:29:17.324 and 23:29:22.824): a crouch press sets
        // `crouch_toggle_pad` (value 4 bit 42) and `crouch_toggle_virtual` (value 8 bit 31); a
        // prone press sets `prone_toggle_pad` (value 8 bit 9) and `prone_toggle_virtual` (value 3
        // bit 59). Both hold the left shoulder's `attack_special_hold` (value 4 bit 10) and
        // neither the keys' crouch (value 4 bit 21) nor prone (value 5 bit 11).
        const PAD_CROUCH: [u64; 10] = [
            0,
            0,
            0,
            0,
            0x400_0000_0400,
            0,
            0,
            0x402_0000_0800_0000,
            0x200_0000_8000_0000,
            0,
        ];
        const PAD_PRONE: [u64; 10] = [
            0,
            0,
            0,
            0x800_0000_0000_0000,
            0x400,
            0,
            0,
            0x402_0000_0800_0000,
            0x200_0000_0000_0200,
            0,
        ];
        let crouch = standing_with(PAD_CROUCH);
        assert!(crouch.crouch_toggle_pressed() && !crouch.prone_toggle_pressed());
        let prone = standing_with(PAD_PRONE);
        assert!(prone.prone_toggle_pressed() && !prone.crouch_toggle_pressed());
    }

    #[test]
    fn the_summon_mount_press_reads_as_in_the_retail_record() {
        // Retail slot values of the record of a summon press (Mount-quest capture, the press
        // that got the summon 40 ms later) and of the record after it.
        const PRESS: [u64; 10] = [
            0x400_0400_0080,
            0x800_0000_0000,
            0x800_0000_0002,
            0,
            0,
            0,
            0x2080_0000_0000_0000,
            0x402_0000_0800_0000,
            0x200_0000_0001_0000,
            0x200,
        ];
        const AFTER: [u64; 10] = [
            0x80,
            0x800_0000_0000,
            0,
            0,
            0,
            0,
            0x80_0000_0000_0000,
            0x402_0000_0800_0000,
            0x200_0000_0000_0000,
            0,
        ];
        assert!(with_slots(PRESS).summon_mount_pressed());
        assert!(!with_slots(AFTER).summon_mount_pressed());
    }

    #[test]
    fn a_record_holds_block_and_aim_as_two_inputs() {
        // Retail slot values of a record while the player held block (live capture, 93347 ms).
        const BLOCKING: [u64; 10] = [
            8_796_093_022_208,
            4_611_686_018_427_387_904,
            128,
            0,
            2_251_799_813_685_250,
            0,
            0,
            288_797_724_287_172_608,
            216_172_782_382_219_264,
            1024,
        ];
        let blocking = InputRecord {
            slots: InputSlots {
                count: 19,
                values: BLOCKING.to_vec(),
                bytes: [128; SLOT_BYTES],
            },
            ..InputRecord::default()
        };
        let open = full_record();
        assert!(blocking.block_held() && blocking.aim_held());
        assert!(!open.block_held() && !open.aim_held());
        // Block and aim rebound to two keys: each key holds its own input alone.
        let mut block_key = blocking.clone();
        block_key
            .slots
            .clear_input(crate::client_keys::AIM_HELD_INPUT);
        assert!(block_key.block_held() && !block_key.aim_held());
        let mut aim_key = blocking;
        aim_key
            .slots
            .clear_input(crate::client_keys::BLOCK_HELD_INPUT);
        assert!(aim_key.aim_held() && !aim_key.block_held());
        // Retail dodge press (slot value 1 bit 3) and the key 3 press of the retail potion (bit
        // 23, `dialogueOption3`, set with `Use_Quickslot_1`), which is no quick slot key.
        let press = |value: u64| InputRecord {
            slots: InputSlots {
                count: 19,
                values: vec![0, value],
                bytes: [128; SLOT_BYTES],
            },
            ..InputRecord::default()
        };
        assert!(press(8_796_093_022_216).dodging());
        assert!(!press(8_796_093_022_208).dodging());
        assert_eq!(press(8_388_608).quick_slot_key(), None);
        assert!(!press(8_388_608).dodging());
        // The retail mount food press: slot value 2 bit 12 (`Use_Quickslot_3`), the third key.
        let food = InputRecord {
            slots: InputSlots {
                count: 19,
                values: vec![0, 0, 1 << 12],
                bytes: [128; SLOT_BYTES],
            },
            ..InputRecord::default()
        };
        assert_eq!(food.quick_slot_key(), Some(2));
        let at = InputPosition::from_metres(1.0, 2.0, 3.0).expect("finite");
        for blocking in [true, false] {
            let keys: &[ClientKey] = if blocking { &[ClientKey::Block] } else { &[] };
            let controls = ClientControls::default().with_keys(keys);
            let record = InputRecord::frame(1, INPUT_FRAME_S, [0.0; 2], at, &controls, &controls);
            let input = ClientInputMsg::history(vec![record]);
            let read = ClientInputMsg::decode(&input.encode().expect("encode")).expect("decode");
            assert_eq!(
                read.records.first().map(InputRecord::block_held),
                Some(blocking)
            );
            assert_eq!(read.newest_position(), Some(at));
        }
    }

    fn message(records: Vec<InputRecord>) -> ClientInputMsg {
        ClientInputMsg {
            component: 1,
            u64_at_8: 2,
            head: InputHead {
                bytes_1_to_4: [1, 2, 3, 4],
                step_5: u64::from(u32::MAX),
                steps_6_7: [6, 7],
                step_8: 8,
                step_9: HeadStep9 {
                    prefixed: Some(9),
                    u64_at_end: 10,
                },
                step_10: 10,
                steps_11_to_13: [11, 12, 13],
                step_14: 14,
                step_15_pairs: vec![[15, 16]],
                step_15_tail: [17, 18],
                steps_16_17: [19, 20],
            },
            records,
        }
    }

    #[test]
    fn a_position_only_input_round_trips_and_gives_its_position() {
        let input = ClientInputMsg::position(position());
        let body = input.encode().expect("encode");
        let decoded = ClientInputMsg::decode(&body).expect("decode");
        assert_eq!(decoded, input);
        assert_eq!(decoded.newest_position(), Some(position()));
        assert_eq!(decoded.encode().expect("again"), body);
    }

    #[test]
    fn the_newest_view_carries_the_counter_of_its_own_record() {
        const NEWEST: u16 = 41;
        const WITH_POSITION: u16 = 40;
        let input = ClientInputMsg {
            records: vec![
                InputRecord {
                    u16_after_mask: NEWEST,
                    ..InputRecord::default()
                },
                InputRecord {
                    u16_after_mask: WITH_POSITION,
                    bit_7: Some(position()),
                    bit_6: Some([1.0, 0.5]),
                    ..InputRecord::default()
                },
            ],
            ..ClientInputMsg::default()
        };
        assert_eq!(
            input.newest_view(),
            Some((position(), Some([1.0, 0.5]), WITH_POSITION))
        );
    }

    #[test]
    fn the_newest_position_is_that_of_the_first_record() {
        let older = InputPosition::from_metres(1.0, 2.0, 3.0).expect("finite");
        let input = ClientInputMsg {
            records: [
                vec![InputRecord::default()],
                ClientInputMsg::position(position()).records,
                ClientInputMsg::position(older).records,
            ]
            .concat(),
            ..ClientInputMsg::default()
        };
        assert_eq!(input.newest_position(), Some(position()));
    }

    #[test]
    fn the_retail_attack_records_press_hold_and_release() {
        // Retail records u1857 (key down), u1858 (held) and u1860 (key up) of the tutorial.
        let record = |values: [u64; 10]| InputRecord {
            slots: InputSlots {
                count: ACTION_SLOTS,
                values: values.to_vec(),
                bytes: NEUTRAL_SLOT_BYTES,
            },
            ..InputRecord::default()
        };
        let down = record([
            576_460_752_303_423_488,
            0,
            1_099_511_627_776,
            536_872_960,
            0,
            549_755_813_888,
            288_230_376_168_488_960,
            288_793_326_239_350_784,
            144_123_984_168_878_080,
            0,
        ]);
        let held = record([
            0,
            0,
            9_223_372_036_854_775_808,
            0,
            576_460_752_303_423_488,
            549_755_813_888,
            0,
            288_793_326_239_350_784,
            144_115_188_092_633_088,
            0,
        ]);
        let up = record([
            576_460_752_303_423_488,
            0,
            2_147_483_648,
            0,
            0,
            0,
            0,
            288_793_326_239_350_784,
            180_143_985_094_819_840,
            16_384,
        ]);
        assert!(down.attack_pressed() && !down.attack_released());
        assert!(!held.attack_pressed() && !held.attack_released());
        assert!(!up.attack_pressed() && up.attack_released());
    }

    #[test]
    fn the_target_row_names_the_locked_entity() {
        const MOB: u64 = 0x4_0000_0004;
        let locked = InputRecord {
            row_3_id: Some((crate::wire::raw_id_of_entity(MOB), 0)),
            ..InputRecord::default()
        };
        assert_eq!(locked.lock_target(), Some(MOB));
        assert_eq!(InputRecord::default().lock_target(), None);
    }

    #[test]
    fn an_attack_input_presses_then_releases_newest_first() {
        const COUNTER: u16 = 40;
        let input = ClientInputMsg::attack(position(), COUNTER);
        let decoded = ClientInputMsg::decode(&input.encode().expect("encode")).expect("decode");
        assert_eq!(decoded, input);
        assert_eq!(decoded.newest_position(), Some(position()));
        let [release, press] = decoded.records.as_slice() else {
            panic!("two records");
        };
        assert!(press.attack_pressed() && press.u16_after_mask == COUNTER);
        assert!(release.attack_released() && release.u16_after_mask == COUNTER + 1);
    }

    #[test]
    fn a_frame_record_carries_its_counter_frame_view_camera_and_moves() {
        const COUNTER: u16 = 41;
        const FRAME_S: f32 = 0.033;
        const VIEW: [f32; 2] = [0.8, 0.3];
        const STICK: [f32; 2] = [-0.5, 1.0];
        /// The stick's read back value within one scaled byte step.
        const STICK_STEP: f32 = 1.0 / STICK_SCALE;
        let keys = MoveKeys {
            forward: true,
            right: true,
            ..MoveKeys::default()
        };
        let keyboard = ClientControls::default().with_keys(&[ClientKey::Forward, ClientKey::Right]);
        let stick = ClientControls::new(InputDevice::Pad).with_stick(STICK);
        let records = vec![
            InputRecord::frame(COUNTER + 1, FRAME_S, VIEW, position(), &stick, &stick),
            InputRecord::frame(COUNTER, FRAME_S, VIEW, position(), &keyboard, &keyboard),
        ];
        let input = ClientInputMsg {
            records,
            ..ClientInputMsg::default()
        };
        let decoded = ClientInputMsg::decode(&input.encode().expect("encode")).expect("decode");
        let [pad, keyboard] = decoded.records.as_slice() else {
            panic!("two records: {:?}", decoded.records);
        };
        assert_eq!(keyboard.u16_after_mask, COUNTER);
        assert_eq!(keyboard.bit_5, Some(FRAME_S));
        assert_eq!(keyboard.bit_6, Some(VIEW));
        assert_eq!(keyboard.bit_7, Some(position()));
        assert_eq!(keyboard.move_keys(), keys);
        assert_eq!(keyboard.left_stick(), None);
        assert_eq!(pad.u16_after_mask, COUNTER + 1);
        assert_eq!(pad.move_keys(), MoveKeys::default());
        let stick = pad.left_stick().expect("stick");
        assert!(
            stick
                .iter()
                .zip(STICK)
                .all(|(read, sent)| (read - sent).abs() <= STICK_STEP),
            "{stick:?}"
        );
    }

    /// A record of controls carries its counter, its device's flags and the slots of its keys
    /// after the record before (a press, then a hold), and no frame time, view or camera.
    #[test]
    fn a_record_of_controls_carries_its_device_flags_and_its_key_phase() {
        const COUNTER: u16 = 12;
        for device in [InputDevice::Keys, InputDevice::Pad] {
            let at_rest = ClientControls::new(device);
            let attacking = at_rest.clone().with_keys(&[ClientKey::Attack]);
            let press = InputRecord::of_controls(COUNTER, &attacking, &at_rest);
            let hold = InputRecord::of_controls(COUNTER + 1, &attacking, &attacking);
            assert_eq!(press.u16_after_mask, COUNTER);
            assert_eq!(press.bit_0, Some(device.record_flags()), "{device:?}");
            assert_eq!(press.slots, attacking.slots_after(&at_rest), "{device:?}");
            assert_eq!(hold.slots, attacking.slots_after(&attacking), "{device:?}");
            assert_ne!(press.slots, hold.slots, "{device:?}: a press is not a hold");
            assert!(hold.attack_held(), "{device:?}");
            assert_eq!(
                (press.bit_5, press.bit_6, press.bit_7),
                (None, None, None),
                "{device:?}"
            );
        }
    }

    #[test]
    fn a_looking_input_carries_its_view_in_every_record() {
        const VIEW: [f32; 2] = [1.5, -0.25];
        let input = ClientInputMsg::attack(position(), 1).looking(VIEW);
        let decoded = ClientInputMsg::decode(&input.encode().expect("encode")).expect("decode");
        assert!(
            decoded
                .records
                .iter()
                .all(|record| record.bit_6 == Some(VIEW))
        );
        assert_eq!(
            decoded.newest_view().and_then(|(_, view, _)| view),
            Some(VIEW)
        );
    }

    #[test]
    fn the_height_maps_from_minus_100_to_1000() {
        let low = InputPosition::from_metres(0.0, 0.0, INPUT_Z_MIN).expect("finite");
        let high = InputPosition::from_metres(0.0, 0.0, INPUT_Z_MAX).expect("finite");
        assert_eq!((low.z_raw, high.z_raw), (0, u16::MAX));
        assert!((position().z() - Z).abs() < HEIGHT_STEP_M);
        assert_eq!(InputPosition::from_metres(f32::NAN, 0.0, 0.0), None);
    }

    #[test]
    fn a_full_record_round_trips() {
        let input = message(vec![full_record()]);
        let body = input.encode().expect("encode");
        assert_eq!(ClientInputMsg::decode(&body), Ok(input));
    }

    #[test]
    fn the_prefix_and_the_gate_carry_to_the_next_record() {
        // The second record sets neither mask bit 0 nor the gate bit: rows 1 and 2 still run
        // (carried prefix), and row 5 runs (carried gate; its position is mask bit 11).
        let carried = InputRecord {
            mask: (1 << 9) | (1 << 11),
            row_1: Some([4, 5, 6]),
            row_2: Some(position()),
            row_5_position: Some(position()),
            ..InputRecord::default()
        };
        let input = message(vec![full_record(), carried]);
        let body = input.encode().expect("encode");
        assert_eq!(ClientInputMsg::decode(&body), Ok(input));
    }

    #[test]
    fn a_long_bit_8_body_keeps_its_bytes() {
        let mut long = Writer::new();
        long.bytes(&[1; 16]).u64(2).u64(3).u8(4).u8(5).u64(6).u32(7);
        long.prefixed(2).expect("string").bytes(b"ab").u32(8).u32(9);
        long.f32(1.0).boolean(true);
        for _ in 0..4 {
            long.prefixed(0).expect("string");
        }
        long.f32(2.0)
            .boolean(true)
            .bytes(&[0; 24])
            .boolean(false)
            .u32(10)
            .u8(11);
        for value in 0..5 {
            long.u32(value);
        }
        long.prefixed(12)
            .expect("prefix")
            .u32(13)
            .prefixed(14)
            .expect("prefix");
        long.prefixed(0)
            .expect("string")
            .u32(15)
            .u8(16)
            .boolean(false);
        long.u32(17)
            .prefixed(1)
            .expect("string")
            .bytes(b"c")
            .u32(18)
            .u64(19);
        long.u32(20).boolean(true);
        let raw = long.finish();
        let record = InputRecord {
            mask: 1 << 8,
            bit_8: Some(Bit8::Body(raw)),
            ..InputRecord::default()
        };
        let input = message(vec![record]);
        let body = input.encode().expect("encode");
        assert_eq!(ClientInputMsg::decode(&body), Ok(input.clone()));
        assert_eq!(
            input.interaction(),
            Some(InteractionRequest {
                target: [1; 16],
                target_entity: 2,
                interaction: 3,
                kind: 4,
                gatherable: None,
            })
        );
        assert_eq!(Bit8::Empty.interaction(), None);
    }

    #[test]
    fn a_use_of_an_item_cost_names_its_item_and_action() {
        // Retail kind 53 on a summoning circle (`opr_match_4` 724.499 s), all 163 bytes.
        const RETAIL: &str = concat!(
            "1beccf11d4281858492a346a20ab86ec581828d411cfec1b61c22c3883169292354c5818287811cfec1b",
            "000000000000000000000000000000000000214075695f6f7574706f73745f727573685f73756d6d6f6e",
            "696e675f636972636c650000003f8000000000e861084d012b339e09",
            "000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
            "000000000000000000",
        );
        const STONE_BEAR: u32 = 0xe861_084d;
        const ADD_STONE_BEAR: u32 = 0x2b33_9e09;
        const USE_KIND: u8 = 53;
        const ONE: u8 = 1;
        let bit_8 = Bit8::Body(hex::decode(RETAIL).expect("hex"));
        assert_eq!(bit_8.interaction().expect("a request").kind, USE_KIND);
        assert_eq!(
            bit_8.interaction_name().as_deref(),
            Some(&b"@ui_outpost_rush_summoning_circle"[..])
        );
        assert_eq!(
            bit_8.interaction_action(),
            Some(InteractionAction {
                item: STONE_BEAR,
                count: ONE,
                action: ADD_STONE_BEAR,
            })
        );
        let Bit8::Body(body) = &bit_8 else {
            unreachable!("a body")
        };
        let cut = Bit8::Body(body[..NAME_LENGTH_AT].to_vec());
        assert_eq!(cut.interaction_action(), None, "too short for the action");
    }

    #[test]
    fn a_gather_names_its_gatherable() {
        // Retail flint request (gather note, newchar 739603): the first 46 of its 130 bytes.
        const RETAIL_START: [u8; 46] = [
            0x5b, 0x12, 0x3e, 0xc6, 0x38, 0xec, 0x89, 0x54, 0x9e, 0x70, 0xd2, 0x6a, 0x66, 0x94,
            0xaf, 0xc5, 0x54, 0x89, 0xec, 0x38, 0xc6, 0x3e, 0x12, 0x5b, 0x05, 0x3c, 0xaa, 0xdb,
            0xcc, 0xbb, 0xf4, 0xe5, 0x0e, 0x0e, 0x54, 0x89, 0xec, 0x38, 0xc6, 0x3e, 0x12, 0x5b,
            0xa4, 0x17, 0x13, 0x7f,
        ];
        let request = Bit8::Body(RETAIL_START.to_vec())
            .interaction()
            .expect("a request");
        assert_eq!(request.kind, GATHER_KIND);
        assert_eq!(request.target_entity, 0x5489_ec38_c63e_125b);
        assert_eq!(request.gatherable, Some(SINGLE_STONE), "SingleStone");
        let cut = Bit8::Body(RETAIL_START[..40].to_vec())
            .interaction()
            .expect("a request");
        assert_eq!(cut.gatherable, None, "too short for the gatherable");
    }

    #[test]
    fn a_built_gather_reads_back_as_the_request_it_names() {
        const TARGET: [u8; RAW_ID_LEN] = [7; RAW_ID_LEN];
        const ENTITY: u64 = 0x5489_ec38_c63e_125b;
        const INTERACTION: u64 = 0x053c_aadb_ccbb_f4e5;
        let body = Bit8::gather(TARGET, ENTITY, INTERACTION, SINGLE_STONE).expect("body");
        let input =
            ClientInputMsg::position(InputPosition::from_metres(10.0, 20.0, 30.0).expect("finite"))
                .interacting(body);
        let read = ClientInputMsg::decode(&input.encode().expect("encode")).expect("decode");
        assert_eq!(
            read.interaction(),
            Some(InteractionRequest {
                target: TARGET,
                target_entity: ENTITY,
                interaction: INTERACTION,
                kind: GATHER_KIND,
                gatherable: Some(SINGLE_STONE),
            })
        );
    }

    /// Where a bit-8 body holds its second entity (after the kind twice).
    const SECOND_ENTITY_AT: usize = 34;
    /// Bytes of an entity id.
    const ENTITY_LEN: usize = 8;
    /// The CRC-32 of `singlestone` (gather note: retail flint).
    const SINGLE_STONE: u32 = 0xa417_137f;
    /// Retail flint gather (gather note, newchar 739603): byte for byte with the facet entity again.
    const RETAIL_FLINT: &str = concat!(
        "5b123ec638ec89549e70d26a6694afc55489ec38c63e125b053caadbccbbf4e5",
        "0e0e5489ec38c63e125ba417137f000000000000000000000000000100000000",
        "0000000000000000000000a6e4c2800000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000a41713",
        "7f00",
    );
    /// Retail talk to `@01_Grace` (newchar 2026-09-18).
    const RETAIL_TALK: &str = concat!(
        "2f7f8926885248cd0570d26a6694afc5cd48528826897f2f0260c7b9d9284cbb",
        "3f3fcd4856ac668f276500000000000000000000000000000000000109403031",
        "5f47726163650000000000000000000000000000507cac680000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000",
    );
    /// Retail loot bag `@ui_loot` (newchar 2026-09-18).
    const RETAIL_LOOT: &str = concat!(
        "b88319b3219d456295f52fb304838f5c62459d21b31983b88b99702182c0e875",
        "1c1c6247ed4bf88cf6f300000000000000000000000000000000000108407569",
        "5f6c6f6f740000000000000000000000000000e9fb092e000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "00000000000000000000",
    );
    /// Retail war board (`sign_up_for_invasion` 26.047 s).
    const RETAIL_WAR_BOARD: &str = concat!(
        "c7b64c13119d40ed0000000000000000ed409d11134cb6c79a24d9f5a59b9674",
        "3d3ded4082ea134cb6c700000000000000000000000000000000000117407569",
        "5f7465727269746f72795f626f6172645f776172000000000000000000000000",
        "0000407068850000000000000000000000000000000000000000000000000000",
        "00000000000000000000000000000000000000000000000000",
    );
    /// Retail town project board (open-world playthrough, part 4).
    const RETAIL_BOARD: &str = concat!(
        "c754a9fd18028a950000000000000000958a0218fda954c786e96522076d657c",
        "3333958a0222fda954c700000000000000000000000000000000000120407569",
        "5f7465727269746f72795f626f6172645f746f776e5f70726f6a656374000000",
        "0000000000000000000000d183d7600000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000",
    );
    /// Retail dungeon exit (open-world Soul Trial): byte for byte with the facet entity again.
    const RETAIL_EXIT: &str = concat!(
        "7ae43afa2f4d105ad75531b633178dad5a104d2ffa3ae47a728dea1ad79f8323",
        "4a005a104d2ffa3ae47a00000000000000000000000000000000000000000000",
        "3f00000000000000000000d5d626810000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000",
    );
    /// Retail revive of a downed player (open world), its ids made up: the object, facet entity, interaction id and second entity.
    const RETAIL_REVIVE: &str = concat!(
        "0000000000000001000000000000000200000000000000030000000000000004",
        "1e1e000000000000000500000000000000000000000000000000000100000000",
        "4040000000000000000000813fc3ce0000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000",
    );

    fn from_hex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex"))
            .collect()
    }

    /// `body` with its facet entity written again as its second entity, as the builder writes
    /// it.
    fn with_facet_entity_again(body: &[u8]) -> Vec<u8> {
        let mut body = body.to_vec();
        let facet: [u8; ENTITY_LEN] = body[RAW_ID_LEN..RAW_ID_LEN + ENTITY_LEN]
            .try_into()
            .expect("facet entity");
        body[SECOND_ENTITY_AT..SECOND_ENTITY_AT + ENTITY_LEN].copy_from_slice(&facet);
        body
    }

    /// The body the builder writes from the request and the name that `body` decodes to.
    fn built_from_decoded(body: &[u8]) -> Vec<u8> {
        let retail = Bit8::Body(body.to_vec());
        let request = retail.interaction().expect("a request");
        let name = retail.interaction_name().expect("a name");
        match Bit8::of_interaction(request, &name).expect("body") {
            Bit8::Body(built) => built,
            Bit8::Empty => panic!("a long body"),
        }
    }

    #[test]
    fn every_kind_reads_back_as_the_request_and_name_it_was_built_from() {
        /// A kind without a retail shape in this crate (the sim's first mount screen kind).
        const UNSHAPED_KIND: u8 = 76;
        /// The CRC-32 of the gatherable of a retail large supplies crate.
        const SUPPLIES_LARGE: u32 = 0xaaa7_69a5;
        let cases: [(u8, Option<u32>, &[u8]); 13] = [
            (GATHER_KIND, Some(SINGLE_STONE), b""),
            (
                GATHER_KIND,
                Some(SUPPLIES_LARGE),
                b"@LootContainer_SuppliesLarge_DisplayName",
            ),
            (WATER_GATHER_KIND, None, b""),
            (LOOT_KIND, None, b"@ui_loot"),
            (CRAFTING_STATION_KIND, None, b"@ui_watcherscampfire"),
            (TALK_KIND, None, b"@12_JeongIseul"),
            (TOWN_BOARD_KIND, None, TOWN_BOARD_NAME),
            (WAR_BOARD_KIND, None, WAR_BOARD_NAME),
            (REVIVE_PLAYER_KIND, None, b""),
            (TRIGGER_KIND, None, b"Dropper_T1_FireBarrel"),
            (EXIT_DUNGEON_KIND, None, b""),
            (LORE_KIND, None, b"@00_Aeternum_Title_31_01"),
            (UNSHAPED_KIND, None, b""),
        ];
        for (number, (kind, gatherable, name)) in (1_u64..).zip(cases) {
            let request = InteractionRequest {
                target: [7; RAW_ID_LEN],
                target_entity: 0x5489_ec38_c63e_125b,
                interaction: number,
                kind,
                gatherable,
            };
            let body = Bit8::of_interaction(request, name).expect("body");
            let input = ClientInputMsg::position(position()).interacting(body);
            let read = ClientInputMsg::decode(&input.encode().expect("encode")).expect("decode");
            assert_eq!(read.interaction(), Some(request), "kind {kind}");
            assert_eq!(read.interaction_name(), name, "kind {kind}");
        }
    }

    #[test]
    fn retail_bodies_are_built_again_from_their_request_and_name() {
        for (retail, second_entity_is_facet) in [
            (RETAIL_FLINT, true),
            (RETAIL_TALK, false),
            (RETAIL_LOOT, false),
            (RETAIL_BOARD, false),
            (RETAIL_WAR_BOARD, false),
            (RETAIL_EXIT, true),
            (RETAIL_REVIVE, false),
        ] {
            let body = from_hex(retail);
            assert_eq!(
                body == with_facet_entity_again(&body),
                second_entity_is_facet,
                "{retail}"
            );
            assert_eq!(
                built_from_decoded(&body),
                with_facet_entity_again(&body),
                "{retail}"
            );
        }
        let flint = Bit8::Body(from_hex(RETAIL_FLINT));
        let request = flint.interaction().expect("a request");
        assert_eq!(
            Bit8::gather(
                request.target,
                request.target_entity,
                request.interaction,
                SINGLE_STONE
            ),
            Ok(flint)
        );
    }

    #[test]
    fn a_name_longer_than_the_longest_string_is_refused() {
        let request = InteractionRequest {
            target: [7; RAW_ID_LEN],
            target_entity: 1,
            interaction: 2,
            kind: TALK_KIND,
            gatherable: None,
        };
        let name = vec![b'a'; MAX_STRING as usize + 1];
        assert_eq!(
            Bit8::of_interaction(request, &name),
            Err(MessageError::CountTooLarge {
                count: MAX_STRING + 1,
                limit: MAX_STRING,
            })
        );
    }

    #[test]
    fn a_lore_note_names_its_title() {
        // Retail lore read (2026-09-18, 19:21:17): the first 89 of its 158 bytes.
        const RETAIL_LORE: &str = concat!(
            "53197aa7269658ee0570d26a6694afc5ee589626a77a1953c62f1d8915639c32",
            "2f2fee589625a77a19530000000000000000000000000000000000",
            "011c404b7562696b6972697342757264656e5f5469746c655f30315f3031"
        );
        let body = from_hex(RETAIL_LORE);
        assert_eq!(
            built_from_decoded(&body)[..body.len()],
            with_facet_entity_again(&body),
            "the builder writes the retail start"
        );
        let lore = Bit8::Body(body.clone());
        assert_eq!(
            lore.interaction().map(|request| request.kind),
            Some(LORE_KIND)
        );
        assert_eq!(
            lore.interaction_name().as_deref(),
            Some(&b"@KubikirisBurden_Title_01_01"[..])
        );
        assert_eq!(
            Bit8::Body(body[..NAME_LENGTH_AT + 3].to_vec()).interaction_name(),
            None,
            "a name cut short"
        );
        let input = message(vec![InputRecord {
            mask: 1 << 8,
            bit_8: Some(lore),
            ..InputRecord::default()
        }]);
        assert_eq!(input.interaction_name(), b"@KubikirisBurden_Title_01_01");
        assert!(message(Vec::new()).interaction_name().is_empty());
    }

    #[test]
    fn a_mask_that_does_not_match_the_fields_is_refused() {
        let record = InputRecord {
            mask: 1 << 7,
            ..InputRecord::default()
        };
        assert!(matches!(
            message(vec![record]).encode(),
            Err(MessageError::MaskMismatch { bit: 7 })
        ));
        let bad_end = InputRecord {
            after_position: Some((AFTER_POSITION_END, [0; AFTER_POSITION_LEN])),
            ..InputRecord::default()
        };
        assert!(message(vec![bad_end]).encode().is_err());
    }

    #[test]
    fn rows_that_the_mask_prefix_and_gate_do_not_hold_are_refused() {
        let position_only = || InputRecord {
            mask: 1 << 7,
            bit_7: Some(position()),
            ..InputRecord::default()
        };
        let gate_without_bit = InputRecord {
            row_4: Some(1),
            ..position_only()
        };
        assert_eq!(
            message(vec![gate_without_bit]).encode(),
            Err(MessageError::RowsMismatch)
        );
        let row_1_without_prefix = InputRecord {
            row_1: Some([1, 2, 3]),
            ..position_only()
        };
        assert_eq!(
            message(vec![row_1_without_prefix]).encode(),
            Err(MessageError::RowsMismatch)
        );
        let short_slots = InputRecord {
            slots: InputSlots {
                count: 3,
                values: vec![1],
                bytes: [0; 4],
            },
            ..position_only()
        };
        assert_eq!(
            message(vec![short_slots]).encode(),
            Err(MessageError::LengthMismatch { field: "slots" })
        );
        let odd_elements = InputRecord {
            elements_96: vec![0; ELEMENT_LENS[2] + 1],
            ..position_only()
        };
        assert_eq!(
            message(vec![odd_elements]).encode(),
            Err(MessageError::LengthMismatch { field: "elements" })
        );
    }

    #[test]
    fn a_short_body_or_bytes_left_over_are_errors() {
        let body = ClientInputMsg::position(position())
            .encode()
            .expect("encode");
        assert!(ClientInputMsg::decode(&body[..body.len() - 1]).is_err());
        let mut longer = body.clone();
        longer.push(0);
        assert!(matches!(
            ClientInputMsg::decode(&longer),
            Err(MessageError::TrailingBytes { left: 1 })
        ));
    }

    /// Live 2026-11-17: a pad player's body did not walk on the server; the client sends a
    /// pad's move as the left stick's scaled bytes, which the keys' default leaves at rest.
    #[test]
    fn the_attack_key_goes_down_at_its_press_or_its_first_hold() {
        const PRESS: AttackKeyBits = AttackKeyBits {
            pressed: true,
            held: false,
            released: false,
        };
        const HOLD: AttackKeyBits = AttackKeyBits {
            pressed: false,
            held: true,
            released: false,
        };
        const RELEASE: AttackKeyBits = AttackKeyBits {
            pressed: false,
            held: false,
            released: true,
        };
        assert!(PRESS.goes_down(false) && PRESS.goes_down(true));
        assert!(HOLD.goes_down(false), "a controller's trigger");
        assert!(!HOLD.goes_down(true), "a key held since its press");
        assert!(PRESS.down_after(false) && HOLD.down_after(false));
        assert!(!RELEASE.down_after(true));
        assert!(AttackKeyBits::default().down_after(true));
        assert!(!AttackKeyBits::default().down_after(false));
        assert!(PRESS.held_now() && HOLD.held_now());
        assert!(
            !AttackKeyBits::default().held_now(),
            "a record of a held key without its hold input"
        );
        assert!(!RELEASE.held_now());
    }

    #[test]
    fn the_left_stick_reads_its_scaled_bytes_and_rest_is_none() {
        const FULL_FORWARD: u8 = 255;
        const HALF_LEFT: u8 = 64;
        let with_bytes = |bytes: [u8; 4]| InputRecord {
            slots: InputSlots {
                bytes,
                ..InputSlots::default()
            },
            ..InputRecord::default()
        };
        assert_eq!(InputRecord::default().left_stick(), None, "keys only");
        assert_eq!(
            with_bytes([STICK_AT_REST, STICK_AT_REST, 0, FULL_FORWARD]).left_stick(),
            None,
            "the right stick turns the camera"
        );
        let [right, forward] = with_bytes([HALF_LEFT, FULL_FORWARD, STICK_AT_REST, STICK_AT_REST])
            .left_stick()
            .expect("moved");
        assert!((right + 0.5).abs() < f32::EPSILON, "{right}");
        assert!((forward - 0.992_187_5).abs() < f32::EPSILON, "{forward}");
        assert_eq!(
            ClientInputMsg::position(position()).records[0].left_stick(),
            None,
            "the test client's keys leave the sticks at rest"
        );
    }

    /// `record` with the mask `mask`: the fields of a filled record set beside a full one.
    fn with_mask(record: &InputRecord, mask: u32) -> InputRecord {
        InputRecord {
            mask,
            ..record.clone()
        }
    }

    #[test]
    fn the_retail_history_reads_back_full_and_is_written_again_to_the_same_bytes() {
        let body = crate::test_support::hex_bytes(RETAIL_HISTORY_SAMPLE);
        let retail = ClientInputMsg::decode(&body).expect("retail");
        let masks: Vec<u32> = retail.records.iter().map(|record| record.mask).collect();
        assert_eq!(masks, [0x08f3, 0x00d0, 0x0080]);
        let filled = retail.filled_records();
        // The older records take the flags, bit 1, the frame time and row 14 from the newest.
        for older in &filled[1..] {
            assert_eq!(older.bit_0, retail.records[0].bit_0);
            assert_eq!(older.bit_1, retail.records[0].bit_1);
            assert_eq!(older.bit_5, retail.records[0].bit_5);
            assert_eq!(older.row_14, Some(ROW_14_VALUE));
        }
        // The oldest takes bits 4 and 6 from the middle record, not from the newest.
        assert_eq!(filled[2].bit_4, retail.records[1].bit_4);
        assert_eq!(filled[2].bit_6, retail.records[1].bit_6);
        assert_ne!(filled[2].bit_4, retail.records[0].bit_4);
        let written = ClientInputMsg {
            component: retail.component,
            u64_at_8: retail.u64_at_8,
            head: retail.head.clone(),
            ..ClientInputMsg::history(filled)
        };
        assert_eq!(written.encode().expect("encode"), body);
    }

    #[test]
    fn the_history_leaves_out_what_the_record_before_holds_and_reads_back_full() {
        let newest = full_record();
        let middle = InputRecord {
            u16_after_mask: newest.u16_after_mask - 1,
            bit_4: Some(40),
            bit_6: Some([0.5, 0.25]),
            ..newest.clone()
        };
        let oldest = InputRecord {
            u16_after_mask: newest.u16_after_mask - 2,
            bit_7: InputPosition::from_metres(X + 1.0, Y, Z),
            ..middle.clone()
        };
        let full = vec![newest, middle, oldest];
        let input = ClientInputMsg::history(full.clone());
        assert_eq!(input.records[1].mask, 1 << BIT_4 | 1 << BIT_6);
        assert_eq!(input.records[2].mask, 1 << BIT_7);
        let read = ClientInputMsg::decode(&input.encode().expect("encode")).expect("decode");
        for (filled, full) in read.filled_records().iter().zip(&full) {
            assert_eq!(&with_mask(filled, full.mask), full);
        }
    }

    #[test]
    fn the_first_record_leaves_out_what_equals_the_cleared_record() {
        let record = InputRecord {
            bit_1: Some(0),
            bit_2: Some(false),
            bit_4: Some(4),
            ..InputRecord::frame(
                1,
                INPUT_FRAME_S,
                [0.0, 0.0],
                position(),
                &ClientControls::default(),
                &ClientControls::default(),
            )
        };
        let written = &ClientInputMsg::history(vec![record]).records[0];
        assert_eq!(
            (written.bit_1, written.bit_2, written.bit_6),
            (None, None, None)
        );
        assert_eq!(written.bit_4, Some(4));
        let row_14 = RowBits::new(Carried {
            prefix: KEYBOARD_FLAGS,
            gate: 0,
        })
        .row_14;
        assert_eq!(
            written.mask,
            1 << BIT_0 | 1 << BIT_4 | 1 << BIT_5 | 1 << BIT_7 | 1 << row_14
        );
    }

    #[test]
    fn a_keyboard_frame_record_has_the_fields_of_a_retail_newest_record() {
        let retail = ClientInputMsg::decode(&crate::test_support::hex_bytes(RETAIL_HISTORY_SAMPLE))
            .expect("retail");
        let record = InputRecord::frame(
            1,
            INPUT_FRAME_S,
            [0.5, 0.25],
            position(),
            &ClientControls::default(),
            &ClientControls::default(),
        );
        // The retail newest record also holds bits 1 and 4, whose meaning is Unknown.
        let unknown = 1 << BIT_1 | 1 << BIT_4;
        assert_eq!(record.mask, retail.records[0].mask & !unknown);
        assert_eq!(record.bit_0, retail.records[0].bit_0);
        assert_eq!(
            record.bit_5.map(f32::to_bits),
            retail.records[0].bit_5.map(f32::to_bits)
        );
        let read = ClientInputMsg::decode(&message(vec![record.clone()]).encode().expect("encode"))
            .expect("decode");
        assert_eq!(read.records, [record]);
    }

    #[test]
    fn the_history_sends_at_most_its_longest_list() {
        let records = (0..=MAX_HISTORY_RECORDS)
            .map(|older| {
                let counter = u16::try_from(MAX_HISTORY_RECORDS - older).expect("small");
                InputRecord {
                    u16_after_mask: counter,
                    ..full_record()
                }
            })
            .collect();
        assert_eq!(
            ClientInputMsg::history(records).records.len(),
            MAX_HISTORY_RECORDS
        );
    }

    #[test]
    fn an_older_record_takes_a_gated_row_it_leaves_out_from_the_record_before() {
        // The newer record sets the gate and its row 5 block; the older one, with the gate
        // carried, leaves both out and holds them as the newer one's.
        let newer = InputRecord {
            row_4: Some(GATE),
            row_5_block: Some([9; ROW_5_BLOCK_LEN]),
            ..InputRecord::frame(
                2,
                INPUT_FRAME_S,
                [0.5, 0.25],
                position(),
                &ClientControls::default(),
                &ClientControls::default(),
            )
        };
        let older = InputRecord {
            u16_after_mask: 1,
            ..newer.clone()
        };
        let input = ClientInputMsg::history(vec![newer.clone(), older]);
        let read = ClientInputMsg::decode(&input.encode().expect("encode")).expect("decode");
        assert_eq!(read.records[1].mask, 0);
        let filled = &read.filled_records()[1];
        assert_eq!(
            (filled.row_4, filled.row_5_block),
            (newer.row_4, newer.row_5_block)
        );
    }

    proptest! {
        #[test]
        fn random_bodies_never_panic(body in proptest::collection::vec(any::<u8>(), 0..400)) {
            let _ = ClientInputMsg::decode(&body);
        }
    }
}

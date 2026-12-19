// SPDX-License-Identifier: AGPL-3.0-or-later
//! The byte edits of a recorded retail client message. The bot sends a recorded message as it
//! was sent; it never encodes one again. It changes only these fields:
//!
//! - R1: the own entity at body bytes 8..16 and the target at body bytes 0..8 (the facet header,
//!   two big-endian `u64`s: `nw_messages::facet` module text). A main-entity target is
//!   `entity + component`; a child target is `(entity ^ child) + component`. The form is the
//!   one whose component is a known target constant of the player entity ([`target_form`]).
//! - R2: the CRC of the framed message, by `nw_reflect::encode_client_message` (the length does
//!   not change).
//! - R3: the echo fields: the phasing sequence of 6745, the client context of 5181, and the
//!   throttle flag of 998, which is sent only when ours equals the recorded one.
//!
//! Every other byte is sent as recorded ([`SENT_AS_RECORDED`]).

use nw_capture::{CLIENT_TO_SERVER, RawMessage};
use nw_messages::client_options::{
    ACK_PHASING_TYPE_INDEX, BANDWIDTH_MODE_TYPE_INDEX, CULL_LIMIT_TYPE_INDEX,
};
use nw_messages::facet::{
    ACK_LEVEL_INFO_TYPE_INDEX, CANCEL_INTERACTION_TYPE_INDEX, LOOKING_THROUGH_LOADOUT_TYPE_INDEX,
    SET_INPUTS_THROTTLED_TYPE_INDEX, SET_OBJECTIVE_AUTO_PIN_TYPE_INDEX,
    TERRITORY_ENTERED_TYPE_INDEX, TERRITORY_EXITED_TYPE_INDEX, UI_SCREEN_OPENED_TYPE_INDEX,
    UPDATE_TRACKED_OBJECTIVES_TYPE_INDEX, component,
};
use nw_messages::guild_lookup::REQUEST_GET_GUILDS_TYPE_INDEX;
use nw_messages::player_data::REQUEST_GET_PLAYERS_TYPE_INDEX;
use nw_messages::points_client::{
    APPLY_ABILITY_POINTS_TYPE_INDEX, ASSIGN_POOL_POINTS_TYPE_INDEX,
    CHANGE_MAPPED_ABILITY_TYPE_INDEX, MASTERY_TREE_RESPEC_TYPE_INDEX,
};
use nw_messages::{ClientFacetMsg, ClientOptionMsg, RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX};
use nw_reflect::{
    CLIENT_SESSION_LEN, Envelope, EnvelopeError, FramingError, PING_MSG_TYPE_INDEX,
    decode_client_message, encode_client_message,
};
use thiserror::Error;

/// Type index of the anti-cheat `UpdateMsg` from the client (capture index, `type` lines:
/// `C 6483 UpdateMsg`): its answer to the server's 6484. Never sent from a recording.
pub const ANTI_CHEAT_UPDATE_TYPE_INDEX: u64 = 6483;
/// Bytes of the facet header: the target, then the entity (`nw_messages::FacetHeader`).
pub const FACET_HEADER_LEN: usize = 16;
/// Where the target sits in a facet body.
const TARGET_AT: std::ops::Range<usize> = 0..8;
/// Where the entity sits in a facet body.
const ENTITY_AT: std::ops::Range<usize> = 8..FACET_HEADER_LEN;

/// The recorded client message types a window may hold; each is sent with R1 and R2 only. The
/// weapon mastery calls (assign a point, apply the points, map an ability, reset a tree) change
/// what the weapon can do, so a window replays them as the player made them.
pub const RECORDED_TYPES: [u64; 16] = [
    RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX,
    UI_SCREEN_OPENED_TYPE_INDEX,
    SET_OBJECTIVE_AUTO_PIN_TYPE_INDEX,
    UPDATE_TRACKED_OBJECTIVES_TYPE_INDEX,
    BANDWIDTH_MODE_TYPE_INDEX,
    CULL_LIMIT_TYPE_INDEX,
    LOOKING_THROUGH_LOADOUT_TYPE_INDEX,
    TERRITORY_EXITED_TYPE_INDEX,
    TERRITORY_ENTERED_TYPE_INDEX,
    CANCEL_INTERACTION_TYPE_INDEX,
    REQUEST_GET_PLAYERS_TYPE_INDEX,
    REQUEST_GET_GUILDS_TYPE_INDEX,
    ASSIGN_POOL_POINTS_TYPE_INDEX,
    APPLY_ABILITY_POINTS_TYPE_INDEX,
    CHANGE_MAPPED_ABILITY_TYPE_INDEX,
    MASTERY_TREE_RESPEC_TYPE_INDEX,
];

/// The parts of a sent message that keep their recorded bytes and whose meaning is Unknown.
pub const SENT_AS_RECORDED: [&str; 8] = [
    "the 16 session bytes of every client message",
    "the 1589 head steps 1 to 17",
    "the 1589 record counter (u16 after the mask; kept on purpose, the match key)",
    "the 1589 frame time (mask bit 5)",
    "the 1589 view (mask bit 6)",
    "the 1589 position (mask bit 7)",
    "the 1589 rows 1, 6 and 10 to 16",
    "every body byte after the facet header of the other recorded types",
];

/// What the bot does with a client message type of a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageClass {
    /// Sent from the recording with R1 and R2 ([`RECORDED_TYPES`]).
    Recorded,
    /// Not sent from the recording: the live client answers our server's ping.
    Live,
    /// Sent with an echo field of ours (R3).
    Echo(EchoKind),
    /// Never sent ([`ANTI_CHEAT_UPDATE_TYPE_INDEX`]).
    Dropped,
}

/// The echo field of an echo type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoKind {
    /// 6745: the sequence of our matching 6310 ([`echo_phasing_ack`]).
    PhasingAck,
    /// 5181: the client context of our 1635 ([`echo_level_context`]).
    LevelContext,
    /// 998: sent as recorded only when our throttle equals the recorded one
    /// ([`throttle_echo`]).
    InputsThrottled,
}

/// What the bot does with `type_index`; `None` for a type outside the allow table (a window
/// that holds one is refused).
pub fn class_of(type_index: u64) -> Option<MessageClass> {
    match type_index {
        PING_MSG_TYPE_INDEX => Some(MessageClass::Live),
        ACK_PHASING_TYPE_INDEX => Some(MessageClass::Echo(EchoKind::PhasingAck)),
        ACK_LEVEL_INFO_TYPE_INDEX => Some(MessageClass::Echo(EchoKind::LevelContext)),
        SET_INPUTS_THROTTLED_TYPE_INDEX => Some(MessageClass::Echo(EchoKind::InputsThrottled)),
        ANTI_CHEAT_UPDATE_TYPE_INDEX => Some(MessageClass::Dropped),
        other if RECORDED_TYPES.contains(&other) => Some(MessageClass::Recorded),
        _ => None,
    }
}

/// The target constants of components on the player's main entity: target = entity +
/// constant. Each is Observed in retail headers (see its doc in `nw-messages`).
const MAIN_COMPONENTS: [u64; 28] = [
    component::TIME,
    component::PLAYER,
    component::PLAYER_CUTSCENE,
    component::GRID_TRACKING,
    component::DAMAGE_RECEIVER,
    component::INTERACTOR,
    component::AI_TARGETABLE,
    component::CRAFTING,
    component::ACTION_LIST,
    component::HOMING,
    component::GAME_MODE_PARTICIPANT,
    component::ENTITLEMENT,
    nw_messages::travel::component::PLAYER_HOUSING,
    nw_messages::travel::component::UNSTUCK,
    nw_messages::travel::component::CAMPING,
    nw_messages::travel::BUILDER_COMPONENT,
    nw_messages::MOUNT_FACET,
    nw_messages::PLAYER_QUICK_COURSE_FACET,
    nw_messages::FISHING_FACET,
    nw_messages::PLAYER_ARENA_FACET,
    nw_messages::p2p_trade::P2P_TRADE_COMPONENT,
    nw_messages::meta_achievements::META_ACHIEVEMENT_COMPONENT,
    nw_messages::contracts::CONTRACTS_COMPONENT,
    nw_messages::TERRITORY_INTERACTOR_COMPONENT,
    nw_messages::INVENTORIES,
    nw_messages::objectives::OBJECTIVES_TARGET,
    nw_messages::ATTRIBUTE_TARGET,
    nw_messages::conversation_client::CONVERSATION_COMPONENT,
];

/// The child entities (the XOR of their `Id` with the main entity's) and the target constants
/// of the components on them: target = (entity ^ child) + constant.
const CHILD_COMPONENTS: [(u64, u64); 18] = [
    (component::STATS_CHILD, component::STATUS_EFFECTS),
    (component::STATS_CHILD, component::VITALS),
    (component::WHISPER_CHILD, component::WHISPER_PLAYER),
    (component::GLOBAL_STORAGE_CHILD, component::GLOBAL_STORAGE),
    (
        nw_messages::travel::component::WAYPOINTS_CHILD,
        nw_messages::travel::component::WAYPOINTS,
    ),
    (
        nw_messages::social::SOCIAL_CHILD,
        nw_messages::social::CHAT_COMPONENT,
    ),
    (
        nw_messages::social::SOCIAL_CHILD,
        nw_messages::social::SOCIAL_COMPONENT,
    ),
    (
        nw_messages::social::SOCIAL_CHILD,
        nw_messages::social::GROUPS_COMPONENT,
    ),
    (
        nw_messages::social::SOCIAL_CHILD,
        nw_messages::social::GUILDS_COMPONENT,
    ),
    (
        nw_messages::social::SOCIAL_CHILD,
        nw_messages::generic_invite::GENERIC_INVITE_COMPONENT,
    ),
    (
        nw_messages::social::VOICE_CHILD,
        nw_messages::social::VOICE_CHAT_COMPONENT,
    ),
    (nw_messages::MUSIC_CHILD, nw_messages::MUSIC_FACET),
    (
        nw_messages::GAME_EVENTS_CHILD,
        nw_messages::EVENT_NOTIFICATION_COMPONENT,
    ),
    (
        nw_messages::item_calls::PAPERDOLL_CHILD,
        nw_messages::item_calls::PAPERDOLL,
    ),
    (
        nw_messages::item_calls::PAPERDOLL_CHILD,
        nw_messages::item_calls::CONTAINER,
    ),
    (nw_messages::TRANSMOG_CHILD, nw_messages::TRANSMOG),
    (
        nw_messages::GAME_EVENTS_CHILD,
        nw_messages::points_client::PROGRESSION_POINT_TARGET,
    ),
    (
        component::STATS_CHILD,
        nw_messages::points_client::ABILITY_TARGET,
    ),
];

/// The two entities of R1: the recorded one and the one it becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    /// The entity the recording names (its own entity).
    pub from: u64,
    /// The entity the sent message names.
    pub to: u64,
}

/// How a target is made from the entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetForm {
    /// `entity + component`.
    Main {
        /// The component constant.
        component: u64,
    },
    /// `(entity ^ child) + component`.
    Child {
        /// The child XOR.
        child: u64,
        /// The component constant.
        component: u64,
    },
}

impl TargetForm {
    /// The target of this form for `entity`.
    pub const fn target_of(self, entity: u64) -> u64 {
        match self {
            Self::Main { component } => entity.wrapping_add(component),
            Self::Child { child, component } => (entity ^ child).wrapping_add(component),
        }
    }
}

/// Why a message cannot be changed.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RewriteError {
    /// The payload is not a framed client message with a valid CRC.
    #[error("framing: {0}")]
    Framing(#[from] FramingError),
    /// The envelope does not read.
    #[error("envelope: {0}")]
    Envelope(#[from] EnvelopeError),
    /// The message type is an inline UUID.
    #[error("the message type is an inline UUID")]
    InlineType,
    /// The body is shorter than a facet header.
    #[error("the body of type {type_index} has {len} bytes, no facet header")]
    NoFacetHeader {
        /// The type.
        type_index: u64,
        /// Body bytes.
        len: usize,
    },
    /// The header names another entity than the recorded own entity.
    #[error("the header entity {entity:#018x} is not the own entity {own:#018x}")]
    NotOwnEntity {
        /// The header entity.
        entity: u64,
        /// The recorded own entity.
        own: u64,
    },
    /// No single known component gives the target: cannot yet change it.
    #[error("cannot yet: target form of {target:#018x} (target less entity {less:#018x})")]
    TargetForm {
        /// The target.
        target: u64,
        /// The target less the entity.
        less: u64,
    },
    /// An echo was asked of a message of another type.
    #[error("type {type_index} is not the echo type {expected}")]
    WrongType {
        /// The message type.
        type_index: u64,
        /// The echo type.
        expected: u64,
    },
    /// An echo body does not read with its `nw-messages` reader.
    #[error("the body of type {type_index} does not read: {reason}")]
    Body {
        /// The message type.
        type_index: u64,
        /// The reader's error.
        reason: String,
    },
    /// The connection sends no 1589, so its own entity is not known.
    #[error("the connection sends no 1589")]
    NoInput,
    /// The 1589 bodies of a connection name more than one entity.
    #[error("record {record}: the 1589 entity {other:#018x} is not the first one {first:#018x}")]
    EntityNotConstant {
        /// The first entity.
        first: u64,
        /// Another one.
        other: u64,
        /// The record of the other one.
        record: u32,
    },
}

/// The form of `target` for `entity`: the one known component that gives it.
///
/// # Errors
///
/// Returns [`RewriteError::TargetForm`] when no known component, or more than one, gives it.
pub fn target_form(target: u64, entity: u64) -> Result<TargetForm, RewriteError> {
    let mains = MAIN_COMPONENTS
        .into_iter()
        .map(|component| TargetForm::Main { component });
    let children = CHILD_COMPONENTS
        .into_iter()
        .map(|(child, component)| TargetForm::Child { child, component });
    let mut found = mains
        .chain(children)
        .filter(|form| form.target_of(entity) == target);
    match (found.next(), found.next()) {
        (Some(form), None) => Ok(form),
        _ => Err(RewriteError::TargetForm {
            target,
            less: target.wrapping_sub(entity),
        }),
    }
}

/// A framed client message opened for byte edits.
struct Opened {
    session: [u8; CLIENT_SESSION_LEN],
    envelope: Vec<u8>,
    body_at: usize,
    type_index: u64,
}

impl Opened {
    /// Opens `payload`; its CRC and length must be right.
    fn of(payload: &[u8]) -> Result<Self, RewriteError> {
        let framed = decode_client_message(payload)?;
        let envelope = Envelope::decode(framed.envelope)?;
        let type_index = envelope.type_index().ok_or(RewriteError::InlineType)?;
        Ok(Self {
            session: framed.session,
            body_at: framed.envelope.len() - envelope.body.len(),
            envelope: framed.envelope.to_vec(),
            type_index,
        })
    }

    fn body(&self) -> &[u8] {
        &self.envelope[self.body_at..]
    }

    fn body_mut(&mut self) -> &mut [u8] {
        &mut self.envelope[self.body_at..]
    }

    /// The facet header word at `range` of the body.
    fn word(&self, range: std::ops::Range<usize>) -> Result<u64, RewriteError> {
        self.body()
            .get(range)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_be_bytes)
            .ok_or(RewriteError::NoFacetHeader {
                type_index: self.type_index,
                len: self.body().len(),
            })
    }

    /// R1: the own entity and the target.
    fn change_entity(&mut self, identity: Identity) -> Result<(), RewriteError> {
        let entity = self.word(ENTITY_AT)?;
        if entity != identity.from {
            return Err(RewriteError::NotOwnEntity {
                entity,
                own: identity.from,
            });
        }
        let target = self.word(TARGET_AT)?;
        let form = target_form(target, identity.from)?;
        let body = self.body_mut();
        body[TARGET_AT].copy_from_slice(&form.target_of(identity.to).to_be_bytes());
        body[ENTITY_AT].copy_from_slice(&identity.to.to_be_bytes());
        Ok(())
    }

    fn expect_type(&self, expected: u64) -> Result<(), RewriteError> {
        if self.type_index == expected {
            Ok(())
        } else {
            Err(RewriteError::WrongType {
                type_index: self.type_index,
                expected,
            })
        }
    }

    fn body_error(&self, reason: String) -> RewriteError {
        RewriteError::Body {
            type_index: self.type_index,
            reason,
        }
    }

    /// R2: the framed message with its CRC made again.
    fn close(self) -> Result<Vec<u8>, RewriteError> {
        Ok(encode_client_message(&self.session, &self.envelope)?)
    }
}

/// R1 and R2: `payload` with the own entity and the target of `identity.to`.
///
/// # Errors
///
/// Returns [`RewriteError`] when the message does not read, its header names another entity
/// than `identity.from`, or its target form is not known.
pub fn rewrite_own_entity(payload: &[u8], identity: Identity) -> Result<Vec<u8>, RewriteError> {
    let mut opened = Opened::of(payload)?;
    opened.change_entity(identity)?;
    opened.close()
}

/// An echo field: the recorded value, ours, and the message to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Echoed {
    /// The recorded value.
    pub retail: u8,
    /// Our value.
    pub ours: u8,
    /// The framed message with R1, R3 and R2.
    pub payload: Vec<u8>,
}

/// R1, R3 and R2 of a 6745 phasing ack: its sequence (the last body byte,
/// `ClientOptionMsg::PhasingAck`) becomes `our_sequence`, the sequence of our matching 6310.
///
/// # Errors
///
/// Returns [`RewriteError`] when the message is not a 6745 that reads, or R1 fails.
pub fn echo_phasing_ack(
    payload: &[u8],
    identity: Identity,
    our_sequence: u8,
) -> Result<Echoed, RewriteError> {
    let opened = Opened::of(payload)?;
    opened.expect_type(ACK_PHASING_TYPE_INDEX)?;
    let retail = match ClientOptionMsg::decode(ACK_PHASING_TYPE_INDEX, opened.body()) {
        Some(Ok(ClientOptionMsg::PhasingAck { sequence, .. })) => sequence,
        other => return Err(opened.body_error(format!("{other:?}"))),
    };
    echo_last_byte(opened, identity, retail, our_sequence)
}

/// R1, R3 and R2 of a 5181 level ack: its client context (the last body byte,
/// `ClientFacetMsg::AckLevelInfo`) becomes `our_context`, the client context of our 1635.
///
/// # Errors
///
/// Returns [`RewriteError`] when the message is not a 5181 that reads, or R1 fails.
pub fn echo_level_context(
    payload: &[u8],
    identity: Identity,
    our_context: u8,
) -> Result<Echoed, RewriteError> {
    let opened = Opened::of(payload)?;
    opened.expect_type(ACK_LEVEL_INFO_TYPE_INDEX)?;
    let retail = match ClientFacetMsg::decode(ACK_LEVEL_INFO_TYPE_INDEX, opened.body()) {
        Some(Ok(ClientFacetMsg::AckLevelInfo { client_context, .. })) => client_context,
        other => return Err(opened.body_error(format!("{other:?}"))),
    };
    echo_last_byte(opened, identity, retail, our_context)
}

/// R1, then the last body byte (the reader of the type read it as the last field), then R2.
fn echo_last_byte(
    mut opened: Opened,
    identity: Identity,
    retail: u8,
    ours: u8,
) -> Result<Echoed, RewriteError> {
    opened.change_entity(identity)?;
    if let Some(last) = opened.body_mut().last_mut() {
        *last = ours;
    }
    Ok(Echoed {
        retail,
        ours,
        payload: opened.close()?,
    })
}

/// What the bot does with a recorded 998.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThrottleEcho {
    /// Our throttle equals the recorded one: the message with R1 and R2.
    Send(Vec<u8>),
    /// They differ: held, and the report names both.
    Hold {
        /// The recorded throttle flag.
        retail: bool,
        /// Ours.
        ours: bool,
    },
}

/// R3 of a 998 `SetInputsThrottled`: the client sends it when the server's throttle bit
/// changes, with the bit's new value (`nw_messages::alc` data bits note: all 27 retail toggles
/// followed the server's value), so the recorded flag is retail's bit at that time. The bot
/// sends it only when `our_throttled`, our server's bit then, equals it.
///
/// # Errors
///
/// Returns [`RewriteError`] when the message is not a 998 that reads, or R1 fails.
pub fn throttle_echo(
    payload: &[u8],
    identity: Identity,
    our_throttled: bool,
) -> Result<ThrottleEcho, RewriteError> {
    let mut opened = Opened::of(payload)?;
    opened.expect_type(SET_INPUTS_THROTTLED_TYPE_INDEX)?;
    let retail = match ClientFacetMsg::decode(SET_INPUTS_THROTTLED_TYPE_INDEX, opened.body()) {
        Some(Ok(ClientFacetMsg::SetInputsThrottled { throttled, .. })) => throttled,
        other => return Err(opened.body_error(format!("{other:?}"))),
    };
    if retail != our_throttled {
        return Ok(ThrottleEcho::Hold {
            retail,
            ours: our_throttled,
        });
    }
    opened.change_entity(identity)?;
    Ok(ThrottleEcho::Send(opened.close()?))
}

/// The type and the envelope body of a framed client message (its CRC and length checked).
///
/// # Errors
///
/// Returns [`RewriteError`] when the message or its envelope does not read, or its type is an
/// inline UUID.
pub fn client_message(payload: &[u8]) -> Result<(u64, Vec<u8>), RewriteError> {
    let opened = Opened::of(payload)?;
    Ok((opened.type_index, opened.body().to_vec()))
}

/// The recorded own entity of a connection: the entity of its first 1589 (body bytes 8..16).
/// Self-check: every 1589 of the connection names the same one.
///
/// # Errors
///
/// Returns [`RewriteError::NoInput`] when the connection sends no 1589 that reads,
/// [`RewriteError::EntityNotConstant`] when two of them differ, and
/// [`RewriteError::NoFacetHeader`] for a 1589 body shorter than the header.
pub fn own_entity(messages: &[RawMessage]) -> Result<u64, RewriteError> {
    let mut first = None;
    for message in messages
        .iter()
        .filter(|message| message.direction == CLIENT_TO_SERVER)
    {
        let Ok(opened) = Opened::of(&message.payload) else {
            continue;
        };
        if opened.type_index != RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX {
            continue;
        }
        let entity = opened.word(ENTITY_AT)?;
        match first {
            None => first = Some(entity),
            Some(first) if first != entity => {
                return Err(RewriteError::EntityNotConstant {
                    first,
                    other: entity,
                    record: message.record,
                });
            }
            Some(_) => {}
        }
    }
    first.ok_or(RewriteError::NoInput)
}

#[cfg(test)]
mod tests {
    use nw_messages::FacetHeader;

    use super::*;
    use crate::test_data::{
        ENTITY, OTHER_ENTITY, SESSION, framed, input_body, main_header, with_header,
    };

    const PHASING_SEQUENCE: u8 = 4;
    const OUR_SEQUENCE: u8 = 9;
    const LEVEL_CONTEXT: u8 = 3;
    const OUR_CONTEXT: u8 = 5;
    const CULL_PERCENT: u8 = 80;
    /// A target constant no table knows.
    const UNKNOWN_COMPONENT: u64 = 0x1111_2222_3333_4444;

    /// The facet header (target, entity) of a framed client message.
    fn header_of(payload: &[u8]) -> Result<(u64, u64), RewriteError> {
        let opened = Opened::of(payload)?;
        Ok((opened.word(TARGET_AT)?, opened.word(ENTITY_AT)?))
    }

    /// R2 alone: `payload` framed again with no change (the envelope is not read).
    fn reframe(payload: &[u8]) -> Result<Vec<u8>, RewriteError> {
        let framed = decode_client_message(payload)?;
        Ok(encode_client_message(&framed.session, framed.envelope)?)
    }

    fn there_and_back(payload: &[u8]) {
        let there = Identity {
            from: ENTITY,
            to: OTHER_ENTITY,
        };
        let changed = rewrite_own_entity(payload, there).expect("R1");
        let read = decode_client_message(&changed).expect("the CRC is right");
        assert_eq!(read.session, SESSION, "the session bytes are kept");
        assert_eq!(changed.len(), payload.len(), "the length does not change");
        let (target, entity) = header_of(&changed).expect("header");
        assert_eq!(entity, OTHER_ENTITY);
        let (old_target, _) = header_of(payload).expect("header");
        let form = target_form(old_target, ENTITY).expect("form");
        assert_eq!(target, form.target_of(OTHER_ENTITY));
        let back = Identity {
            from: OTHER_ENTITY,
            to: ENTITY,
        };
        assert_eq!(rewrite_own_entity(&changed, back).expect("R1"), payload);
    }

    #[test]
    fn the_allow_table_classes() {
        assert_eq!(
            class_of(RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX),
            Some(MessageClass::Recorded)
        );
        assert_eq!(class_of(PING_MSG_TYPE_INDEX), Some(MessageClass::Live));
        assert_eq!(
            class_of(ACK_PHASING_TYPE_INDEX),
            Some(MessageClass::Echo(EchoKind::PhasingAck))
        );
        assert_eq!(
            class_of(ANTI_CHEAT_UPDATE_TYPE_INDEX),
            Some(MessageClass::Dropped)
        );
        assert_eq!(class_of(nw_messages::facet::EQUIP_ITEM_TYPE_INDEX), None);
    }

    /// A weapon point a player assigned in the window reaches the server: the mastery calls are
    /// recorded types, and each goes to a known child target of the player.
    #[test]
    fn the_weapon_mastery_calls_are_replayed() {
        use nw_messages::points_client::{ABILITY_TARGET, PROGRESSION_POINT_TARGET};
        for (type_index, target) in [
            (ASSIGN_POOL_POINTS_TYPE_INDEX, PROGRESSION_POINT_TARGET),
            (APPLY_ABILITY_POINTS_TYPE_INDEX, ABILITY_TARGET),
            (CHANGE_MAPPED_ABILITY_TYPE_INDEX, ABILITY_TARGET),
            (MASTERY_TREE_RESPEC_TYPE_INDEX, ABILITY_TARGET),
        ] {
            assert_eq!(
                class_of(type_index),
                Some(MessageClass::Recorded),
                "{type_index}"
            );
            assert!(
                CHILD_COMPONENTS
                    .iter()
                    .any(|(_, component)| *component == target),
                "{type_index}"
            );
        }
    }

    #[test]
    fn a_main_and_a_child_target_each_have_one_form() {
        assert_eq!(
            target_form(ENTITY.wrapping_add(component::PLAYER), ENTITY),
            Ok(TargetForm::Main {
                component: component::PLAYER
            })
        );
        let objectives = nw_messages::objectives::OBJECTIVES_TARGET;
        assert_eq!(
            target_form(ENTITY.wrapping_add(objectives), ENTITY),
            Ok(TargetForm::Main {
                component: objectives
            })
        );
        // The retail attribute spend (1502) of a 2026-10-05 capture.
        const SPEND_ENTITY: u64 = 15_578_133_909_806_167_780;
        const SPEND_TARGET: u64 = 2_787_954_804_137_453_025;
        assert_eq!(
            target_form(SPEND_TARGET, SPEND_ENTITY),
            Ok(TargetForm::Main {
                component: nw_messages::ATTRIBUTE_TARGET
            })
        );
        // The retail weapon point (1112) and ability map (2701) of a 2026-09-27 capture.
        const TREE_ENTITY: u64 = 16_379_051_929_854_637_260;
        assert_eq!(
            target_form(12_344_522_775_171_595_500, TREE_ENTITY),
            Ok(TargetForm::Child {
                child: nw_messages::GAME_EVENTS_CHILD,
                component: nw_messages::points_client::PROGRESSION_POINT_TARGET,
            })
        );
        assert_eq!(
            target_form(11_669_514_214_410_304_528, TREE_ENTITY),
            Ok(TargetForm::Child {
                child: component::STATS_CHILD,
                component: nw_messages::points_client::ABILITY_TARGET,
            })
        );
        let child = TargetForm::Child {
            child: component::STATS_CHILD,
            component: component::VITALS,
        };
        assert_eq!(target_form(child.target_of(ENTITY), ENTITY), Ok(child));
        let invite = TargetForm::Child {
            child: nw_messages::social::SOCIAL_CHILD,
            component: nw_messages::generic_invite::GENERIC_INVITE_COMPONENT,
        };
        assert_eq!(target_form(invite.target_of(ENTITY), ENTITY), Ok(invite));
        assert!(matches!(
            target_form(ENTITY.wrapping_add(UNKNOWN_COMPONENT), ENTITY),
            Err(RewriteError::TargetForm {
                less: UNKNOWN_COMPONENT,
                ..
            })
        ));
    }

    #[test]
    fn reframing_gives_the_same_bytes() {
        let payload = framed(RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX, input_body(ENTITY));
        assert_eq!(reframe(&payload).expect("R2"), payload);
        let mut broken = payload.clone();
        broken[0] ^= 1;
        assert!(matches!(reframe(&broken), Err(RewriteError::Framing(_))));
    }

    #[test]
    fn the_same_entity_gives_the_same_bytes() {
        let payload = framed(RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX, input_body(ENTITY));
        let same = Identity {
            from: ENTITY,
            to: ENTITY,
        };
        assert_eq!(rewrite_own_entity(&payload, same).expect("R1"), payload);
    }

    #[test]
    fn an_input_goes_to_another_entity_and_back() {
        there_and_back(&framed(
            RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX,
            input_body(ENTITY),
        ));
    }

    #[test]
    fn a_child_target_goes_to_another_entity_and_back() {
        let child = TargetForm::Child {
            child: nw_messages::social::SOCIAL_CHILD,
            component: nw_messages::social::GUILDS_COMPONENT,
        };
        let header = FacetHeader {
            target: child.target_of(ENTITY),
            entity: ENTITY,
        };
        there_and_back(&framed(
            REQUEST_GET_GUILDS_TYPE_INDEX,
            // A request id, then a count of no guild.
            with_header(header, &[0; nw_messages::RAW_ID_LEN + 1]),
        ));
    }

    #[test]
    fn another_entity_or_an_unknown_target_is_refused() {
        let identity = Identity {
            from: ENTITY,
            to: OTHER_ENTITY,
        };
        let other = framed(
            CULL_LIMIT_TYPE_INDEX,
            with_header(
                main_header(component::PLAYER, OTHER_ENTITY),
                &[CULL_PERCENT],
            ),
        );
        assert!(matches!(
            rewrite_own_entity(&other, identity),
            Err(RewriteError::NotOwnEntity { .. })
        ));
        let unknown = framed(
            CULL_LIMIT_TYPE_INDEX,
            with_header(main_header(UNKNOWN_COMPONENT, ENTITY), &[CULL_PERCENT]),
        );
        assert!(matches!(
            rewrite_own_entity(&unknown, identity),
            Err(RewriteError::TargetForm { .. })
        ));
        let short = framed(CULL_LIMIT_TYPE_INDEX, vec![CULL_PERCENT]);
        assert!(matches!(
            rewrite_own_entity(&short, identity),
            Err(RewriteError::NoFacetHeader { .. })
        ));
    }

    #[test]
    fn a_phasing_ack_takes_our_sequence() {
        let identity = Identity {
            from: ENTITY,
            to: OTHER_ENTITY,
        };
        let payload = framed(
            ACK_PHASING_TYPE_INDEX,
            with_header(
                main_header(component::GRID_TRACKING, ENTITY),
                &[PHASING_SEQUENCE],
            ),
        );
        let echoed = echo_phasing_ack(&payload, identity, OUR_SEQUENCE).expect("echo");
        assert_eq!(
            (echoed.retail, echoed.ours),
            (PHASING_SEQUENCE, OUR_SEQUENCE)
        );
        let read = decode_client_message(&echoed.payload).expect("the CRC is right");
        assert!(read.envelope.ends_with(&[OUR_SEQUENCE]));
        assert_eq!(header_of(&echoed.payload).expect("header").1, OTHER_ENTITY);
        assert!(matches!(
            echo_level_context(&payload, identity, OUR_CONTEXT),
            Err(RewriteError::WrongType { .. })
        ));
    }

    #[test]
    fn a_level_ack_takes_our_client_context() {
        let identity = Identity {
            from: ENTITY,
            to: ENTITY,
        };
        let payload = framed(
            ACK_LEVEL_INFO_TYPE_INDEX,
            with_header(main_header(component::PLAYER, ENTITY), &[LEVEL_CONTEXT]),
        );
        let echoed = echo_level_context(&payload, identity, OUR_CONTEXT).expect("echo");
        assert_eq!((echoed.retail, echoed.ours), (LEVEL_CONTEXT, OUR_CONTEXT));
        let back = echo_level_context(&echoed.payload, identity, LEVEL_CONTEXT).expect("echo");
        assert_eq!(back.payload, payload);
    }

    #[test]
    fn a_throttle_is_sent_only_when_ours_equals_retail() {
        let identity = Identity {
            from: ENTITY,
            to: ENTITY,
        };
        let payload = framed(
            SET_INPUTS_THROTTLED_TYPE_INDEX,
            with_header(main_header(component::ACTION_LIST, ENTITY), &[1]),
        );
        assert_eq!(
            throttle_echo(&payload, identity, true),
            Ok(ThrottleEcho::Send(payload.clone()))
        );
        assert_eq!(
            throttle_echo(&payload, identity, false),
            Ok(ThrottleEcho::Hold {
                retail: true,
                ours: false
            })
        );
    }

    #[test]
    fn the_own_entity_is_that_of_the_first_input_and_must_stay() {
        let message = |record: u32, entity: u64| RawMessage {
            record,
            time_ms: 0,
            direction: CLIENT_TO_SERVER,
            channel: 0,
            reliable: true,
            payload: framed(RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX, input_body(entity)),
        };
        assert_eq!(
            own_entity(&[message(0, ENTITY), message(1, ENTITY)]),
            Ok(ENTITY)
        );
        assert_eq!(
            own_entity(&[message(0, ENTITY), message(1, OTHER_ENTITY)]),
            Err(RewriteError::EntityNotConstant {
                first: ENTITY,
                other: OTHER_ENTITY,
                record: 1,
            })
        );
        assert_eq!(own_entity(&[]), Err(RewriteError::NoInput));
    }

    /// 5.1 and 5.3 on retail bytes: for every connection of five retail ledgers, R2 alone and
    /// R1 from the own entity to itself give the recorded bytes; R1 to another entity gives a
    /// CRC that `decode_client_message` accepts, and back gives the recorded bytes.
    #[cfg(feature = "local-data")]
    #[test]
    fn retail_messages_go_round_trip_byte_for_byte() {
        use crate::retail_ledgers::{ROUND_TRIP_LEDGERS, read_retail_ledger};
        /// Added to the own entity for the change there and back.
        const SHIFT: u64 = 0x0100_0000_0000_0000;
        for name in ROUND_TRIP_LEDGERS {
            let Some(ledger) = read_retail_ledger(name) else {
                continue;
            };
            let (mut reframed, mut changed, mut refused) = (0_u64, 0_u64, 0_u64);
            for span in nw_capture::connections(&ledger).expect("connections") {
                let read = nw_capture::connection_messages(&ledger, span.id).expect("messages");
                let own = own_entity(&read.messages).ok();
                for message in read
                    .messages
                    .iter()
                    .filter(|message| message.direction == CLIENT_TO_SERVER)
                {
                    assert_eq!(
                        reframe(&message.payload).as_ref(),
                        Ok(&message.payload),
                        "{name} record {}",
                        message.record
                    );
                    reframed += 1;
                    let Some(own) = own else { continue };
                    let applies = Opened::of(&message.payload)
                        .ok()
                        .and_then(|opened| class_of(opened.type_index))
                        .is_some_and(|class| {
                            matches!(class, MessageClass::Recorded | MessageClass::Echo(_))
                        });
                    if !applies {
                        continue;
                    }
                    let same = Identity { from: own, to: own };
                    let Ok(bytes) = rewrite_own_entity(&message.payload, same) else {
                        refused += 1;
                        continue;
                    };
                    assert_eq!(bytes, message.payload, "{name} record {}", message.record);
                    let other = own.wrapping_add(SHIFT);
                    let there = rewrite_own_entity(
                        &message.payload,
                        Identity {
                            from: own,
                            to: other,
                        },
                    )
                    .expect("R1 there");
                    assert!(decode_client_message(&there).is_ok());
                    let back = rewrite_own_entity(
                        &there,
                        Identity {
                            from: other,
                            to: own,
                        },
                    )
                    .expect("R1 back");
                    assert_eq!(back, message.payload, "{name} record {}", message.record);
                    changed += 1;
                }
            }
            println!(
                "{name}: {reframed} client messages reframed, {changed} changed there and back, \
                 {refused} of the allowed types refused by R1"
            );
        }
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! The window: the part of one retail connection the bot plays (design 2.2).
//!
//! [`WindowPlan::of`] checks a window and, when the bot can play it, lists its sends. A window
//! is refused (v1) when it:
//! - has a 1589 record with a Bit8 body (an interaction that names an entity), a `row_3_id`, or
//!   a non-empty element row 7, 8 or 9 (raw content Unknown: `nw_messages::client_input`
//!   `InputRecord` rows 7 to 9);
//! - has a client type outside the allow table ([`nw_rep_client::rewrite::class_of`]);
//! - has a level load inside it: a 1635 from the server or a 5181 from the client;
//! - has no own state before it (the setup cannot be read);
//! - has a message that does not read.
//!
//! [`candidates`] splits a connection's 1589 inputs into runs (a gap over [`RUN_GAP_MS`] or a
//! level load ends a run) and checks each run as a window. A run refused at a message after its
//! first input also gives its clean head: the run up to the last input before that message; the
//! inputs after that message are checked again as a run of their own, so a long session gives
//! each clean part between its refused messages. A run that does not start settled
//! ([`SETTLED_MS`]) also gives its settled tail: the run from its first input with a settled
//! start.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use nw_capture::{CLIENT_TO_SERVER, ConnectionId, RawMessage, SERVER_TO_CLIENT};
use nw_messages::facet::ACK_LEVEL_INFO_TYPE_INDEX;
use nw_messages::{
    Bit8, BodyCodec, CLIENT_ADD_ENTRY_MSG_TYPE_INDEX, ClientInputMsg, InputPosition, InputRecord,
    LEVEL_INFO_CHANGED_MSG_TYPE_INDEX, RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX,
};
use nw_rep_client::own_state::{OwnState, server_envelopes};
use nw_rep_client::rewrite::{EchoKind, MessageClass, class_of, client_message};

use crate::judge::{Window, distance_m};

/// A gap between two 1589 inputs longer than this ends a run (my choice: the client sends an
/// input about every 33 ms while it plays; a longer gap is a pause or a loading screen).
pub const RUN_GAP_MS: u64 = 1_000;
/// A window start is settled when the own first slayer layer (state and sequence) and the
/// place have not changed for this long before it (my choice: a stop of the client's
/// locomotion lasts less; the setup cannot set a layer that is in a move, so only a start at
/// rest can match).
pub const SETTLED_MS: u64 = 2_000;
/// Digits after the point of a distance.
const METRE_DIGITS: usize = 1;
/// What a line writes for a value it does not have.
pub(crate) const NONE: &str = "-";

/// Why one message of a window refuses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageReject {
    /// The message does not read.
    Unread(String),
    /// A 1589 record with a Bit8 body: an interaction that names an entity.
    Interaction,
    /// A 1589 record with a `row_3_id`.
    RowThreeId,
    /// A client type outside the allow table.
    OutsideAllowTable(u64),
    /// A level load: a 1635 from the server or a 5181 from the client.
    LevelLoad(u64),
}

/// Why the bot cannot play a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    /// No own state comes before the window: the setup cannot be read.
    NoOwnStatesBefore,
    /// A message of the window refuses it.
    Message {
        /// Its record.
        record: u32,
        /// Its time (Unix milliseconds).
        time_ms: u64,
        /// Why.
        reason: MessageReject,
    },
}

impl std::fmt::Display for Reject {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (record, reason) = match self {
            Self::NoOwnStatesBefore => return write!(out, "no own state before the window"),
            Self::Message { record, reason, .. } => (record, reason),
        };
        write!(out, "record {record}: ")?;
        match reason {
            MessageReject::Unread(why) => write!(out, "does not read: {why}"),
            MessageReject::Interaction => write!(out, "1589 interaction (Bit8 body)"),
            MessageReject::RowThreeId => write!(out, "1589 row 3 id"),
            MessageReject::OutsideAllowTable(type_index) => {
                write!(out, "client type {type_index} outside the allow table")
            }
            MessageReject::LevelLoad(type_index) => write!(out, "level load ({type_index})"),
        }
    }
}

/// How the bot sends a planned message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendKind {
    /// R1 and R2 ([`nw_rep_client::rewrite::rewrite_own_entity`]).
    Recorded,
    /// R3 with the sequence of our latest 6310 ([`nw_rep_client::rewrite::echo_phasing_ack`]).
    PhasingAck,
    /// Sent only when our throttle equals the recorded one
    /// ([`nw_rep_client::rewrite::throttle_echo`]).
    InputsThrottled,
}

/// One recorded client message the bot sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSend {
    /// Its time after the window's zero.
    pub offset_ms: u64,
    /// Its record in the retail ledger.
    pub record: u32,
    /// Its type.
    pub type_index: u64,
    /// The recorded carrier channel.
    pub channel: u8,
    /// The recorded reliable flag.
    pub reliable: bool,
    /// The recorded framed message.
    pub payload: Vec<u8>,
    /// How it is sent.
    pub kind: SendKind,
}

/// A window the bot can play, with its sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPlan {
    /// The window.
    pub window: Window,
    /// Time zero: the first client record in the window (design 3.1); the window's start when
    /// it has none.
    pub zero_ms: u64,
    /// The sends, in ledger order.
    pub sends: Vec<PlannedSend>,
    /// The client messages of the window by type, sent or not (pings and anti-cheat messages
    /// are not sent: [`MessageClass::Live`], [`MessageClass::Dropped`]).
    pub client_types: BTreeMap<u64, usize>,
    /// The 1589 records that press the attack key.
    pub attack_presses: usize,
}

impl WindowPlan {
    /// Checks `window` of one connection (`messages`, in ledger order; `states`, its own
    /// states) and lists its sends.
    ///
    /// # Errors
    ///
    /// Returns the first [`Reject`] of the window.
    pub fn of(
        messages: &[RawMessage],
        window: Window,
        states: &[OwnState],
    ) -> Result<Self, Reject> {
        if !states.iter().any(|state| state.time_ms < window.from_ms) {
            return Err(Reject::NoOwnStatesBefore);
        }
        let mut plan = Self {
            window,
            zero_ms: window.from_ms,
            sends: Vec::new(),
            client_types: BTreeMap::new(),
            attack_presses: 0,
        };
        let mut zero = None;
        for message in messages
            .iter()
            .filter(|message| window.holds(message.time_ms))
        {
            let reject = |reason| Reject::Message {
                record: message.record,
                time_ms: message.time_ms,
                reason,
            };
            if message.direction == SERVER_TO_CLIENT {
                if loads_level(message).map_err(|why| reject(MessageReject::Unread(why)))? {
                    return Err(reject(MessageReject::LevelLoad(
                        LEVEL_INFO_CHANGED_MSG_TYPE_INDEX,
                    )));
                }
                continue;
            }
            if message.direction != CLIENT_TO_SERVER {
                continue;
            }
            let zero_ms = *zero.get_or_insert(message.time_ms);
            let (type_index, body) = client_message(&message.payload)
                .map_err(|error| reject(MessageReject::Unread(error.to_string())))?;
            *plan.client_types.entry(type_index).or_default() += 1;
            let kind = match class_of(type_index) {
                None => return Err(reject(MessageReject::OutsideAllowTable(type_index))),
                Some(MessageClass::Live | MessageClass::Dropped) => continue,
                Some(MessageClass::Echo(EchoKind::LevelContext)) => {
                    return Err(reject(MessageReject::LevelLoad(type_index)));
                }
                Some(MessageClass::Echo(EchoKind::PhasingAck)) => SendKind::PhasingAck,
                Some(MessageClass::Echo(EchoKind::InputsThrottled)) => SendKind::InputsThrottled,
                Some(MessageClass::Recorded) => SendKind::Recorded,
            };
            if type_index == RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX {
                let input = ClientInputMsg::decode(&body)
                    .map_err(|error| reject(MessageReject::Unread(error.to_string())))?;
                if let Some(reason) = input.records.iter().find_map(record_reject) {
                    return Err(reject(reason));
                }
                plan.attack_presses += input
                    .records
                    .iter()
                    .filter(|record| record.attack_pressed())
                    .count();
            }
            plan.sends.push(PlannedSend {
                offset_ms: message.time_ms - zero_ms,
                record: message.record,
                type_index,
                channel: message.channel,
                reliable: message.reliable,
                payload: message.payload.clone(),
                kind,
            });
        }
        plan.zero_ms = zero.unwrap_or(window.from_ms);
        Ok(plan)
    }

    /// The 1589 inputs of the window.
    pub fn inputs(&self) -> usize {
        self.client_types
            .get(&RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX)
            .copied()
            .unwrap_or_default()
    }
}

/// The recorded 1589 the setup sends before a window that starts at `from_ms` (Unix ms), so
/// that our character holds the weapon retail holds at the start: retail's weapon option
/// `weapon` (counted from 0, the weapon keys' order) drawn by the last press of its key before
/// the window, else by the first after it (the key picks the option whatever the time), else
/// the last press of the sheathe key before the window (it draws the active option). None when
/// retail's weapon is `sheathed` at the start: the setup leaves ours sheathed. The precheck
/// shows when the start still differs.
pub fn lead_in(
    messages: &[RawMessage],
    from_ms: u64,
    weapon: Option<u32>,
    sheathed: bool,
) -> Option<PlannedSend> {
    if sheathed {
        return None;
    }
    let weapon_key =
        |record: &InputRecord| weapon.is_some() && record.weapon_key_pressed() == weapon;
    let before = |message: &&RawMessage| message.time_ms < from_ms;
    let after = |message: &&RawMessage| message.time_ms >= from_ms;
    first_input(messages.iter().rev().filter(before), weapon_key)
        .or_else(|| first_input(messages.iter().filter(after), weapon_key))
        .or_else(|| {
            first_input(
                messages.iter().rev().filter(before),
                InputRecord::sheathe_pressed,
            )
        })
}

/// Retail's recorded 1589s of the `span_ms` before `from_ms` that a window could hold
/// ([`record_reject`]), each at its offset from `from_ms - span_ms`.
pub fn settle_inputs(messages: &[RawMessage], from_ms: u64, span_ms: u64) -> Vec<PlannedSend> {
    let start_ms = from_ms.saturating_sub(span_ms);
    messages
        .iter()
        .filter(|message| (start_ms..from_ms).contains(&message.time_ms))
        .filter_map(|message| input_send(message, message.time_ms - start_ms, |_| true))
        .collect()
}

/// The first 1589 of `messages` (in the order given) with a record that `presses` matches, as a
/// send at the window's zero ([`input_send`]).
fn first_input<'a>(
    messages: impl Iterator<Item = &'a RawMessage>,
    presses: impl Fn(&InputRecord) -> bool,
) -> Option<PlannedSend> {
    messages
        .into_iter()
        .find_map(|message| input_send(message, 0, &presses))
}

/// `message` as a send at `offset_ms` when it is a client 1589 that a window could hold
/// ([`record_reject`]) with a record that `presses` matches.
fn input_send(
    message: &RawMessage,
    offset_ms: u64,
    presses: impl Fn(&InputRecord) -> bool,
) -> Option<PlannedSend> {
    if message.direction != CLIENT_TO_SERVER {
        return None;
    }
    let (type_index, body) = client_message(&message.payload).ok()?;
    if type_index != RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX {
        return None;
    }
    let input = ClientInputMsg::decode(&body).ok()?;
    let clean = !input
        .records
        .iter()
        .any(|record| record_reject(record).is_some());
    (clean && input.records.iter().any(presses)).then(|| PlannedSend {
        offset_ms,
        record: message.record,
        type_index,
        channel: message.channel,
        reliable: message.reliable,
        payload: message.payload.clone(),
        kind: SendKind::Recorded,
    })
}

/// Why a 1589 record refuses its window, if it does. Element rows 7 to 9 come with each bow,
/// musket and blunderbuss shot (retail run `rapid-movement-and-weapons`: one record per hip
/// shot); our server reads them and does nothing with them, so the bot sends them as recorded.
fn record_reject(record: &InputRecord) -> Option<MessageReject> {
    if matches!(record.bit_8, Some(Bit8::Body(_))) {
        Some(MessageReject::Interaction)
    } else if record.row_3_id.is_some() {
        Some(MessageReject::RowThreeId)
    } else {
        None
    }
}

/// Whether a server message holds a 1635.
fn loads_level(message: &RawMessage) -> Result<bool, String> {
    Ok(server_envelopes(&message.payload)?
        .iter()
        .any(|envelope| envelope.type_index() == Some(LEVEL_INFO_CHANGED_MSG_TYPE_INDEX)))
}

/// Whether a server message holds a 164 (`ClientAddEntryMsg`, the own entry).
fn adds_own_entry(message: &RawMessage) -> bool {
    server_envelopes(&message.payload).is_ok_and(|envelopes| {
        envelopes
            .iter()
            .any(|envelope| envelope.type_index() == Some(CLIENT_ADD_ENTRY_MSG_TYPE_INDEX))
    })
}

/// One candidate window of a connection and its check.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// The connection.
    pub connection: ConnectionId,
    /// The window: from the first input to the last.
    pub window: Window,
    /// The plan, or why the bot cannot play the window.
    pub check: Result<WindowPlan, Reject>,
    /// How far the own place moved from the window's start to its end (the kept place of the
    /// last own state at or before each end).
    pub own_moved_m: Option<f32>,
    /// Whether the ledger holds the own `ClientAddEntryMsg` (the login) before the window.
    pub login_in_ledger: bool,
    /// Whether the window starts settled ([`SETTLED_MS`]).
    pub settled: bool,
}

/// The times at which the own first layer (state and sequence) or the place took a new value,
/// in time order (`states` in time order).
fn change_times(states: &[OwnState]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut last = None;
    for state in states {
        let layer = state.kept.layers[0];
        let key = (layer.state, layer.sequence, state.kept.place);
        if last.as_ref() != Some(&key) {
            out.push(state.time_ms);
            last = Some(key);
        }
    }
    out
}

/// Whether `time_ms` is a settled start: its own state values are [`SETTLED_MS`] old or more
/// (`changes` from [`change_times`]).
fn settled_at(changes: &[u64], time_ms: u64) -> bool {
    let before = changes.partition_point(|change| *change <= time_ms);
    changes[..before]
        .last()
        .is_some_and(|change| time_ms - change >= SETTLED_MS)
}

/// The candidate windows of one connection (`messages` in ledger order; `states`, its own
/// states).
pub fn candidates(
    connection: ConnectionId,
    messages: &[RawMessage],
    states: &[OwnState],
) -> Vec<Candidate> {
    let login_ms = messages
        .iter()
        .find(|message| message.direction == SERVER_TO_CLIENT && adds_own_entry(message))
        .map(|message| message.time_ms);
    let changes = change_times(states);
    let candidate = |window: Window| Candidate {
        connection,
        window,
        check: WindowPlan::of(messages, window, states),
        own_moved_m: place_at(states, window.from_ms)
            .zip(place_at(states, window.to_ms))
            .map(|(from, to)| distance_m(from, to)),
        login_in_ledger: login_ms.is_some_and(|login| login < window.from_ms),
        settled: settled_at(&changes, window.from_ms),
    };
    let mut out = Vec::new();
    let mut runs = input_runs(messages);
    runs.reverse();
    while let Some(run) = runs.pop() {
        let whole = candidate(Window {
            from_ms: run[0],
            to_ms: run[run.len() - 1],
        });
        let refused_ms = match &whole.check {
            Err(Reject::Message { time_ms, .. }) => Some(*time_ms),
            _ => None,
        };
        let head_end = refused_ms.and_then(|refused_ms| {
            run.iter()
                .rev()
                .find(|input_ms| **input_ms < refused_ms)
                .copied()
        });
        let rest: Vec<u64> = refused_ms
            .map(|refused_ms| {
                run.iter()
                    .copied()
                    .filter(|input_ms| *input_ms > refused_ms)
                    .collect()
            })
            .unwrap_or_default();
        let settled_from = (!whole.settled)
            .then(|| {
                run.iter()
                    .copied()
                    .find(|input_ms| settled_at(&changes, *input_ms))
            })
            .flatten();
        out.push(whole);
        if let Some(to_ms) = head_end {
            out.push(candidate(Window {
                from_ms: run[0],
                to_ms,
            }));
        }
        if let Some(from_ms) = settled_from {
            out.push(candidate(Window {
                from_ms,
                to_ms: run[run.len() - 1],
            }));
        }
        if !rest.is_empty() {
            runs.push(rest);
        }
    }
    out
}

/// The times of the 1589 inputs of a connection, split into runs: a gap over [`RUN_GAP_MS`] or
/// a level load (1635 from the server, 5181 from the client) ends a run.
fn input_runs(messages: &[RawMessage]) -> Vec<Vec<u64>> {
    let mut runs: Vec<Vec<u64>> = Vec::new();
    let mut level_loaded = false;
    for message in messages {
        if message.direction == SERVER_TO_CLIENT {
            level_loaded |= loads_level(message).unwrap_or(false);
            continue;
        }
        let Ok((type_index, _)) = client_message(&message.payload) else {
            continue;
        };
        if type_index == ACK_LEVEL_INFO_TYPE_INDEX {
            level_loaded = true;
        }
        if type_index != RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX {
            continue;
        }
        let goes_on = runs.last().and_then(|run| run.last()).is_some_and(|last| {
            !level_loaded && message.time_ms.saturating_sub(*last) <= RUN_GAP_MS
        });
        match runs.last_mut() {
            Some(run) if goes_on => run.push(message.time_ms),
            _ => runs.push(vec![message.time_ms]),
        }
        level_loaded = false;
    }
    runs
}

/// The kept place of the last own state at or before `time_ms` (`states` in time order).
fn place_at(states: &[OwnState], time_ms: u64) -> Option<InputPosition> {
    let before = states.partition_point(|state| state.time_ms <= time_ms);
    states[..before].last().and_then(|state| state.kept.place)
}

/// The candidate lines of ledger `ledger`, tab-separated, with a head line.
pub fn render(ledger: &str, candidates: &[Candidate]) -> String {
    let mut out = String::new();
    // Writes to a `String` do not fail.
    let _ = write_lines(&mut out, ledger, candidates);
    out
}

fn write_lines(out: &mut String, ledger: &str, candidates: &[Candidate]) -> std::fmt::Result {
    writeln!(
        out,
        "ledger\tcontext\tconnection\tstart_ms\tend_ms\tinputs\town moved m\tattack presses\t\
         login in ledger\tsettled start\tother client types\treject reason"
    )?;
    for candidate in candidates {
        let (inputs, attacks, others, reason) = match &candidate.check {
            Ok(plan) => (
                plan.inputs().to_string(),
                plan.attack_presses.to_string(),
                type_counts(&plan.client_types),
                NONE.to_owned(),
            ),
            Err(reject) => (
                NONE.to_owned(),
                NONE.to_owned(),
                NONE.to_owned(),
                reject.to_string(),
            ),
        };
        let moved = candidate.own_moved_m.map_or_else(
            || NONE.to_owned(),
            |moved| format!("{moved:.METRE_DIGITS$}"),
        );
        writeln!(
            out,
            "{ledger}\t{}\t{}\t{}\t{}\t{inputs}\t{moved}\t{attacks}\t{}\t{}\t{others}\t{reason}",
            candidate.connection.context,
            candidate.connection.number,
            candidate.window.from_ms,
            candidate.window.to_ms,
            yes_no(candidate.login_in_ledger),
            yes_no(candidate.settled),
        )?;
    }
    Ok(())
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// The client types other than 1589 as `type x count` items.
fn type_counts(types: &BTreeMap<u64, usize>) -> String {
    let items: Vec<String> = types
        .iter()
        .filter(|(type_index, _)| **type_index != RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX)
        .map(|(type_index, count)| format!("{type_index}x{count}"))
        .collect();
    if items.is_empty() {
        NONE.to_owned()
    } else {
        items.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use nw_capture::test_support::envelope;
    use nw_capture::{connection_messages, connections};
    use nw_messages::client_options::ACK_PHASING_TYPE_INDEX;
    use nw_messages::facet::component;
    use nw_messages::{ClientControls, ClientKey, InputDevice};
    use nw_reflect::PING_MSG_TYPE_INDEX;

    use super::*;
    use nw_rep_client::own_state::own_states;
    use nw_rep_client::rewrite::ANTI_CHEAT_UPDATE_TYPE_INDEX;
    use nw_rep_client::test_data::{
        ENTITY, OwnAlc, SESSION, STEP_MS, TestLedger, add_entry_envelope, input_body,
        input_envelope, main_header, with_header,
    };

    /// A client type outside the allow table.
    const OTHER_TYPE: u64 = 2515;

    fn first_state() -> Vec<u8> {
        OwnAlc {
            number_low: Some(1),
            number_high: Some(0),
            ..OwnAlc::default()
        }
        .bundle_envelope()
    }

    fn read(ledger: &TestLedger) -> (ConnectionId, Vec<RawMessage>, Vec<OwnState>) {
        let bytes = ledger.bytes();
        let span = connections(&bytes).expect("connections")[0];
        let messages = connection_messages(&bytes, span.id)
            .expect("messages")
            .messages;
        let states = own_states(&messages).states;
        (span.id, messages, states)
    }

    /// A client envelope of `type_index` with a facet header and one more byte.
    fn client_of(type_index: u64) -> Vec<u8> {
        envelope(
            type_index,
            with_header(main_header(component::PLAYER, ENTITY), &[0]),
        )
    }

    #[test]
    fn a_clean_window_lists_its_sends_from_the_first_client_record() {
        let mut ledger = TestLedger::default();
        ledger
            .server(&[add_entry_envelope(ENTITY), first_state()])
            .client(&SESSION, &[input_envelope(ENTITY)])
            .client(&SESSION, &[envelope(PING_MSG_TYPE_INDEX, vec![0; 8])])
            .client(&SESSION, &[envelope(ANTI_CHEAT_UPDATE_TYPE_INDEX, vec![1])])
            .client(&SESSION, &[input_envelope(ENTITY)]);
        let (id, messages, states) = read(&ledger);
        let found = candidates(id, &messages, &states);
        assert_eq!(found.len(), 1, "one run");
        let candidate = &found[0];
        assert!(candidate.login_in_ledger);
        let plan = candidate.check.as_ref().expect("a clean window");
        assert_eq!(plan.zero_ms, candidate.window.from_ms);
        assert_eq!(plan.inputs(), 2);
        let offsets: Vec<u64> = plan.sends.iter().map(|send| send.offset_ms).collect();
        assert_eq!(
            offsets,
            [0, 3 * STEP_MS],
            "the ping and the anti-cheat answer are not sent"
        );
        assert!(
            plan.sends
                .iter()
                .all(|send| send.kind == SendKind::Recorded)
        );
        assert_eq!(
            plan.client_types.get(&PING_MSG_TYPE_INDEX),
            Some(&1),
            "counted"
        );
        let text = render("made-up", &found);
        assert!(
            text.lines().nth(1).expect("a line").ends_with("\t-"),
            "{text}"
        );
    }

    #[test]
    fn a_run_that_starts_in_a_move_gives_its_settled_tail() {
        const INPUTS: u64 = SETTLED_MS / STEP_MS + 5;
        let mut ledger = TestLedger::default();
        ledger.server(&[first_state()]);
        for _ in 0..INPUTS {
            ledger.client(&SESSION, &[input_envelope(ENTITY)]);
        }
        let (id, messages, states) = read(&ledger);
        let found = candidates(id, &messages, &states);
        assert_eq!(found.len(), 2, "the run and its settled tail");
        assert!(
            !found[0].settled,
            "the first input comes right after the state"
        );
        let tail = &found[1];
        assert!(tail.settled);
        assert_eq!(tail.window.to_ms, found[0].window.to_ms);
        assert_eq!(
            tail.window.from_ms - states[0].time_ms,
            SETTLED_MS,
            "the first input with a settled start"
        );
        assert!(tail.check.is_ok());
    }

    #[test]
    fn a_window_with_a_type_outside_the_table_gives_its_clean_head_and_the_rest() {
        let mut ledger = TestLedger::default();
        ledger
            .server(&[first_state()])
            .client(&SESSION, &[input_envelope(ENTITY)])
            .client(&SESSION, &[input_envelope(ENTITY)])
            .client(&SESSION, &[client_of(OTHER_TYPE)])
            .client(&SESSION, &[input_envelope(ENTITY)]);
        let (id, messages, states) = read(&ledger);
        let found = candidates(id, &messages, &states);
        assert_eq!(
            found.len(),
            3,
            "the run, its head and the rest after the refused type"
        );
        assert!(matches!(
            found[0].check,
            Err(Reject::Message {
                reason: MessageReject::OutsideAllowTable(OTHER_TYPE),
                ..
            })
        ));
        let head = found[1].check.as_ref().expect("a clean head");
        assert_eq!(head.inputs(), 2);
        assert!(!found[1].login_in_ledger, "no own entry in this ledger");
        let rest = found[2].check.as_ref().expect("a clean rest");
        assert_eq!(rest.inputs(), 1);
        assert!(found[2].window.from_ms > found[1].window.to_ms);
    }

    #[test]
    fn a_level_load_ends_a_run_and_refuses_a_window_that_holds_it() {
        let level_ack = client_of(ACK_LEVEL_INFO_TYPE_INDEX);
        let mut ledger = TestLedger::default();
        ledger
            .server(&[first_state()])
            .client(&SESSION, &[input_envelope(ENTITY)])
            .client(&SESSION, &[level_ack])
            .client(&SESSION, &[input_envelope(ENTITY)]);
        let (id, messages, states) = read(&ledger);
        let found = candidates(id, &messages, &states);
        assert_eq!(found.len(), 2, "two runs");
        assert!(found.iter().all(|candidate| candidate.check.is_ok()));
        let both = Window {
            from_ms: found[0].window.from_ms,
            to_ms: found[1].window.to_ms,
        };
        assert!(matches!(
            WindowPlan::of(&messages, both, &states),
            Err(Reject::Message {
                reason: MessageReject::LevelLoad(ACK_LEVEL_INFO_TYPE_INDEX),
                ..
            })
        ));
    }

    #[test]
    fn a_window_with_no_own_state_before_it_is_refused() {
        let mut ledger = TestLedger::default();
        ledger
            .client(&SESSION, &[input_envelope(ENTITY)])
            .server(&[first_state()]);
        let (id, messages, states) = read(&ledger);
        let found = candidates(id, &messages, &states);
        assert_eq!(found[0].check, Err(Reject::NoOwnStatesBefore));
        assert_eq!(found.len(), 1, "no head");
    }

    /// A 1589 envelope of [`ENTITY`] whose one record presses `keys` from rest.
    fn pressing(keys: &[ClientKey]) -> Vec<u8> {
        let rest = ClientControls::new(InputDevice::Keys);
        let mut input = ClientInputMsg::decode(&input_body(ENTITY)).expect("input");
        input.records[0].slots = rest.clone().with_keys(keys).slots_after(&rest);
        envelope(
            RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX,
            input.encode().expect("input"),
        )
    }

    /// A ledger of a key press each [`STEP_MS`]: rest, `Weapon2`, `Sheathe`, `Weapon1`, rest.
    fn presses() -> (Vec<RawMessage>, Vec<u32>) {
        let mut ledger = TestLedger::default();
        ledger.server(&[add_entry_envelope(ENTITY), first_state()]);
        for keys in [
            &[][..],
            &[ClientKey::Weapon2],
            &[ClientKey::Sheathe],
            &[ClientKey::Weapon1],
            &[],
        ] {
            ledger.client(&SESSION, &[pressing(keys)]);
        }
        let (_, messages, _) = read(&ledger);
        let records = messages
            .iter()
            .filter(|message| message.direction == CLIENT_TO_SERVER)
            .map(|message| message.record)
            .collect();
        (messages, records)
    }

    fn client_time(messages: &[RawMessage], at: usize) -> u64 {
        messages
            .iter()
            .filter(|message| message.direction == CLIENT_TO_SERVER)
            .nth(at)
            .expect("a client record")
            .time_ms
    }

    #[test]
    fn the_lead_in_presses_the_active_weapons_key_else_the_sheathe_key() {
        let (messages, records) = presses();
        let after_weapon2 = client_time(&messages, 2);
        let record_of =
            |weapon| lead_in(&messages, after_weapon2, weapon, false).map(|send| send.record);
        assert_eq!(
            record_of(Some(1)),
            Some(records[1]),
            "the last press before"
        );
        assert_eq!(
            record_of(Some(0)),
            Some(records[3]),
            "the first press after, when none is before"
        );
        assert_eq!(
            record_of(Some(2)),
            None,
            "no press of the third key and no sheathe press before"
        );
        let at_end = client_time(&messages, 4);
        assert_eq!(
            lead_in(&messages, at_end, None, false).map(|send| send.record),
            Some(records[2]),
            "with no active weapon, the last sheathe press before"
        );
        let send = lead_in(&messages, at_end, Some(1), false).expect("a press");
        assert_eq!((send.offset_ms, send.kind), (0, SendKind::Recorded));
        assert_eq!(
            lead_in(&messages, at_end, Some(1), true).map(|send| send.record),
            None,
            "a sheathed start: no press"
        );
    }

    #[test]
    fn the_settle_plays_the_inputs_before_the_window_at_their_offsets() {
        let (messages, records) = presses();
        let from_ms = client_time(&messages, 4);
        let sends = settle_inputs(&messages, from_ms, 2 * STEP_MS);
        let got: Vec<(u32, u64)> = sends
            .iter()
            .map(|send| (send.record, send.offset_ms))
            .collect();
        assert_eq!(got, [(records[2], 0), (records[3], STEP_MS)]);
    }

    #[test]
    fn an_input_with_an_interaction_refuses_the_window() {
        let mut record = InputRecord::default();
        assert_eq!(record_reject(&record), None);
        record.bit_8 = Some(Bit8::Empty);
        assert_eq!(record_reject(&record), None, "an empty Bit8 names nothing");
        record.bit_8 = Some(Bit8::Body(vec![1]));
        assert_eq!(record_reject(&record), Some(MessageReject::Interaction));
    }

    #[test]
    fn an_input_with_a_shot_s_element_rows_is_played() {
        let rows = InputRecord {
            elements_104: vec![0],
            elements_192: vec![0],
            elements_96: vec![0],
            ..InputRecord::default()
        };
        assert_eq!(record_reject(&rows), None);
    }

    #[test]
    fn a_phasing_ack_is_an_echo_send() {
        let mut ledger = TestLedger::default();
        ledger
            .server(&[first_state()])
            .client(&SESSION, &[input_envelope(ENTITY)])
            .client(&SESSION, &[client_of(ACK_PHASING_TYPE_INDEX)])
            .client(&SESSION, &[input_envelope(ENTITY)]);
        let (_, messages, states) = read(&ledger);
        let window = Window {
            from_ms: 0,
            to_ms: u64::MAX,
        };
        let plan = WindowPlan::of(&messages, window, &states);
        assert!(
            matches!(plan, Err(Reject::NoOwnStatesBefore)),
            "the state comes at the window's start"
        );
        let first_input = messages
            .iter()
            .find(|message| message.direction == CLIENT_TO_SERVER)
            .expect("an input")
            .time_ms;
        let plan = WindowPlan::of(
            &messages,
            Window {
                from_ms: first_input,
                to_ms: u64::MAX,
            },
            &states,
        )
        .expect("a plan");
        let kinds: Vec<SendKind> = plan.sends.iter().map(|send| send.kind).collect();
        assert_eq!(
            kinds,
            [SendKind::Recorded, SendKind::PhasingAck, SendKind::Recorded]
        );
        assert_eq!(input_body(ENTITY), {
            let (_, body) = client_message(&plan.sends[0].payload).expect("reads");
            body
        });
    }

    #[cfg(feature = "local-data")]
    #[test]
    fn the_newchar_ledger_has_a_clean_window() {
        let Some(ledger) = nw_rep_client::retail_ledgers::read_retail_ledger(
            nw_rep_client::retail_ledgers::NEWCHAR_LEDGER,
        ) else {
            return;
        };
        let mut clean = 0;
        let mut lines = String::new();
        for span in connections(&ledger).expect("connections") {
            let read = connection_messages(&ledger, span.id).expect("messages");
            let states = own_states(&read.messages).states;
            let found = candidates(span.id, &read.messages, &states);
            clean += found
                .iter()
                .filter(|candidate| candidate.check.is_ok())
                .count();
            lines.push_str(&render(
                nw_rep_client::retail_ledgers::NEWCHAR_LEDGER,
                &found,
            ));
        }
        println!("{lines}");
        assert!(clean > 0, "no clean window:\n{lines}");
    }
}

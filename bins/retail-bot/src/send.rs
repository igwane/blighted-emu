// SPDX-License-Identifier: AGPL-3.0-or-later
//! The bot's run of one retail window (design 2.4 and 3), one tick at a time, with no socket:
//! the caller passes the client, the server messages that came, and the time.
//!
//! The phases:
//! 1. Login. The bot answers our server as the retail client did, with recorded messages only
//!    (my choice; the design names no login answers): our 1635 with the last recorded 5181
//!    before the window (R3: our client context), our 6310 with the last recorded 6745 (R3: our
//!    sequence), and after the first own state that follows our `ClientAddEntryMsg` the last
//!    recorded 4248 (R1). The sim takes the player into the game on a 4248 only
//!    (`bins/sim/src/server.rs` `says_in_game`). A 4248 is its header alone, so a ledger
//!    without one (a capture that began after the login) gets ours. Any other answer the
//!    ledger does not hold is held.
//! 2. Setup. First a `!takeoff` and a `!take` per slot we wear that retail does not list
//!    ([`crate::setup::StartReader::unlisted_worn_lines`]), one `!take` per bag stack
//!    ([`crate::setup::StartReader::bag_take_lines`]),
//!    then the GM lines ([`crate::setup`]), one each [`GM_LINE_GAP_MS`], through the chat
//!    call of the client (`ChatCall::Send` on the area channel): the GM prefix works on any
//!    channel. Then, [`GM_LINE_GAP_MS`] later, the recorded input of the lead-in
//!    ([`crate::window::lead_in`]).
//! 3. Settle. [`SETTLE_MS`] in which the bot plays retail's recorded inputs of the
//!    [`SETTLE_MS`] before the window at their recorded offsets ([`crate::window::settle_inputs`]):
//!    our server steps the player on its inputs, and the window starts settled, so these are
//!    retail's inputs at rest. Then the precheck ([`crate::setup::StartReader::precheck`]).
//! 4. Window. Each planned message at its recorded offset after the bot's zero, on its recorded
//!    channel with its recorded reliable flag, with [`Outbox::send_raw`] only.
//! 5. Trail. [`TRAIL_MS`] for the server's answers, then the bot closes the connection.

use nw_capture::{CLIENT_TO_SERVER, RawMessage};
use nw_carrier::MESSAGE_CHANNEL;
use nw_messages::client_options::ACK_PHASING_TYPE_INDEX;
use nw_messages::facet::{
    ACK_LEVEL_INFO_TYPE_INDEX, ClientFacetMsg, SET_INPUTS_THROTTLED_TYPE_INDEX,
    TIME_SYNC_REQUEST_TYPE_INDEX, UPDATE_PHASING_TYPE_INDEX, component,
};
use nw_messages::social::{CHAT_COMPONENT, ChatCall, ChatChannel, SOCIAL_CHILD};
use nw_messages::{
    BodyCodec, CLIENT_ADD_ENTRY_MSG_TYPE_INDEX, ClientAddEntryMsg, FacetHeader,
    LEVEL_INFO_CHANGED_MSG_TYPE_INDEX, MessageError, UpdatePhasingMsg, facet_of_raw_id,
};
use nw_reflect::Envelope;
use nw_rep_client::own_state::OwnState;
use nw_rep_client::rep::{Received, RepClient, RepError};
use nw_rep_client::rewrite::{
    Echoed, Identity, RewriteError, TargetForm, ThrottleEcho, client_message, echo_level_context,
    echo_phasing_ack, own_entity, rewrite_own_entity, throttle_echo,
};
use thiserror::Error;

use crate::judge::Window;
use crate::report::{EchoValue, Held, RunNotes};
use crate::setup::StartReader;
use crate::tree::{TreeCall, tree_calls};
use crate::window::{PlannedSend, Reject, SendKind, WindowPlan, lead_in, settle_inputs};

/// The time after the setup before the precheck (design 2.4), in which retail's recorded
/// inputs of the same time before the window play.
pub const SETTLE_MS: u64 = 2_000;
/// The longest wait after [`SETTLE_MS`] for a server tick, on which the window starts
/// ([`window_starts`]): three ticks at 30 Hz, more than one 34 ms offline tick.
pub const SERVER_TICK_WAIT_MS: u64 = 100;
/// Time after the last planned send for the server's answers before the bot closes (my
/// choice: the same as [`SETTLE_MS`]). The judged windows end this long after the last input.
pub const TRAIL_MS: u64 = SETTLE_MS;
/// Time between two GM lines (my choice: each command's answers come before the next one).
pub const GM_LINE_GAP_MS: u64 = 500;
/// Time between two tree passes ([`crate::tree::tree_calls`]); my choice: twice a GM line's, so
/// the state changes of a pass's calls come before the next pass reads them.
pub const TREE_PASS_MS: u64 = 2 * GM_LINE_GAP_MS;
/// The most tree passes (my choice: a reset, one pass for each row of the deepest tree, the
/// keys); the passes stop sooner when a pass would send what the one before it sent.
pub const MAX_TREE_PASSES: u64 = 10;
/// The azoth a pass with a tree reset sets first: the currency's top (`Azoth_Currency` rank cap
/// 2500, data 25810808); one reset at rank 20 costs 50 (`AzothRespecCost`).
const RESPEC_AZOTH: u32 = 2_500;

/// Why a window cannot become a script.
#[derive(Debug, Error)]
pub enum ScriptError {
    /// The window is refused.
    #[error("the window is refused: {0}")]
    Window(Reject),
    /// The retail own entity is not known.
    #[error("the retail own entity: {0}")]
    Entity(#[from] RewriteError),
}

/// The client messages the bot answers our server's login with: the last recorded one of each
/// type before the window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginAnswers {
    /// The last 5181 (`AckLevelInfo`).
    pub level_ack: Option<RawMessage>,
    /// The last 6745 (phasing ack).
    pub phasing_ack: Option<RawMessage>,
    /// The last 4248 (`TimeSyncRequest`).
    pub time_sync: Option<RawMessage>,
}

impl LoginAnswers {
    /// The answers among the client messages of `messages` before `zero_ms`.
    pub fn before(messages: &[RawMessage], zero_ms: u64) -> Self {
        let mut answers = Self::default();
        for message in messages
            .iter()
            .filter(|message| message.direction == CLIENT_TO_SERVER && message.time_ms < zero_ms)
        {
            let slot = match client_message(&message.payload) {
                Ok((ACK_LEVEL_INFO_TYPE_INDEX, _)) => &mut answers.level_ack,
                Ok((ACK_PHASING_TYPE_INDEX, _)) => &mut answers.phasing_ack,
                Ok((TIME_SYNC_REQUEST_TYPE_INDEX, _)) => &mut answers.time_sync,
                _ => continue,
            };
            *slot = Some(message.clone());
        }
        answers
    }
}

/// Everything the bot plays, read from one retail connection.
#[derive(Debug)]
pub struct Script {
    /// The window and its sends.
    pub plan: WindowPlan,
    /// The retail own entity (R1's `from`).
    pub retail_entity: u64,
    /// The GM lines of the setup.
    pub gm_lines: Vec<String>,
    /// The setup items no GM line matches.
    pub cannot_yet: Vec<String>,
    /// The login answers.
    pub answers: LoginAnswers,
    /// The retail start, for the precheck.
    pub retail_start: StartReader,
    /// The recorded input sent after the GM lines, when there is one ([`lead_in`]).
    pub lead_in: Vec<PlannedSend>,
    /// The recorded inputs sent in the settle ([`settle_inputs`]).
    pub settle: Vec<PlannedSend>,
}

impl Script {
    /// The script of `window` of one retail connection (`messages` in ledger order; `states`,
    /// its own states; `slots`, a start of the same character whose slot lists fill the ones the
    /// connection did not send whole, [`StartReader::with_slots_of`]).
    ///
    /// # Errors
    ///
    /// Returns [`ScriptError`] when the window is refused or the own entity is not known.
    pub fn of(
        messages: &[RawMessage],
        window: Window,
        states: &[OwnState],
        slots: Option<&StartReader>,
    ) -> Result<Self, ScriptError> {
        let plan = WindowPlan::of(messages, window, states).map_err(ScriptError::Window)?;
        let retail_entity = own_entity(messages)?;
        let retail_start = StartReader::read(messages, window.from_ms).with_slots_of(slots);
        let setup = retail_start.setup();
        // The settle plays retail's inputs of the `SETTLE_MS` before the window, its weapon
        // and sheathe presses too: the lead-in sets the weapon retail held when they start.
        let settle_from_ms = window.from_ms.saturating_sub(SETTLE_MS);
        let settle_start = StartReader::read(messages, settle_from_ms);
        let lead_in = lead_in(
            messages,
            settle_from_ms,
            settle_start.active_weapon(),
            settle_start.weapon_sheathed() == Some(true),
        )
        .into_iter()
        .collect();
        Ok(Self {
            lead_in,
            settle: settle_inputs(messages, window.from_ms, SETTLE_MS),
            answers: LoginAnswers::before(messages, plan.zero_ms),
            plan,
            retail_entity,
            gm_lines: setup.gm_lines,
            cannot_yet: setup.cannot_yet,
            retail_start,
        })
    }

    /// The time from the first GM line to the close: the GM lines and the lead-in, the settle,
    /// the window and the trail.
    pub fn play_ms(&self) -> u64 {
        let lines = u64::try_from(self.gm_lines.len() + self.lead_in.len()).unwrap_or(u64::MAX);
        lines.saturating_mul(GM_LINE_GAP_MS)
            + MAX_TREE_PASSES * TREE_PASS_MS
            + SETTLE_MS
            + SERVER_TICK_WAIT_MS
            + self.plan.window.to_ms.saturating_sub(self.plan.zero_ms)
            + TRAIL_MS
    }

    /// The judged windows: the retail one and the bot's, from each zero to [`TRAIL_MS`] after
    /// the last input (`bot_zero_ms`, the bot's zero).
    pub fn judged_windows(&self, bot_zero_ms: u64) -> (Window, Window) {
        let length = self.plan.window.to_ms.saturating_sub(self.plan.zero_ms) + TRAIL_MS;
        (
            Window {
                from_ms: self.plan.zero_ms,
                to_ms: self.plan.zero_ms + length,
            },
            Window {
                from_ms: bot_zero_ms,
                to_ms: bot_zero_ms + length,
            },
        )
    }
}

/// Why a tick failed.
#[derive(Debug, Error)]
pub enum SendError {
    /// The client side failed.
    #[error(transparent)]
    Rep(#[from] RepError),
    /// A chat call did not encode.
    #[error(transparent)]
    Message(#[from] MessageError),
}

/// Where the bot's messages go: the client core's connection to a server ([`RepClient`]), or a
/// server in the same process (an offline run).
pub trait Outbox {
    /// Sends one client message of `type_index` on a carrier `channel`
    /// ([`RepClient::send_message`]).
    ///
    /// # Errors
    ///
    /// Returns [`RepError`] when the message cannot be sent.
    fn send_message(
        &mut self,
        channel: u8,
        reliable: bool,
        type_index: u64,
        body: Vec<u8>,
    ) -> Result<(), RepError>;

    /// Sends `payload`, a whole framed client message, as it is ([`RepClient::send_raw`]).
    ///
    /// # Errors
    ///
    /// Returns [`RepError`] when the message cannot be sent.
    fn send_raw(&mut self, channel: u8, reliable: bool, payload: &[u8]) -> Result<(), RepError>;

    /// Ends the connection ([`RepClient::close`]).
    ///
    /// # Errors
    ///
    /// Returns [`RepError`] when the end cannot be sent.
    fn close(&mut self) -> Result<(), RepError>;
}

impl Outbox for RepClient {
    fn send_message(
        &mut self,
        channel: u8,
        reliable: bool,
        type_index: u64,
        body: Vec<u8>,
    ) -> Result<(), RepError> {
        Self::send_message(self, channel, reliable, type_index, body)
    }

    fn send_raw(&mut self, channel: u8, reliable: bool, payload: &[u8]) -> Result<(), RepError> {
        Self::send_raw(self, channel, reliable, payload)
    }

    fn close(&mut self) -> Result<(), RepError> {
        Self::close(self)
    }
}

/// Where a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Login,
    Setup { next: usize, due_ms: u64 },
    Tree { pass: u64, due_ms: u64 },
    Settle { from_ms: u64, next: usize },
    Window { zero_ms: u64, next: usize },
    Trail { until_ms: u64 },
    Done,
}

impl Phase {
    const fn name(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Setup { .. } => "setup",
            Self::Tree { .. } => "tree",
            Self::Settle { .. } => "settle",
            Self::Window { .. } => "window",
            Self::Trail { .. } => "trail",
            Self::Done => "done",
        }
    }

    /// Whether the window has not started: the bot answers the login only then.
    const fn before_window(self) -> bool {
        matches!(
            self,
            Self::Login | Self::Setup { .. } | Self::Tree { .. } | Self::Settle { .. }
        )
    }
}

/// Whether the window starts in a step `elapsed_ms` into the settle, `server_ticked` when a
/// server message came in that step: on the first server tick after [`SETTLE_MS`], or at
/// [`SERVER_TICK_WAIT_MS`] past it. The setup's length (its GM line count) then never moves the
/// window's start against the server's ticks (our offline world ticks every 34 ms, a GM line
/// takes [`GM_LINE_GAP_MS`]).
const fn window_starts(elapsed_ms: u64, server_ticked: bool) -> bool {
    elapsed_ms >= SETTLE_MS && (server_ticked || elapsed_ms >= SETTLE_MS + SERVER_TICK_WAIT_MS)
}

/// The bot's run of one script.
#[derive(Debug)]
pub struct Player {
    script: Script,
    ours: StartReader,
    received: u32,
    entity: Option<u64>,
    own_states_at_entry: usize,
    time_sync_due: bool,
    level_ack_due: bool,
    phasing_ack_due: bool,
    phasing_sequence: Option<u8>,
    phase: Phase,
    /// The calls of the last tree pass.
    tree_sent: Vec<TreeCall>,
    notes: RunNotes,
}

impl Player {
    /// A run of `script`, before the login.
    pub fn new(script: Script) -> Self {
        let notes = RunNotes {
            cannot_yet: script.cannot_yet.clone(),
            ..RunNotes::default()
        };
        Self {
            script,
            ours: StartReader::default(),
            received: 0,
            entity: None,
            own_states_at_entry: 0,
            time_sync_due: false,
            level_ack_due: false,
            phasing_ack_due: false,
            phasing_sequence: None,
            phase: Phase::Login,
            tree_sent: Vec::new(),
            notes,
        }
    }

    /// Reads `received` (the server messages since the last tick) and sends what is due at
    /// `now_ms` (Unix milliseconds).
    ///
    /// # Errors
    ///
    /// Returns [`SendError`] when the client refuses a message or a chat call does not encode.
    pub fn tick(
        &mut self,
        client: &mut impl Outbox,
        received: Vec<Received>,
        now_ms: u64,
    ) -> Result<(), SendError> {
        let server_ticked = !received.is_empty();
        for message in received {
            self.take(&message.envelope, now_ms);
        }
        if self.phase.before_window() {
            self.answer_login(client)?;
        }
        self.step(client, now_ms, server_ticked)
    }

    /// Whether the run closed its connection after the trail.
    pub fn finished(&self) -> bool {
        self.phase == Phase::Done
    }

    /// The name of the phase the run is in.
    pub const fn phase_name(&self) -> &'static str {
        self.phase.name()
    }

    /// The notes of the run.
    pub fn into_notes(self) -> RunNotes {
        self.notes
    }

    /// The notes of the run so far.
    pub const fn notes(&self) -> &RunNotes {
        &self.notes
    }

    /// The script the run plays.
    pub const fn script(&self) -> &Script {
        &self.script
    }

    fn identity(&self) -> Option<Identity> {
        self.entity.map(|to| Identity {
            from: self.script.retail_entity,
            to,
        })
    }

    /// Reads one message of our server, taken at `now_ms`.
    fn take(&mut self, envelope: &Envelope, now_ms: u64) {
        self.received += 1;
        let before_window = self.phase.before_window();
        let read = match envelope.type_index() {
            Some(CLIENT_ADD_ENTRY_MSG_TYPE_INDEX) => ClientAddEntryMsg::decode(&envelope.body)
                .map(|entry| {
                    self.entity = Some(facet_of_raw_id(&entry.entry_id));
                    self.own_states_at_entry = self.ours.own_states();
                    self.time_sync_due = before_window;
                })
                .map_err(|error| error.to_string()),
            Some(UPDATE_PHASING_TYPE_INDEX) => UpdatePhasingMsg::decode(&envelope.body)
                .map(|phasing| {
                    self.phasing_sequence = Some(phasing.sequence);
                    self.phasing_ack_due = before_window;
                })
                .map_err(|error| error.to_string()),
            Some(LEVEL_INFO_CHANGED_MSG_TYPE_INDEX) => {
                self.level_ack_due = before_window;
                self.ours.add(self.received, now_ms, envelope)
            }
            _ => self.ours.add(self.received, now_ms, envelope),
        };
        if let Err(reason) = read {
            self.notes.notes.push(format!(
                "our server's message {} does not read: {reason}",
                self.received
            ));
        }
        if !before_window
            && matches!(
                envelope.type_index(),
                Some(CLIENT_ADD_ENTRY_MSG_TYPE_INDEX | LEVEL_INFO_CHANGED_MSG_TYPE_INDEX)
            )
        {
            self.notes.notes.push(format!(
                "our server sent type {} after the window started: not answered (v1)",
                envelope.type_index().unwrap_or_default()
            ));
        }
    }

    /// Sends the login answers that are due.
    fn answer_login(&mut self, client: &mut impl Outbox) -> Result<(), SendError> {
        let Some(identity) = self.identity() else {
            return Ok(());
        };
        if std::mem::take(&mut self.level_ack_due) {
            let context = self.ours.map().map(|map| map.client_context);
            let answer = self.script.answers.level_ack.clone();
            self.send_echo(client, answer, ACK_LEVEL_INFO_TYPE_INDEX, |payload| {
                context.map(|context| echo_level_context(payload, identity, context))
            })?;
        }
        if std::mem::take(&mut self.phasing_ack_due) {
            let sequence = self.phasing_sequence;
            let answer = self.script.answers.phasing_ack.clone();
            self.send_echo(client, answer, ACK_PHASING_TYPE_INDEX, |payload| {
                sequence.map(|sequence| echo_phasing_ack(payload, identity, sequence))
            })?;
        }
        if self.time_sync_due && self.ours.own_states() > self.own_states_at_entry {
            self.time_sync_due = false;
            match self.script.answers.time_sync.clone() {
                Some(answer) => {
                    let sent = rewrite_own_entity(&answer.payload, identity);
                    self.send_or_hold(client, &answer, TIME_SYNC_REQUEST_TYPE_INDEX, sent)?;
                }
                None => self.send_time_sync(client, identity.to)?,
            }
        }
        Ok(())
    }

    /// Sends our 4248 for the own entity `entity`: the ledger holds none, and the call has no
    /// field but its header.
    fn send_time_sync(&mut self, client: &mut impl Outbox, entity: u64) -> Result<(), SendError> {
        let call = ClientFacetMsg::TimeSyncRequest {
            header: FacetHeader {
                target: entity.wrapping_add(component::TIME),
                entity,
            },
        };
        client.send_message(MESSAGE_CHANNEL, true, call.type_index(), call.encode()?)?;
        self.notes
            .notes
            .push("the ledger holds no 4248: ours was sent".to_owned());
        Ok(())
    }

    /// Sends the recorded `answer` with its echo field of ours (`echo`; `None` when our value is
    /// not known), or holds it.
    fn send_echo(
        &mut self,
        client: &mut impl Outbox,
        answer: Option<RawMessage>,
        type_index: u64,
        echo: impl FnOnce(&[u8]) -> Option<Result<Echoed, RewriteError>>,
    ) -> Result<(), SendError> {
        let Some(answer) = answer else {
            self.hold_missing(type_index);
            return Ok(());
        };
        match echo(&answer.payload) {
            Some(Ok(echoed)) => {
                self.notes.echoes.push(EchoValue {
                    record: answer.record,
                    type_index,
                    retail: echoed.retail,
                    ours: echoed.ours,
                });
                client.send_raw(answer.channel, answer.reliable, &echoed.payload)?;
            }
            Some(Err(error)) => self.hold(Some(answer.record), type_index, error.to_string()),
            None => self.hold(
                Some(answer.record),
                type_index,
                "our value of the echo field is not known".to_owned(),
            ),
        }
        Ok(())
    }

    /// Sends `sent` on the channel of `recorded`, or holds it with the rewrite error.
    fn send_or_hold(
        &mut self,
        client: &mut impl Outbox,
        recorded: &RawMessage,
        type_index: u64,
        sent: Result<Vec<u8>, RewriteError>,
    ) -> Result<(), SendError> {
        match sent {
            Ok(payload) => client.send_raw(recorded.channel, recorded.reliable, &payload)?,
            Err(error) => self.hold(Some(recorded.record), type_index, error.to_string()),
        }
        Ok(())
    }

    fn hold(&mut self, record: Option<u32>, type_index: u64, reason: String) {
        self.notes.held.push(Held {
            record,
            type_index,
            reason,
        });
    }

    fn hold_missing(&mut self, type_index: u64) {
        self.hold(
            None,
            type_index,
            "cannot yet: login answer not recorded before the window".to_owned(),
        );
    }

    /// Moves the run on at `now_ms`.
    fn step(
        &mut self,
        client: &mut impl Outbox,
        now_ms: u64,
        server_ticked: bool,
    ) -> Result<(), SendError> {
        match self.phase {
            Phase::Login => {
                if self.entity.is_some() && !self.time_sync_due && self.ours.own_states() > 0 {
                    let mut clear = self.ours.unlisted_worn_lines(&self.script.retail_start);
                    clear.extend(self.ours.bag_take_lines());
                    self.script.gm_lines.splice(0..0, clear);
                    self.phase = Phase::Setup {
                        next: 0,
                        due_ms: now_ms,
                    };
                }
            }
            Phase::Setup { due_ms, .. } if now_ms < due_ms => {}
            Phase::Setup { next, .. } => {
                let lines = self.script.gm_lines.len();
                let lead_in = &self.script.lead_in;
                if let Some(line) = self.script.gm_lines.get(next).cloned() {
                    self.say(client, &line)?;
                    self.notes.gm_lines.push(line);
                } else if let Some(send) = next.checked_sub(lines).and_then(|at| lead_in.get(at)) {
                    let send = send.clone();
                    self.send_planned(client, &send)?;
                    self.notes.lead_in.push(send.record);
                }
                let more = next + 1 < lines + self.script.lead_in.len();
                self.phase = if more {
                    Phase::Setup {
                        next: next + 1,
                        due_ms: now_ms + GM_LINE_GAP_MS,
                    }
                } else {
                    Phase::Tree {
                        pass: 0,
                        due_ms: now_ms + GM_LINE_GAP_MS,
                    }
                };
            }
            Phase::Tree { due_ms, .. } if now_ms < due_ms => {}
            Phase::Tree { pass, .. } => {
                self.phase = if self.tree_pass(client, pass)? {
                    Phase::Tree {
                        pass: pass + 1,
                        due_ms: now_ms + TREE_PASS_MS,
                    }
                } else {
                    Phase::Settle {
                        from_ms: now_ms,
                        next: 0,
                    }
                };
            }
            Phase::Settle { from_ms, mut next } => {
                let elapsed = now_ms.saturating_sub(from_ms);
                while let Some(send) = self
                    .script
                    .settle
                    .get(next)
                    .filter(|send| send.offset_ms <= elapsed)
                    .cloned()
                {
                    self.send_planned(client, &send)?;
                    next += 1;
                }
                self.phase = Phase::Settle { from_ms, next };
                if window_starts(elapsed, server_ticked) {
                    let precheck = self.script.retail_start.precheck(&self.ours);
                    self.notes.start_differs = precheck.differs;
                    self.notes.start_notes = precheck.notes;
                    self.notes.zero_ms = Some(now_ms);
                    self.phase = Phase::Window {
                        zero_ms: now_ms,
                        next: 0,
                    };
                    self.play(client, now_ms)?;
                }
            }
            Phase::Window { .. } => self.play(client, now_ms)?,
            Phase::Trail { until_ms } => {
                if now_ms >= until_ms {
                    client.close()?;
                    self.phase = Phase::Done;
                }
            }
            Phase::Done => {}
        }
        Ok(())
    }

    /// Sends one GM line in the area chat.
    fn say(&self, client: &mut impl Outbox, line: &str) -> Result<(), SendError> {
        let Some(entity) = self.entity else {
            return Ok(());
        };
        let chat = TargetForm::Child {
            child: SOCIAL_CHILD,
            component: CHAT_COMPONENT,
        };
        let call = ChatCall::Send {
            channel: ChatChannel::Area.wire(),
            body: line.to_owned(),
            recipient_name: String::new(),
            links: Vec::new(),
        };
        let body = call.encode(FacetHeader {
            target: chat.target_of(entity),
            entity,
        })?;
        client.send_message(MESSAGE_CHANNEL, true, call.type_index(), body)?;
        Ok(())
    }

    /// Sends tree pass `pass`: the calls that bring our trees to retail's start. Returns whether
    /// a pass after it is due; a pass that would send the calls of the one before it, or one
    /// past [`MAX_TREE_PASSES`], ends the passes with a note of what is left.
    fn tree_pass(&mut self, client: &mut impl Outbox, pass: u64) -> Result<bool, SendError> {
        let Some(entity) = self.entity else {
            return Ok(false);
        };
        let calls = match tree_calls(self.script.retail_start.tree(), self.ours.tree()) {
            Ok(calls) => calls,
            Err(gap) => {
                self.notes.notes.push(format!("tree: no calls: {gap:?}"));
                return Ok(false);
            }
        };
        if calls.is_empty() {
            return Ok(false);
        }
        if calls == self.tree_sent || pass >= MAX_TREE_PASSES {
            self.notes
                .cannot_yet
                .push(format!("weapon trees: our server did not take {calls:?}"));
            return Ok(false);
        }
        if calls
            .iter()
            .any(|call| matches!(call, TreeCall::Respec { .. }))
        {
            let line = format!("!azoth {RESPEC_AZOTH}");
            self.say(client, &line)?;
            self.notes.gm_lines.push(line);
        }
        for call in &calls {
            let message = call.message(entity);
            client.send_message(
                MESSAGE_CHANNEL,
                true,
                message.type_index(),
                message.encode(),
            )?;
            self.notes.tree_calls.push(format!("{call:?}"));
        }
        self.tree_sent = calls;
        Ok(true)
    }

    /// Sends the planned messages that are due at `now_ms`.
    fn play(&mut self, client: &mut impl Outbox, now_ms: u64) -> Result<(), SendError> {
        let Phase::Window { zero_ms, mut next } = self.phase else {
            return Ok(());
        };
        let elapsed = now_ms.saturating_sub(zero_ms);
        while let Some(send) = self
            .script
            .plan
            .sends
            .get(next)
            .filter(|send| send.offset_ms <= elapsed)
            .cloned()
        {
            self.send_planned(client, &send)?;
            next += 1;
        }
        self.phase = if next < self.script.plan.sends.len() {
            Phase::Window { zero_ms, next }
        } else {
            Phase::Trail {
                until_ms: now_ms + TRAIL_MS,
            }
        };
        Ok(())
    }

    /// Sends one planned message, or holds it.
    fn send_planned(
        &mut self,
        client: &mut impl Outbox,
        send: &PlannedSend,
    ) -> Result<(), SendError> {
        let Some(identity) = self.identity() else {
            self.hold(
                Some(send.record),
                send.type_index,
                "no own entity".to_owned(),
            );
            return Ok(());
        };
        let payload = match send.kind {
            SendKind::Recorded => {
                rewrite_own_entity(&send.payload, identity).map_err(|error| error.to_string())
            }
            SendKind::PhasingAck => match self.phasing_sequence {
                Some(sequence) => echo_phasing_ack(&send.payload, identity, sequence)
                    .map(|echoed| self.echoed(send, echoed))
                    .map_err(|error| error.to_string()),
                None => Err("our server sent no 6310".to_owned()),
            },
            SendKind::InputsThrottled => self.throttle(send, identity),
        };
        match payload {
            Ok(payload) => {
                client.send_raw(send.channel, send.reliable, &payload)?;
                self.notes.sent += 1;
            }
            Err(reason) => self.hold(Some(send.record), send.type_index, reason),
        }
        Ok(())
    }

    /// The payload of an echo, with its values noted.
    fn echoed(&mut self, send: &PlannedSend, echoed: Echoed) -> Vec<u8> {
        self.notes.echoes.push(EchoValue {
            record: send.record,
            type_index: send.type_index,
            retail: echoed.retail,
            ours: echoed.ours,
        });
        echoed.payload
    }

    /// The payload of a 998 when our throttle equals the recorded one.
    fn throttle(&mut self, send: &PlannedSend, identity: Identity) -> Result<Vec<u8>, String> {
        let Some(ours) = self.ours.own().and_then(|own| own.throttled()) else {
            return Err("our server sent no movement flags".to_owned());
        };
        match throttle_echo(&send.payload, identity, ours).map_err(|error| error.to_string())? {
            ThrottleEcho::Send(payload) => {
                let flag = u8::from(ours);
                self.notes.echoes.push(EchoValue {
                    record: send.record,
                    type_index: SET_INPUTS_THROTTLED_TYPE_INDEX,
                    retail: flag,
                    ours: flag,
                });
                Ok(payload)
            }
            ThrottleEcho::Hold { retail, ours } => {
                Err(format!("throttle: retail {retail}, ours {ours}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use nw_capture::test_support::envelope;
    use nw_capture::{LedgerWriter, connection_messages, connections};
    use nw_common::time::unix_ms;
    use nw_dtls::DtlsClientConfig;
    use nw_messages::social::chat::SEND_CHAT_MESSAGE_TYPE_INDEX;
    use nw_messages::{RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX, REPLICATED_STATE_BUNDLE_TYPE_INDEX};
    use nw_reflect::{
        REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX, REGISTRATION_RESPONSE_MSG_TYPE_INDEX,
    };
    use nw_rep_client::rep::RepEvent;
    use nw_rep_client::test_support::{
        IDENTITY, MTU, START_MS, SharedBuffer, TestServer, authorized, token,
    };
    use nw_rep_client::udp::TICK;

    use super::*;
    use nw_rep_client::own_state::own_states;
    use nw_rep_client::test_data::{
        ENTITY, OTHER_ENTITY, OwnAlc, SESSION, TestLedger, add_entry_body, add_entry_envelope,
        input_envelope, main_header, with_header,
    };

    /// The phasing sequence of the recorded 6745 and of our server's 6310.
    const RETAIL_SEQUENCE: u8 = 4;
    const OUR_SEQUENCE: u8 = 9;
    /// `UpdatePhasingMsg::mode` of the open world.
    const OPEN_WORLD_MODE: u8 = 2;
    /// The GM line of the test.
    const GM_LINE: &str = "!heal";
    /// Longest test run: settle, trail and the login, with room.
    const RUN_LIMIT: Duration = Duration::from_secs(20);
    /// The test loop's pause: well under [`TICK`], so a send leaves at most this late.
    const LOOP_PAUSE: Duration = Duration::from_millis(1);
    /// Polls after the close, for the disconnect.
    const CLOSING_POLLS: usize = 3;

    fn state() -> OwnAlc {
        OwnAlc {
            number_low: Some(1),
            number_high: Some(0),
            ..OwnAlc::default()
        }
    }

    fn phasing_ack_envelope(entity: u64) -> Vec<u8> {
        envelope(
            ACK_PHASING_TYPE_INDEX,
            with_header(
                main_header(component::GRID_TRACKING, entity),
                &[RETAIL_SEQUENCE],
            ),
        )
    }

    fn time_sync_envelope(entity: u64) -> Vec<u8> {
        envelope(
            TIME_SYNC_REQUEST_TYPE_INDEX,
            with_header(main_header(component::TIME, entity), &[]),
        )
    }

    /// A retail connection: the login, a recorded 4248, then the window: two inputs in one
    /// datagram, one more input, and a phasing ack.
    fn retail() -> (Vec<RawMessage>, Window, Vec<OwnState>) {
        retail_with(&[time_sync_envelope(ENTITY)])
    }

    /// [`retail`] with the client messages `login` before the window.
    fn retail_with(login: &[Vec<u8>]) -> (Vec<RawMessage>, Window, Vec<OwnState>) {
        let mut ledger = TestLedger::default();
        ledger.server(&[add_entry_envelope(ENTITY), state().bundle_envelope()]);
        if !login.is_empty() {
            ledger.client(&SESSION, login);
        }
        ledger
            .client(&SESSION, &[input_envelope(ENTITY), input_envelope(ENTITY)])
            .client(&SESSION, &[input_envelope(ENTITY)])
            .client(&SESSION, &[phasing_ack_envelope(ENTITY)]);
        let bytes = ledger.bytes();
        let span = connections(&bytes).expect("connections")[0];
        let messages = connection_messages(&bytes, span.id)
            .expect("messages")
            .messages;
        let first_input = usize::from(!login.is_empty());
        let clients: Vec<u64> = messages
            .iter()
            .filter(|message| message.direction == CLIENT_TO_SERVER)
            .map(|message| message.time_ms)
            .collect();
        let window = Window {
            from_ms: clients[first_input],
            to_ms: clients[clients.len() - 1],
        };
        let states = own_states(&messages).states;
        (messages, window, states)
    }

    #[test]
    fn the_window_starts_on_the_first_server_tick_after_the_settle() {
        assert!(!window_starts(SETTLE_MS - 1, true), "inside the settle");
        assert!(!window_starts(SETTLE_MS, false), "no server tick yet");
        assert!(window_starts(SETTLE_MS, true));
        assert!(window_starts(SETTLE_MS + 1, true));
        assert!(
            !window_starts(SETTLE_MS + SERVER_TICK_WAIT_MS - 1, false),
            "still waiting"
        );
        assert!(
            window_starts(SETTLE_MS + SERVER_TICK_WAIT_MS, false),
            "a silent server: the wait ends"
        );
    }

    #[test]
    fn the_login_answers_are_the_last_recorded_before_the_window() {
        let (messages, window, states) = retail();
        let script = Script::of(&messages, window, &states, None).expect("script");
        assert!(script.answers.time_sync.is_some());
        assert_eq!(script.answers.level_ack, None);
        assert_eq!(
            script.answers.phasing_ack, None,
            "the 6745 is in the window"
        );
        assert_eq!(script.retail_entity, ENTITY);
        let (retail_window, bot_window) = script.judged_windows(1_000);
        assert_eq!(retail_window.from_ms, script.plan.zero_ms);
        assert_eq!(
            bot_window.to_ms - bot_window.from_ms,
            retail_window.to_ms - retail_window.from_ms
        );
    }

    /// The test server's side: the registration answer, our entry, a 6310 and an own state.
    fn answer(server: &mut TestServer, envelope: &Envelope, seen: &mut Vec<u64>) {
        let Some(type_index) = envelope.type_index() else {
            return;
        };
        seen.push(type_index);
        if type_index != REGISTRATION_REQUEST_V3_MSG_TYPE_INDEX {
            return;
        }
        server.send(
            REGISTRATION_RESPONSE_MSG_TYPE_INDEX,
            authorized().encode().expect("response"),
        );
        server.send(
            CLIENT_ADD_ENTRY_MSG_TYPE_INDEX,
            add_entry_body(OTHER_ENTITY),
        );
        let phasing = UpdatePhasingMsg {
            header: main_header(component::GRID_TRACKING, OTHER_ENTITY),
            entries: Vec::new(),
            mode: OPEN_WORLD_MODE,
            sequence: OUR_SEQUENCE,
        };
        server.send(
            UPDATE_PHASING_TYPE_INDEX,
            phasing.encode().expect("phasing"),
        );
        server.send(REPLICATED_STATE_BUNDLE_TYPE_INDEX, state().bundle_body());
    }

    /// Design 5.4: the bot's own ledger, read again, holds the planned messages in order, with
    /// the recorded channel and reliable flag, each within one tick of its offset; the messages
    /// of one recorded datagram leave in one datagram.
    /// Plays `script` against the test server until the run ends: its notes, the message types
    /// the server saw, and the bot's own ledger.
    fn play(script: Script) -> (RunNotes, Vec<u64>, SharedBuffer) {
        let mut player = Player::new(script);
        let ledger = SharedBuffer::default();
        let config = DtlsClientConfig::new(&IDENTITY.certificate_pem).expect("client config");
        let mut client = RepClient::new(&config, MTU, token(), START_MS)
            .expect("client")
            .with_ledger(LedgerWriter::new(Box::new(ledger.clone())));
        let mut server = TestServer::new();
        let started = Instant::now();
        let clock = || START_MS + u64::try_from(started.elapsed().as_millis()).expect("ms");
        let mut registered = false;
        let mut pending = Vec::new();
        let mut seen = Vec::new();
        while !player.finished() {
            assert!(
                started.elapsed() < RUN_LIMIT,
                "phase {}",
                player.phase_name()
            );
            if registered {
                player
                    .tick(&mut client, std::mem::take(&mut pending), unix_ms())
                    .expect("tick");
            }
            let now = clock();
            for datagram in client.poll(now).expect("client poll") {
                for envelope in server.receive(now, &datagram) {
                    answer(&mut server, &envelope, &mut seen);
                }
            }
            for datagram in server.poll(now) {
                for event in client.receive(now, &datagram).expect("client receive") {
                    match event {
                        RepEvent::Registered(_) => registered = true,
                        RepEvent::Message(received) => pending.push(received),
                        _ => {}
                    }
                }
            }
            std::thread::sleep(LOOP_PAUSE);
        }
        for _ in 0..CLOSING_POLLS {
            for datagram in client.poll(clock()).expect("client poll") {
                server.receive(clock(), &datagram);
            }
        }
        (player.into_notes(), seen, ledger)
    }

    #[test]
    fn the_bot_sends_the_window_as_planned() {
        let (messages, window, states) = retail();
        let mut script = Script::of(&messages, window, &states, None).expect("script");
        script.gm_lines = vec![GM_LINE.to_owned()];
        let plan = script.plan.clone();
        let (notes, seen, ledger) = play(script);
        let zero_ms = notes.zero_ms.expect("played");
        assert_eq!(notes.gm_lines, [GM_LINE]);
        assert_eq!(notes.sent, plan.sends.len());
        assert_eq!(
            notes.echoes,
            [EchoValue {
                record: plan.sends[3].record,
                type_index: ACK_PHASING_TYPE_INDEX,
                retail: RETAIL_SEQUENCE,
                ours: OUR_SEQUENCE,
            }]
        );
        assert!(
            notes
                .held
                .iter()
                .any(|held| held.record.is_none() && held.type_index == ACK_PHASING_TYPE_INDEX),
            "our login 6310 has no recorded answer before the window: {:?}",
            notes.held
        );
        let chat_at = seen
            .iter()
            .position(|type_index| *type_index == SEND_CHAT_MESSAGE_TYPE_INDEX)
            .expect("the GM line");
        let first_input = seen
            .iter()
            .position(|type_index| *type_index == RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX)
            .expect("an input");
        assert!(chat_at < first_input, "the GM line comes before the window");
        assert!(seen.contains(&TIME_SYNC_REQUEST_TYPE_INDEX));

        let identity = Identity {
            from: ENTITY,
            to: OTHER_ENTITY,
        };
        let expected: Vec<Vec<u8>> = plan
            .sends
            .iter()
            .map(|send| match send.kind {
                SendKind::PhasingAck => {
                    echo_phasing_ack(&send.payload, identity, OUR_SEQUENCE)
                        .expect("echo")
                        .payload
                }
                _ => rewrite_own_entity(&send.payload, identity).expect("R1"),
            })
            .collect();
        let bytes = ledger.bytes();
        let span = connections(&bytes).expect("connections")[0];
        let sent: Vec<RawMessage> = connection_messages(&bytes, span.id)
            .expect("bot ledger")
            .messages
            .into_iter()
            .filter(|message| {
                message.direction == CLIENT_TO_SERVER && expected.contains(&message.payload)
            })
            .collect();
        assert_eq!(sent.len(), plan.sends.len(), "each planned message once");
        let tick_ms = u64::try_from(TICK.as_millis()).expect("ms");
        for ((message, send), payload) in sent.iter().zip(&plan.sends).zip(&expected) {
            assert_eq!(&message.payload, payload, "in order");
            assert_eq!(message.channel, send.channel);
            assert_eq!(message.reliable, send.reliable);
            let offset = message.time_ms - zero_ms;
            assert!(
                (send.offset_ms..=send.offset_ms + tick_ms).contains(&offset),
                "record {}: offset {offset} ms, planned {} ms",
                send.record,
                send.offset_ms
            );
        }
        assert_eq!(
            sent[0].record, sent[1].record,
            "the two inputs of one recorded datagram leave in one datagram"
        );
    }

    /// A capture that began after the login holds no 4248: the bot sends ours, and our server
    /// takes the player into the game.
    #[test]
    fn a_ledger_without_a_time_sync_request_gets_ours() {
        let (messages, window, states) = retail_with(&[]);
        let script = Script::of(&messages, window, &states, None).expect("script");
        assert_eq!(script.answers.time_sync, None);
        let (notes, seen, ledger) = play(script);
        assert!(seen.contains(&TIME_SYNC_REQUEST_TYPE_INDEX));
        assert!(
            notes
                .held
                .iter()
                .all(|held| held.type_index != TIME_SYNC_REQUEST_TYPE_INDEX),
            "{:?}",
            notes.held
        );
        let bytes = ledger.bytes();
        let span = connections(&bytes).expect("connections")[0];
        let ours = connection_messages(&bytes, span.id)
            .expect("bot ledger")
            .messages
            .into_iter()
            .filter(|message| message.direction == CLIENT_TO_SERVER)
            .find_map(|message| match client_message(&message.payload) {
                Ok((TIME_SYNC_REQUEST_TYPE_INDEX, body)) => Some(body),
                _ => None,
            })
            .expect("our 4248");
        assert_eq!(
            ClientFacetMsg::decode(TIME_SYNC_REQUEST_TYPE_INDEX, &ours)
                .expect("a facet call")
                .expect("decodes"),
            ClientFacetMsg::TimeSyncRequest {
                header: main_header(component::TIME, OTHER_ENTITY),
            }
        );
    }
}

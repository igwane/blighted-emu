// SPDX-License-Identifier: AGPL-3.0-or-later
//! The judge: the own states of a retail window against the bot's, matched by own-state number
//! (the client takes the input record whose counter equals the state's number: take-over
//! finding, section 2 step 1, Observed). Each pair is compared field by field on the wire
//! values each side has by the kept-value rule ([`nw_rep_client::own_state`]): equal or
//! differs, with no server rule and no limit.
//!
//! A number that comes twice in a side (the 16-bit number wraps) is matched in order: the
//! first retail state of a number with the first state of ours of that number, and so on.
//!
//! Over the pairs the judge also finds the slayer layer starts each side makes and matches them
//! a few numbers apart ([`Start`]), and checks that each new start stamp of ours names the
//! state that sends it ([`Stamp`]): a start a number apart from retail's keeps a different
//! stamp until the next start, so the field compare alone shows it in every state after it.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use nw_messages::{InputPosition, SLAYER_LAYERS};
use nw_rep_client::own_state::OwnState;

/// How many own-state numbers a layer start of ours may come before or after retail's and still
/// count as the same start: a server tick may land an input record apart.
pub const START_SLACK_NUMBERS: u16 = 2;

/// How long retail must play one base-layer and arm-layer sequence before the judge gives the
/// speeds there ([`ActionSpeed`]), ms: a shorter span holds too few own states for a mean.
pub const SPEED_MIN_SPAN_MS: u64 = 300;
/// Milliseconds in a second.
const MS_PER_S: f32 = 1000.0;

/// A time window, both ends included (Unix milliseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// First millisecond.
    pub from_ms: u64,
    /// Last millisecond.
    pub to_ms: u64,
}

impl Window {
    /// Whether `time_ms` lies in the window.
    pub const fn holds(self, time_ms: u64) -> bool {
        self.from_ms <= time_ms && time_ms <= self.to_ms
    }
}

/// One side: its own states, its window and the time its offsets count from.
#[derive(Debug, Clone, Copy)]
pub struct Side<'a> {
    /// The own states of the whole connection (the kept values need the states before the
    /// window).
    pub states: &'a [OwnState],
    /// The judged part.
    pub window: Window,
    /// Offsets in the report count from here.
    pub zero_ms: u64,
}

/// A part of a slayer layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerPart {
    /// The slayer state.
    State,
    /// The state number in which it started.
    Started,
    /// The slayer sequence.
    Sequence,
}

/// A compared wire field, in compare order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// The slot-select byte.
    SlotSelect,
    /// Which slot-0 children the state sent.
    SentChildren,
    /// A part of slayer layer `0` to 3.
    Layer(usize, LayerPart),
    /// The place (`pos10` and the offset from it).
    Place,
    /// The facing bytes.
    Rotation,
    /// The teleport number.
    Teleport,
}

/// One retail state and ours of the same number.
#[derive(Debug, Clone, PartialEq)]
pub struct Pair {
    /// The own-state number.
    pub number: u16,
    /// The retail state.
    pub retail: OwnState,
    /// Ours.
    pub ours: OwnState,
    /// The retail state's milliseconds after its zero.
    pub retail_offset_ms: u64,
    /// Ours after our zero.
    pub ours_offset_ms: u64,
    /// The fields that differ, in compare order.
    pub differences: Vec<Field>,
}

impl Pair {
    /// The distance between the two places in metres; `None` when a side has no place.
    pub fn place_gap_m(&self) -> Option<f32> {
        let (Some(retail), Some(ours)) = (self.retail.kept.place, self.ours.kept.place) else {
            return None;
        };
        Some(distance_m(retail, ours))
    }
}

/// A state of one side whose number the other side does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lone {
    /// The number.
    pub number: u16,
    /// Milliseconds after the side's zero.
    pub offset_ms: u64,
}

/// One layer start: a pair where a slayer layer's state, start stamp or sequence changed from
/// the pair before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Start {
    /// The own-state number.
    pub number: u16,
    /// The slayer layer.
    pub layer: usize,
    /// The new slayer state.
    pub state: Option<u64>,
    /// The new slayer sequence.
    pub sequence: Option<u64>,
}

/// A new start stamp of ours that breaks the stamp rule: a new stamp names a state after the
/// pair before it and not after the state that sends it. Retail keeps the rule in 1,879 of its
/// 1,900 stamp changes in 64 retail windows with own bow or musket hip fire (2026-12-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    /// The own-state number that sends it.
    pub number: u16,
    /// The slayer layer.
    pub layer: usize,
    /// The new start stamp.
    pub started: u16,
}

/// The mean ground speed of each side over the pairs where retail plays one base-layer and one
/// arm-layer sequence. Both sides have the same keys at the same numbers, so a gap is a speed
/// of ours that retail does not have, and the client corrects a body that runs ahead of it or
/// falls behind it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ActionSpeed {
    /// Retail's base-layer sequence.
    pub base: Option<u64>,
    /// Retail's arm-layer sequence.
    pub arms: Option<u64>,
    /// How long retail played them, ms.
    pub retail_ms: u64,
    /// Retail's mean ground speed there, m/s.
    pub retail_mps: f32,
    /// Ours over the same pairs, m/s.
    pub ours_mps: f32,
}

/// What the judge found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Judgement {
    /// The matched pairs, in retail order.
    pub pairs: Vec<Pair>,
    /// Retail's layer starts that ours does not make within [`START_SLACK_NUMBERS`].
    pub missing_starts: Vec<Start>,
    /// Our layer starts that retail does not make within [`START_SLACK_NUMBERS`].
    pub extra_starts: Vec<Start>,
    /// Our new start stamps that break the stamp rule.
    pub stamps: Vec<Stamp>,
    /// Retail states whose number we did not send.
    pub only_retail: Vec<Lone>,
    /// Our states whose number retail did not send.
    pub only_ours: Vec<Lone>,
    /// States in the window without a number: retail, ours.
    pub without_number: [usize; 2],
    /// The speeds of each retail base-layer and arm-layer sequence played at least
    /// [`SPEED_MIN_SPAN_MS`], longest first.
    pub speeds: Vec<ActionSpeed>,
}

impl Judgement {
    /// The first divergence: the first pair in retail order with a difference, and its first
    /// field.
    pub fn first_divergence(&self) -> Option<(&Pair, Field)> {
        self.pairs
            .iter()
            .find_map(|pair| pair.differences.first().map(|field| (pair, *field)))
    }

    /// The differences over all pairs.
    pub fn difference_count(&self) -> usize {
        self.pairs.iter().map(|pair| pair.differences.len()).sum()
    }

    /// How many pairs differ in each field, in the order the fields first differ.
    pub fn differences_by_field(&self) -> Vec<(Field, usize)> {
        let mut counts: Vec<(Field, usize)> = Vec::new();
        for field in self.pairs.iter().flat_map(|pair| &pair.differences) {
            match counts.iter_mut().find(|(counted, _)| counted == field) {
                Some((_, count)) => *count += 1,
                None => counts.push((*field, 1)),
            }
        }
        counts
    }
}

/// The slayer layer of the body's moves.
const BASE_LAYER: usize = 0;
/// The slayer layer of the arms: its sequences name the weapon (retail run
/// `rapid-movement-and-weapons`: a bow hip shot `33/4720`, a musket hip shot `33/74`).
const ARMS_LAYER: usize = 1;
/// The sequence of a layer at rest.
const REST_SEQUENCE: u64 = 0;

/// The arm-layer sequences other than the rest that `side` plays in its window.
fn arm_sequences(side: Side<'_>) -> BTreeSet<u64> {
    side.states
        .iter()
        .filter(|state| side.window.holds(state.time_ms))
        .filter_map(|state| state.kept.layers[ARMS_LAYER].sequence)
        .filter(|&sequence| sequence != REST_SEQUENCE)
        .collect()
}

/// The difference that stops the judge when both sides play arm actions and share none: the
/// two characters hold different weapons (a ledger that starts after the login sends no slot
/// list, so the bot's gear may not be retail's), not a fault of the server's actions.
pub fn weapon_difference(retail: Side<'_>, ours: Side<'_>) -> Option<String> {
    let (retail, ours) = (arm_sequences(retail), arm_sequences(ours));
    let listed = |sequences: &BTreeSet<u64>| {
        sequences
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    };
    (!retail.is_empty() && !ours.is_empty() && retail.is_disjoint(&ours)).then(|| {
        format!(
            "weapon: retail's arm-layer (L1) sequences {} and ours {} share none: the two \
             characters hold different weapons",
            listed(&retail),
            listed(&ours)
        )
    })
}

/// Judges `ours` against `retail`.
pub fn judge(retail: Side<'_>, ours: Side<'_>) -> Judgement {
    let mut judgement = Judgement::default();
    let (retail_numbered, retail_without) = numbered(retail);
    let (ours_numbered, ours_without) = numbered(ours);
    judgement.without_number = [retail_without, ours_without];
    let mut ours_by_number: HashMap<u16, VecDeque<&OwnState>> = HashMap::new();
    for &(number, state) in &ours_numbered {
        ours_by_number.entry(number).or_default().push_back(state);
    }
    let mut matched_ours: HashMap<u16, usize> = HashMap::new();
    for (number, state) in retail_numbered {
        let retail_offset_ms = state.time_ms.saturating_sub(retail.zero_ms);
        let Some(our_state) = ours_by_number
            .get_mut(&number)
            .and_then(VecDeque::pop_front)
        else {
            judgement.only_retail.push(Lone {
                number,
                offset_ms: retail_offset_ms,
            });
            continue;
        };
        *matched_ours.entry(number).or_default() += 1;
        judgement.pairs.push(Pair {
            number,
            differences: differences(state, our_state),
            retail: state.clone(),
            ours: our_state.clone(),
            retail_offset_ms,
            ours_offset_ms: our_state.time_ms.saturating_sub(ours.zero_ms),
        });
    }
    for (number, state) in ours_numbered {
        let matched = matched_ours.entry(number).or_default();
        if *matched > 0 {
            *matched -= 1;
            continue;
        }
        judgement.only_ours.push(Lone {
            number,
            offset_ms: state.time_ms.saturating_sub(ours.zero_ms),
        });
    }
    let retail_starts = starts(&judgement.pairs, |pair| &pair.retail);
    let our_starts = starts(&judgement.pairs, |pair| &pair.ours);
    judgement.missing_starts = unmatched(&retail_starts, &our_starts);
    judgement.extra_starts = unmatched(&our_starts, &retail_starts);
    judgement.stamps = stamps(&judgement.pairs);
    judgement.speeds = action_speeds(&judgement.pairs);
    judgement
}

/// The ground each side moved, and in how long, under one pair of retail sequences.
#[derive(Debug, Default)]
struct Travel {
    retail_m: f32,
    retail_ms: u64,
    ours_m: f32,
    ours_ms: u64,
}

/// The speeds of `pairs` by retail's base-layer and arm-layer sequence of the later pair of
/// each two ([`Judgement::speeds`]).
fn action_speeds(pairs: &[Pair]) -> Vec<ActionSpeed> {
    let mut by_sequences: BTreeMap<(Option<u64>, Option<u64>), Travel> = BTreeMap::new();
    for window in pairs.windows(2) {
        let (before, now) = (&window[0], &window[1]);
        let (Some(retail_from), Some(retail_to), Some(ours_from), Some(ours_to)) = (
            before.retail.kept.place,
            now.retail.kept.place,
            before.ours.kept.place,
            now.ours.kept.place,
        ) else {
            continue;
        };
        let layers = now.retail.kept.layers;
        let travel = by_sequences
            .entry((layers[BASE_LAYER].sequence, layers[ARMS_LAYER].sequence))
            .or_default();
        travel.retail_m += ground_distance_m(retail_from, retail_to);
        travel.retail_ms += now.retail.time_ms.saturating_sub(before.retail.time_ms);
        travel.ours_m += ground_distance_m(ours_from, ours_to);
        travel.ours_ms += now.ours.time_ms.saturating_sub(before.ours.time_ms);
    }
    let mps = |metres: f32, ms: u64| {
        if ms == 0 {
            0.0
        } else {
            metres * MS_PER_S / ms as f32
        }
    };
    let mut speeds: Vec<ActionSpeed> = by_sequences
        .into_iter()
        .filter(|(_, travel)| travel.retail_ms >= SPEED_MIN_SPAN_MS)
        .map(|((base, arms), travel)| ActionSpeed {
            base,
            arms,
            retail_ms: travel.retail_ms,
            retail_mps: mps(travel.retail_m, travel.retail_ms),
            ours_mps: mps(travel.ours_m, travel.ours_ms),
        })
        .collect();
    speeds.sort_by_key(|speed| std::cmp::Reverse(speed.retail_ms));
    speeds
}

/// The layer starts of one side (`side` picks its state of a pair), in pair order.
fn starts(pairs: &[Pair], side: impl Fn(&Pair) -> &OwnState) -> Vec<Start> {
    let mut out = Vec::new();
    for window in pairs.windows(2) {
        let (before, now) = (&side(&window[0]).kept, &side(&window[1]).kept);
        for layer in 0..SLAYER_LAYERS {
            let (old, new) = (before.layers[layer], now.layers[layer]);
            if (old.state, old.started, old.sequence) != (new.state, new.started, new.sequence) {
                out.push(Start {
                    number: window[1].number,
                    layer,
                    state: new.state,
                    sequence: new.sequence,
                });
            }
        }
    }
    out
}

/// The starts of `starts` that `others` has no match for: the same layer, state and sequence,
/// at most [`START_SLACK_NUMBERS`] numbers apart; each start of `others` matches once.
fn unmatched(starts: &[Start], others: &[Start]) -> Vec<Start> {
    let mut used = vec![false; others.len()];
    starts
        .iter()
        .filter(|start| {
            let found = others.iter().enumerate().position(|(index, other)| {
                !used[index]
                    && (other.layer, other.state, other.sequence)
                        == (start.layer, start.state, start.sequence)
                    && numbers_apart(other.number, start.number) <= START_SLACK_NUMBERS
            });
            found.inspect(|index| used[*index] = true).is_none()
        })
        .copied()
        .collect()
}

/// How far apart two own-state numbers are, over the 16-bit wrap.
fn numbers_apart(left: u16, right: u16) -> u16 {
    left.wrapping_sub(right).min(right.wrapping_sub(left))
}

/// Our new start stamps in `pairs` that break the stamp rule ([`Stamp`]).
fn stamps(pairs: &[Pair]) -> Vec<Stamp> {
    let mut out = Vec::new();
    for window in pairs.windows(2) {
        let (before, now) = (&window[0], &window[1]);
        for layer in 0..SLAYER_LAYERS {
            let Some(started) = now.ours.kept.layers[layer].started else {
                continue;
            };
            let after_before = started.wrapping_sub(before.number);
            if before.ours.kept.layers[layer].started == Some(started)
                || (1..=now.number.wrapping_sub(before.number)).contains(&after_before)
            {
                continue;
            }
            out.push(Stamp {
                number: now.number,
                layer,
                started,
            });
        }
    }
    out
}

/// The states of `side` in its window that have a number, in order, and how many have none.
fn numbered(side: Side<'_>) -> (Vec<(u16, &OwnState)>, usize) {
    let mut without = 0;
    let mut out = Vec::new();
    for state in side
        .states
        .iter()
        .filter(|state| side.window.holds(state.time_ms))
    {
        match state.kept.number {
            Some(number) => out.push((number, state)),
            None => without += 1,
        }
    }
    (out, without)
}

/// The fields of two states of one number that differ, in compare order.
pub fn differences(retail: &OwnState, ours: &OwnState) -> Vec<Field> {
    let mut out = Vec::new();
    if retail.fields.slot_select != ours.fields.slot_select {
        out.push(Field::SlotSelect);
    }
    if retail.fields.sent != ours.fields.sent {
        out.push(Field::SentChildren);
    }
    for layer in 0..SLAYER_LAYERS {
        let (left, right) = (retail.kept.layers[layer], ours.kept.layers[layer]);
        for (part, equal) in [
            (LayerPart::State, left.state == right.state),
            (LayerPart::Started, left.started == right.started),
            (LayerPart::Sequence, left.sequence == right.sequence),
        ] {
            if !equal {
                out.push(Field::Layer(layer, part));
            }
        }
    }
    if retail.kept.place != ours.kept.place {
        out.push(Field::Place);
    }
    if retail.kept.rotation != ours.kept.rotation {
        out.push(Field::Rotation);
    }
    if retail.kept.teleport != ours.kept.teleport {
        out.push(Field::Teleport);
    }
    out
}

/// The distance between two places over the ground (height left out), in metres.
fn ground_distance_m(left: InputPosition, right: InputPosition) -> f32 {
    (left.x - right.x).hypot(left.y - right.y)
}

/// The straight distance between two places, in metres.
pub fn distance_m(left: InputPosition, right: InputPosition) -> f32 {
    let dx = left.x - right.x;
    let dy = left.y - right.y;
    let dz = left.z() - right.z();
    (dx * dx + dy * dy + dz * dz).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_rep_client::test_data::{OwnAlc, STEP_MS, own_states_of};

    const HIGH: u8 = 0x01;
    const WALK: u64 = 26;
    const RUN: u64 = 27;
    const STATES: u8 = 6;
    /// The state whose body layer the changed copy changes.
    const CHANGED: u8 = 3;

    fn states(changed: Option<u8>) -> Vec<OwnAlc> {
        (0..STATES)
            .map(|low| OwnAlc {
                number_low: Some(low),
                number_high: (low == 0).then_some(HIGH),
                body_state: Some(if Some(low) == changed { RUN } else { WALK }),
                ..OwnAlc::default()
            })
            .collect()
    }

    fn side(states: &[OwnState]) -> Side<'_> {
        let from_ms = states.first().map_or(0, |state| state.time_ms);
        Side {
            states,
            window: Window {
                from_ms,
                to_ms: u64::MAX,
            },
            zero_ms: from_ms,
        }
    }

    #[test]
    fn a_window_against_itself_has_no_difference() {
        let read = own_states_of(&states(None));
        let judgement = judge(side(&read.states), side(&read.states));
        assert_eq!(judgement.pairs.len(), usize::from(STATES));
        assert_eq!(judgement.difference_count(), 0);
        assert!(judgement.first_divergence().is_none());
        assert!(judgement.only_retail.is_empty() && judgement.only_ours.is_empty());
    }

    #[test]
    fn one_changed_layer_byte_is_one_difference_at_its_number() {
        let retail = own_states_of(&states(None));
        let ours = own_states_of(&states(Some(CHANGED)));
        let judgement = judge(side(&retail.states), side(&ours.states));
        assert_eq!(judgement.difference_count(), 1);
        let (pair, field) = judgement.first_divergence().expect("a divergence");
        assert_eq!(pair.number, u16::from_be_bytes([HIGH, CHANGED]));
        assert_eq!(field, Field::Layer(0, LayerPart::State));
        assert_eq!(pair.retail_offset_ms, u64::from(CHANGED) * STEP_MS);
    }

    #[test]
    fn numbers_of_one_side_alone_are_listed() {
        let retail = own_states_of(&states(None));
        let ours = own_states_of(&states(None)[..usize::from(STATES) - 1]);
        let judgement = judge(side(&retail.states), side(&ours.states));
        assert_eq!(
            judgement.only_retail,
            vec![Lone {
                number: u16::from_be_bytes([HIGH, STATES - 1]),
                offset_ms: u64::from(STATES - 1) * STEP_MS,
            }]
        );
        assert!(judgement.only_ours.is_empty());
        let reverse = judge(side(&ours.states), side(&retail.states));
        assert_eq!(reverse.only_ours.len(), 1);
    }

    #[test]
    fn arm_sequences_with_none_in_common_are_a_weapon_difference() {
        const BOW_SHOT: u64 = 4720;
        const MUSKET_SHOT: u64 = 74;
        let read = own_states_of(&states(None)).states;
        let arms = |sequence: u64| {
            let mut states = read.clone();
            states[1].kept.layers[UPPER_LAYER].sequence = Some(sequence);
            states[2].kept.layers[UPPER_LAYER].sequence = Some(REST_SEQUENCE);
            states
        };
        let (bow, musket) = (arms(BOW_SHOT), arms(MUSKET_SHOT));
        let line = weapon_difference(side(&bow), side(&musket)).expect("different weapons");
        assert!(line.contains("sequences 4720 and ours 74"), "{line}");
        assert_eq!(weapon_difference(side(&bow), side(&bow)), None);
        assert_eq!(
            weapon_difference(side(&bow), side(&read)),
            None,
            "a side with no arm action names no weapon"
        );
    }

    /// An upper-layer state of the start tests.
    const UPPER: u64 = 33;
    /// The upper layer.
    const UPPER_LAYER: usize = 1;

    /// `read`'s states with the upper layer started at the state `from` on, stamped `started`.
    fn upper_from(read: &[OwnState], from: usize, started: u16) -> Vec<OwnState> {
        let mut states = read.to_vec();
        for state in &mut states[from..] {
            state.kept.layers[UPPER_LAYER].state = Some(UPPER);
            state.kept.layers[UPPER_LAYER].started = Some(started);
        }
        states
    }

    /// The number of the state at `index` of [`states`].
    fn number_at(index: usize) -> u16 {
        u16::from_be_bytes([HIGH, u8::try_from(index).expect("small")])
    }

    #[test]
    fn a_start_within_the_slack_matches_and_one_past_it_is_missing_and_extra() {
        const RETAIL_START: usize = 1;
        let read = own_states_of(&states(None)).states;
        let retail = upper_from(&read, RETAIL_START, number_at(RETAIL_START));
        let near_at = RETAIL_START + usize::from(START_SLACK_NUMBERS);
        let near = upper_from(&read, near_at, number_at(near_at));
        let judgement = judge(side(&retail), side(&near));
        assert!(judgement.missing_starts.is_empty(), "{judgement:?}");
        assert!(judgement.extra_starts.is_empty(), "{judgement:?}");
        let far_at = near_at + 1;
        let far = upper_from(&read, far_at, number_at(far_at));
        let judgement = judge(side(&retail), side(&far));
        let start = |index| Start {
            number: number_at(index),
            layer: UPPER_LAYER,
            state: Some(UPPER),
            sequence: None,
        };
        assert_eq!(judgement.missing_starts, vec![start(RETAIL_START)]);
        assert_eq!(judgement.extra_starts, vec![start(far_at)]);
    }

    #[test]
    fn a_start_stamp_must_name_the_state_that_sends_it() {
        const START: usize = 2;
        let read = own_states_of(&states(None)).states;
        let kept = upper_from(&read, START, number_at(START));
        assert!(judge(side(&kept), side(&kept)).stamps.is_empty());
        let late = upper_from(&read, START, number_at(START + 1));
        assert_eq!(
            judge(side(&kept), side(&late)).stamps,
            vec![Stamp {
                number: number_at(START),
                layer: UPPER_LAYER,
                started: number_at(START + 1),
            }]
        );
    }

    #[test]
    fn the_differences_are_counted_by_field() {
        const START: usize = 2;
        let read = own_states_of(&states(None)).states;
        let ours = upper_from(&read, START, number_at(START));
        let judgement = judge(side(&read), side(&ours));
        let after = usize::from(STATES) - START;
        assert_eq!(
            judgement.differences_by_field(),
            vec![
                (Field::Layer(UPPER_LAYER, LayerPart::State), after),
                (Field::Layer(UPPER_LAYER, LayerPart::Started), after),
            ]
        );
    }

    #[test]
    fn the_speeds_are_given_by_retail_sequences_played_long_enough() {
        /// Milliseconds between two states.
        const STEP: u64 = 100;
        const RETAIL_STEP_M: f32 = 0.3;
        const OURS_STEP_M: f32 = 0.4;
        const RUN_SEQUENCE: u64 = 1570;
        const SHOT_SEQUENCE: u64 = 74;
        const TOLERANCE_MPS: f32 = 0.01;
        let read = own_states_of(&states(None)).states;
        let moved = |step_m: f32| {
            let mut states = read.clone();
            for (index, state) in states.iter_mut().enumerate() {
                let index = u16::try_from(index).expect("small");
                state.time_ms = u64::from(index) * STEP;
                state.kept.place = InputPosition::from_metres(f32::from(index) * step_m, 0.0, 0.0);
                state.kept.layers[0].sequence = Some(RUN_SEQUENCE);
            }
            let last = states.len() - 1;
            states[last].kept.layers[UPPER_LAYER].sequence = Some(SHOT_SEQUENCE);
            states
        };
        let (retail, ours) = (moved(RETAIL_STEP_M), moved(OURS_STEP_M));
        let speeds = judge(side(&retail), side(&ours)).speeds;
        assert_eq!(
            speeds.len(),
            1,
            "the shot's one step is too short: {speeds:?}"
        );
        let run = speeds[0];
        assert_eq!((run.base, run.arms), (Some(RUN_SEQUENCE), None));
        assert_eq!(run.retail_ms, (u64::from(STATES) - 2) * STEP);
        let per_s = MS_PER_S / STEP as f32;
        assert!(
            (run.retail_mps - RETAIL_STEP_M * per_s).abs() < TOLERANCE_MPS,
            "{run:?}"
        );
        assert!(
            (run.ours_mps - OURS_STEP_M * per_s).abs() < TOLERANCE_MPS,
            "{run:?}"
        );
    }

    #[test]
    fn the_window_leaves_out_the_states_outside_it() {
        let read = own_states_of(&states(None));
        let mut retail = side(&read.states);
        retail.window.to_ms = retail.window.from_ms;
        let judgement = judge(retail, side(&read.states));
        assert_eq!(judgement.pairs.len(), 1);
        assert_eq!(judgement.only_ours.len(), usize::from(STATES) - 1);
    }

    /// 5.5 on retail bytes: the first minute of the newchar ledger's longest connection against
    /// itself gives no difference; a copy with one changed body layer state gives exactly one,
    /// at that number.
    #[cfg(feature = "local-data")]
    #[test]
    fn a_retail_window_against_itself_and_a_changed_copy() {
        use nw_rep_client::retail_ledgers::{NEWCHAR_LEDGER, read_retail_ledger};
        /// The judged part from the connection's first own state.
        const WINDOW_MS: u64 = 60_000;
        let Some(ledger) = read_retail_ledger(NEWCHAR_LEDGER) else {
            return;
        };
        let span = nw_capture::connections(&ledger)
            .expect("connections")
            .into_iter()
            .max_by_key(|span| span.records)
            .expect("a connection");
        let messages = nw_capture::connection_messages(&ledger, span.id)
            .expect("messages")
            .messages;
        let read = nw_rep_client::own_state::own_states(&messages);
        let first = read
            .states
            .iter()
            .find(|state| state.kept.number.is_some())
            .expect("a numbered own state");
        let window = Window {
            from_ms: first.time_ms,
            to_ms: first.time_ms + WINDOW_MS,
        };
        let side = |states| Side {
            states,
            window,
            zero_ms: window.from_ms,
        };
        let itself = judge(side(&read.states), side(&read.states));
        assert!(!itself.pairs.is_empty());
        assert_eq!(itself.difference_count(), 0);
        let mut changed = read.states.clone();
        let target = changed
            .iter()
            .position(|state| {
                window.holds(state.time_ms)
                    && state.kept.number.is_some()
                    && state.kept.layers[0].state.is_some()
            })
            .expect("a state with a body layer");
        let state = &mut changed[target];
        state.kept.layers[0].state = state.kept.layers[0].state.map(|value| value ^ 1);
        let number = state.kept.number;
        let judgement = judge(side(&read.states), side(&changed));
        assert_eq!(judgement.difference_count(), 1);
        let (pair, field) = judgement.first_divergence().expect("a divergence");
        assert_eq!(Some(pair.number), number);
        assert_eq!(field, Field::Layer(0, LayerPart::State));
        println!(
            "{NEWCHAR_LEDGER}: {} pairs in {WINDOW_MS} ms, {} unread server messages",
            itself.pairs.len(),
            read.unread.len()
        );
    }
}

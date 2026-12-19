// SPDX-License-Identifier: AGPL-3.0-or-later
//! The judge's report: tab-separated lines. The first divergence comes first, then the counts:
//! the layer starts retail makes and ours does not (and the other way), the start stamps of ours
//! that break the stamp rule and the differences of each field; then one line per matched
//! number, then the numbers of one side alone, the states without a number, the server
//! messages and streams that did not read, and the parts the bot sends as recorded.
//!
//! The report of a run ([`render_run`]) starts with the START DIFFERS mark (design 2.4), the
//! setup, the held messages and the echo values ([`RunNotes`]), then the judge's report.

use std::fmt::Write as _;

use nw_capture::{ConnectionId, StreamFailure};
use nw_messages::{InputPosition, LayerChange};
use nw_rep_client::own_state::{OwnState, Unread};
use nw_rep_client::rewrite::SENT_AS_RECORDED;

use crate::judge::{Field, Judgement, LayerPart, Lone, Pair, Stamp, Start, Window};

/// Digits after the point of a place or a gap.
const METRE_DIGITS: usize = 3;
/// Digits after the point of a speed in m/s.
const SPEED_DIGITS: usize = 2;
/// What the report writes for a value a side does not have.
const NONE: &str = "-";
/// A shift the report shows and does not hide (movement note section 11).
const KNOWN_SEQUENCE_SHIFT: &str = "our slayer sequence ids are one more than the client's \
     (movement note section 11); they show here as differences";

/// Where one side's states came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideSource {
    /// The ledger path as given.
    pub ledger: String,
    /// The connection.
    pub connection: ConnectionId,
    /// The judged window.
    pub window: Window,
    /// The time offsets count from.
    pub zero_ms: u64,
    /// The server messages whose own states did not read.
    pub unread: Vec<Unread>,
    /// The streams that stopped.
    pub failures: Vec<StreamFailure>,
}

/// A message the bot did not send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// Its record in the retail ledger; `None` when no recorded message was there to send.
    pub record: Option<u32>,
    /// Its type.
    pub type_index: u64,
    /// Why.
    pub reason: String,
}

/// An echo field the bot sent: the recorded value and ours.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EchoValue {
    /// The record in the retail ledger.
    pub record: u32,
    /// The type.
    pub type_index: u64,
    /// The recorded value.
    pub retail: u8,
    /// Ours.
    pub ours: u8,
}

/// What a run did besides the judged own states.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunNotes {
    /// The GM lines sent before the window.
    pub gm_lines: Vec<String>,
    /// The retail records of the lead-in inputs sent after the GM lines.
    pub lead_in: Vec<u32>,
    /// The tree calls sent after the lead-in (`crate::tree`), in order.
    pub tree_calls: Vec<String>,
    /// The setup items no GM line matched.
    pub cannot_yet: Vec<String>,
    /// The start fields that differ (design 2.4); the run is then not judged.
    pub start_differs: Vec<String>,
    /// The start differences that do not stop the judge (design 2.4).
    pub start_notes: Vec<String>,
    /// The bot's window zero (Unix milliseconds); `None` when the window was not played.
    pub zero_ms: Option<u64>,
    /// The recorded messages sent.
    pub sent: usize,
    /// The messages held.
    pub held: Vec<Held>,
    /// The echo values sent.
    pub echoes: Vec<EchoValue>,
    /// Other events of the run, one line each.
    pub notes: Vec<String>,
}

/// One judged run: both sides and the judgement.
#[derive(Debug, Clone, Copy)]
pub struct Judged<'a> {
    /// The retail side.
    pub retail: &'a SideSource,
    /// The bot's side.
    pub ours: &'a SideSource,
    /// The judgement.
    pub judgement: &'a Judgement,
}

/// The report of a run: the notes, then the judge's report when the window was played.
pub fn render_run(notes: &RunNotes, judged: Option<Judged<'_>>) -> String {
    let mut out = String::new();
    // Writes to a `String` do not fail.
    let _ = write_run(&mut out, notes, judged);
    out
}

fn write_run(out: &mut String, notes: &RunNotes, judged: Option<Judged<'_>>) -> std::fmt::Result {
    writeln!(out, "# retail-bot run")?;
    if notes.start_differs.is_empty() {
        writeln!(out, "START DIFFERS	none")?;
    } else {
        writeln!(
            out,
            "START DIFFERS	{}	not judged (design 2.4): the lines below are shown only",
            notes.start_differs.join("; ")
        )?;
    }
    for note in &notes.start_notes {
        writeln!(out, "start note	{note}")?;
    }
    for line in &notes.gm_lines {
        writeln!(out, "gm line sent	{line}")?;
    }
    for record in &notes.lead_in {
        writeln!(out, "lead-in sent\trecord {record}")?;
    }
    for call in &notes.tree_calls {
        writeln!(out, "tree call sent\t{call}")?;
    }
    for item in &notes.cannot_yet {
        writeln!(out, "cannot yet	{item}")?;
    }
    writeln!(
        out,
        "sent	{}	bot zero	{}",
        notes.sent,
        optional(notes.zero_ms)
    )?;
    for held in &notes.held {
        writeln!(
            out,
            "held	record {}	type {}	{}",
            optional(held.record),
            held.type_index,
            held.reason
        )?;
    }
    for echo in &notes.echoes {
        writeln!(
            out,
            "echo	record {}	type {}	retail {}	ours {}",
            echo.record, echo.type_index, echo.retail, echo.ours
        )?;
    }
    for note in &notes.notes {
        writeln!(out, "note	{note}")?;
    }
    match judged {
        Some(judged) => write_report(out, judged.retail, judged.ours, judged.judgement),
        None => writeln!(out, "not judged	the window was not played"),
    }
}

/// The report of `judgement` of `ours` against `retail`.
pub fn render(retail: &SideSource, ours: &SideSource, judgement: &Judgement) -> String {
    let mut out = String::new();
    // Writes to a `String` do not fail.
    let _ = write_report(&mut out, retail, ours, judgement);
    out
}

fn write_report(
    out: &mut String,
    retail: &SideSource,
    ours: &SideSource,
    judgement: &Judgement,
) -> std::fmt::Result {
    writeln!(out, "# retail-bot judge")?;
    for (name, side) in [("retail", retail), ("ours", ours)] {
        writeln!(
            out,
            "{name}\t{}\tconnection {}:{}\twindow {}..{} ms\tzero {} ms",
            side.ledger,
            side.connection.context,
            side.connection.number,
            side.window.from_ms,
            side.window.to_ms,
            side.zero_ms
        )?;
    }
    match judgement.first_divergence() {
        Some((pair, field)) => writeln!(
            out,
            "FIRST DIVERGENCE\tn={:04x}\t{}\tretail {}\tours {}",
            pair.number,
            field_name(field),
            field_value(&pair.retail, field),
            field_value(&pair.ours, field)
        )?,
        None => writeln!(out, "FIRST DIVERGENCE\tnone")?,
    }
    let differing = judgement
        .pairs
        .iter()
        .filter(|pair| !pair.differences.is_empty())
        .count();
    writeln!(
        out,
        "pairs\t{}\tpairs that differ\t{differing}\tdifferences\t{}",
        judgement.pairs.len(),
        judgement.difference_count()
    )?;
    writeln!(
        out,
        "starts missing\t{}\t{}",
        judgement.missing_starts.len(),
        start_list(&judgement.missing_starts)
    )?;
    writeln!(
        out,
        "starts extra\t{}\t{}",
        judgement.extra_starts.len(),
        start_list(&judgement.extra_starts)
    )?;
    writeln!(
        out,
        "stamps off\t{}\t{}",
        judgement.stamps.len(),
        stamp_list(&judgement.stamps)
    )?;
    let by_field: Vec<String> = judgement
        .differences_by_field()
        .into_iter()
        .map(|(field, count)| format!("{} {count}", field_name(field)))
        .collect();
    writeln!(out, "differences by field\t{}", by_field.join(", "))?;
    for speed in &judgement.speeds {
        writeln!(
            out,
            "speed\tL0 {} L1 {}\tretail {} ms\tretail {:.SPEED_DIGITS$} m/s\t\
             ours {:.SPEED_DIGITS$} m/s\tgap {:+.SPEED_DIGITS$} m/s",
            optional(speed.base),
            optional(speed.arms),
            speed.retail_ms,
            speed.retail_mps,
            speed.ours_mps,
            speed.ours_mps - speed.retail_mps
        )?;
    }
    writeln!(
        out,
        "n\tretail t+ms\tours t+ms\tsent retail/ours\tL0 retail/ours\tL1 retail/ours\t\
         L2 retail/ours\tL3 retail/ours\tpos gap m\trotation equal\tteleport retail/ours\tdiffers\t\
         place retail/ours"
    )?;
    for pair in &judgement.pairs {
        write_pair(out, pair)?;
    }
    writeln!(out, "only in retail\t{}", lone_list(&judgement.only_retail))?;
    writeln!(out, "only in ours\t{}", lone_list(&judgement.only_ours))?;
    let [retail_without, ours_without] = judgement.without_number;
    writeln!(
        out,
        "without a number\tretail {retail_without}\tours {ours_without}"
    )?;
    for (name, side) in [("retail", retail), ("ours", ours)] {
        for unread in &side.unread {
            writeln!(
                out,
                "unread server message\t{name}\trecord {}\t{}",
                unread.record, unread.reason
            )?;
        }
        for failure in &side.failures {
            writeln!(
                out,
                "stream stopped\t{name}\trecord {}\t{}",
                failure.record, failure.reason
            )?;
        }
    }
    writeln!(out, "known\t{KNOWN_SEQUENCE_SHIFT}")?;
    for part in SENT_AS_RECORDED {
        writeln!(out, "Unknown: sent as recorded\t{part}")?;
    }
    Ok(())
}

fn write_pair(out: &mut String, pair: &Pair) -> std::fmt::Result {
    let (retail, ours) = (&pair.retail, &pair.ours);
    write!(
        out,
        "{:04x}\t{}\t{}\t{}/{}",
        pair.number,
        pair.retail_offset_ms,
        pair.ours_offset_ms,
        children(&retail.fields.sent),
        children(&ours.fields.sent)
    )?;
    for (left, right) in retail.kept.layers.iter().zip(&ours.kept.layers) {
        write!(out, "\t{}/{}", layer(*left), layer(*right))?;
    }
    let gap = pair
        .place_gap_m()
        .map_or_else(|| NONE.to_owned(), |gap| format!("{gap:.METRE_DIGITS$}"));
    let differs: Vec<String> = pair
        .differences
        .iter()
        .map(|field| field_name(*field))
        .collect();
    let places = |kept: Option<InputPosition>| kept.map_or_else(|| NONE.to_owned(), place);
    writeln!(
        out,
        "\t{gap}\t{}\t{}/{}\t{}\t{}/{}",
        retail.kept.rotation == ours.kept.rotation,
        optional(retail.kept.teleport),
        optional(ours.kept.teleport),
        differs.join(","),
        places(retail.kept.place),
        places(ours.kept.place)
    )
}

/// The name of a field in the report.
fn field_name(field: Field) -> String {
    match field {
        Field::SlotSelect => "slot select".to_owned(),
        Field::SentChildren => "sent children".to_owned(),
        Field::Layer(layer, part) => format!(
            "L{layer} {}",
            match part {
                LayerPart::State => "state",
                LayerPart::Started => "started",
                LayerPart::Sequence => "sequence",
            }
        ),
        Field::Place => "place".to_owned(),
        Field::Rotation => "rotation".to_owned(),
        Field::Teleport => "teleport".to_owned(),
    }
}

/// The value of `field` of `state`.
fn field_value(state: &OwnState, field: Field) -> String {
    match field {
        Field::SlotSelect => format!("{:02x}", state.fields.slot_select),
        Field::SentChildren => children(&state.fields.sent),
        Field::Layer(layer, part) => {
            let kept = state.kept.layers[layer];
            match part {
                LayerPart::State => optional(kept.state),
                LayerPart::Started => started(kept.started),
                LayerPart::Sequence => optional(kept.sequence),
            }
        }
        Field::Place => state.kept.place.map_or_else(|| NONE.to_owned(), place),
        Field::Rotation => state
            .kept
            .rotation
            .as_deref()
            .map_or_else(|| NONE.to_owned(), hex),
        Field::Teleport => optional(state.kept.teleport),
    }
}

/// A layer as `state,started,sequence`.
fn layer(change: LayerChange) -> String {
    format!(
        "{},{},{}",
        optional(change.state),
        started(change.started),
        optional(change.sequence)
    )
}

fn started(value: Option<u16>) -> String {
    value.map_or_else(|| NONE.to_owned(), |value| format!("{value:04x}"))
}

fn optional<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| NONE.to_owned(), |value| value.to_string())
}

fn children(sent: &[usize]) -> String {
    let names: Vec<String> = sent.iter().map(usize::to_string).collect();
    names.join(",")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn place(at: InputPosition) -> String {
    format!(
        "{:.METRE_DIGITS$},{:.METRE_DIGITS$},{:.METRE_DIGITS$}",
        at.x,
        at.y,
        at.z()
    )
}

/// Starts as `number:Llayer=state/sequence`.
fn start_list(starts: &[Start]) -> String {
    let items: Vec<String> = starts
        .iter()
        .map(|start| {
            format!(
                "{:04x}:L{}={}/{}",
                start.number,
                start.layer,
                optional(start.state),
                optional(start.sequence)
            )
        })
        .collect();
    items.join(" ")
}

/// Stamps as `number:Llayer@started`.
fn stamp_list(stamps: &[Stamp]) -> String {
    let items: Vec<String> = stamps
        .iter()
        .map(|stamp| {
            format!(
                "{:04x}:L{}@{:04x}",
                stamp.number, stamp.layer, stamp.started
            )
        })
        .collect();
    items.join(" ")
}

fn lone_list(lones: &[Lone]) -> String {
    let items: Vec<String> = lones
        .iter()
        .map(|lone| format!("{:04x}@{}", lone.number, lone.offset_ms))
        .collect();
    items.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::{Side, judge};
    use nw_rep_client::test_data::{OwnAlc, own_states_of};

    const HIGH: u8 = 0x01;
    const WALK: u64 = 26;
    const RUN: u64 = 27;

    fn source(window: Window) -> SideSource {
        SideSource {
            ledger: "test".to_owned(),
            connection: ConnectionId {
                context: 7,
                number: 0,
            },
            window,
            zero_ms: window.from_ms,
            unread: Vec::new(),
            failures: Vec::new(),
        }
    }

    #[test]
    fn the_first_divergence_is_at_the_top_with_both_values() {
        let state = |body_state| OwnAlc {
            number_low: Some(0),
            number_high: Some(HIGH),
            body_state: Some(body_state),
            ..OwnAlc::default()
        };
        let retail = own_states_of(&[state(WALK)]);
        let ours = own_states_of(&[state(RUN)]);
        let window = Window {
            from_ms: 0,
            to_ms: u64::MAX,
        };
        let side = |states| Side {
            states,
            window,
            zero_ms: 0,
        };
        let judgement = judge(side(&retail.states), side(&ours.states));
        let text = render(&source(window), &source(window), &judgement);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[3],
            format!("FIRST DIVERGENCE\tn=0100\tL0 state\tretail {WALK}\tours {RUN}")
        );
        assert!(
            text.contains("\tL0 state\t-/-\n"),
            "the row ends in both places"
        );
        assert!(text.contains("starts missing\t0\t\n"), "{text}");
        assert!(text.contains("stamps off\t0\t\n"), "{text}");
        assert!(
            text.contains("differences by field\tL0 state 1\n"),
            "{text}"
        );
        assert!(text.contains("Unknown: sent as recorded\t"));
    }

    #[test]
    fn a_run_report_marks_a_start_that_differs_and_lists_held_messages() {
        const TYPE_INDEX: u64 = 998;
        let notes = RunNotes {
            start_differs: vec!["L0 state: retail Some(1), ours Some(2)".to_owned()],
            start_notes: vec!["input throttle".to_owned()],
            held: vec![Held {
                record: Some(4),
                type_index: TYPE_INDEX,
                reason: "throttle".to_owned(),
            }],
            echoes: vec![EchoValue {
                record: 5,
                type_index: TYPE_INDEX,
                retail: 1,
                ours: 2,
            }],
            ..RunNotes::default()
        };
        let text = render_run(&notes, None);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[1].starts_with("START DIFFERS\tL0 state"), "{text}");
        assert_eq!(lines[2], "start note\tinput throttle");
        assert!(text.contains("held\trecord 4\ttype 998\tthrottle\n"));
        assert!(text.contains("echo\trecord 5\ttype 998\tretail 1\tours 2\n"));
        assert!(text.ends_with("not judged\tthe window was not played\n"));
        let clean = render_run(&RunNotes::default(), None);
        assert!(clean.contains("START DIFFERS\tnone\n"));
    }

    #[test]
    fn no_difference_says_none() {
        let read = own_states_of(&[OwnAlc {
            number_low: Some(0),
            number_high: Some(HIGH),
            body_state: Some(WALK),
            ..OwnAlc::default()
        }]);
        let window = Window {
            from_ms: 0,
            to_ms: u64::MAX,
        };
        let side = Side {
            states: &read.states,
            window,
            zero_ms: 0,
        };
        let text = render(&source(window), &source(window), &judge(side, side));
        assert!(text.contains("FIRST DIVERGENCE\tnone\n"));
        assert!(text.contains("pairs\t1\tpairs that differ\t0\tdifferences\t0\n"));
    }
}

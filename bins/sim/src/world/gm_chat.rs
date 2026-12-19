// SPDX-License-Identifier: AGPL-3.0-or-later
//! GM chat commands. The retail client has no menu or console command that sends its GM calls
//! (docs/re/2026-09-18-admin-studio-s10-gm-study.md), so a game master types them in chat: a
//! line that starts with [`GM_COMMAND_PREFIX`], on any channel. The sim takes the line before
//! the social service does, runs it as the admin command of the same name and answers the
//! sender alone with system lines. Each command of a game master gets a world audit row. A line
//! of a player without the game master rank is chat; when it reads as a command, it is counted
//! for the player's flag score ([`super::anti_cheat`]).
//!
//! A command acts on its sender, or on the player of this sim named by one more word at its
//! end. Levels and ranks are as the client shows them (1 is the first); coins are as the admin
//! site takes them.

use bevy_ecs::entity::Entity;
use nw_bus::{
    AdminAction, AdminReply, ConnectionRef, Point, RunningEvent, SocialDelivery, SocialFacetKind,
    SocialHeader,
};
use nw_messages::CLAIM_KEYS;
use nw_messages::social::{ChatCall, ChatChannel, ChatMessage, ChatPush, SocialCall, SocialPush};
use nw_protocol::gm_text::{
    COMPANY_IN_COMPANY, COMPANY_NAME_TAKEN, DONE, FACTION_UNCHANGED, SHEET_ATTRIBUTES, SHEET_LINE,
    SHEET_POINTS, SHEET_STORAGE, company_made,
};
use uuid::Uuid;

use super::anti_cheat::{ACCEPTED, NOT_READ, Suspect};
use super::land_claims::{NO_SUCH_CLAIM, OwnerChange};
use super::{Body, Player, SimWorld};

/// The first character of a GM chat command.
pub const GM_COMMAND_PREFIX: char = '!';
/// A game master chat command that takes this long is logged: it ran for more than one tick.
const SLOW_COMMAND: std::time::Duration = std::time::Duration::from_millis(33);
/// The word of [`Change::MasteryRank`] for every weapon mastery.
const EVERY_MASTERY: &str = "all";
/// The words of [`Change::God`].
const ON: &str = "on";
const OFF: &str = "off";
/// The words of the event commands.
const START: &str = "start";
const STOP: &str = "stop";
/// The word of `!owner` that takes a claim from its owner.
const CLEAR: &str = "clear";
/// The words of `!war`.
const CANCEL: &str = "cancel";
const WIN: &str = "win";
const ATTACKER: &str = "attacker";
const DEFENDER: &str = "defender";
/// The separator of `!time`'s hour and minute.
const TIME_SEPARATOR: char = ':';
/// The hours of a day and the minutes of an hour (`!time`).
const HOURS_PER_DAY: u64 = 24;
const MINUTES_PER_HOUR: u64 = 60;
/// Milliseconds per minute (`!war`'s start).
const MS_PER_MINUTE: u64 = 60_000;
/// The answer when the named player is not on this sim.
const NOT_HERE: &str = "That player is not on this server.";
const COMPANY_NO_FACTION: &str = "Join a faction first: !faction <syndicate|marauder|covenant>.";
/// The answer to a word that is no command.
const UNKNOWN: &str = "Unknown command. Type !help for the list.";
/// The answer when no event runs.
const NO_EVENTS: &str = "No events are running.";
/// The first word of each `!queststate` line.
pub(super) const QUEST_RUNNING: &str = "running";
const QUEST_FINISHED: &str = "finished";
pub(super) const QUEST_DONE: &str = "done";
const QUEST_NOT_TAKEN: &str = "not taken";
pub(super) const QUEST_STEP: &str = "step";
/// The words of the `!state` line.
const STATE_LINE: &str = "state";
const STATE_ON: &str = "on";
const STATE_PENDING: &str = "pending";
const STATE_OFF: &str = "off";
const STATE_NONE: &str = "none";
/// The second word of the `!sheet` line of the masteries and standings with experience.
const SHEET_MASTERIES: &str = "masteries";
/// The second word of the `!sheet` line of the worn items.
const SHEET_WORN: &str = "worn";
/// The second word of the `!sheet` line of the placed camp.
const SHEET_CAMP: &str = "camp";
/// The separator of a key and its value in a `!sheet` list, and of the list's entries.
const SHEET_PAIR: char = ':';
const SHEET_ENTRIES: &str = ",";

/// One command word: its usage line and its reader of the words after it.
struct Verb {
    name: &'static str,
    usage: &'static str,
    read: fn(&[&str]) -> Option<Command>,
}

/// Every command, in the order of `!help`.
const VERBS: [Verb; 38] = [
    Verb {
        name: "help",
        usage: "!help",
        read: |words| words.is_empty().then_some(Command::Help),
    },
    Verb {
        name: "where",
        usage: "!where [player]",
        read: |words| target(words, 0).map(|(_, target)| Command::Where { target }),
    },
    Verb {
        name: "level",
        usage: "!level <level> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            let level = number::<u32>(words[0])?.checked_sub(1)?;
            Some(Command::Change {
                target,
                change: Change::Level(level),
            })
        },
    },
    Verb {
        name: "xp",
        usage: "!xp <amount> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::Change {
                target,
                change: Change::Experience(number(words[0])?),
            })
        },
    },
    Verb {
        name: "coins",
        usage: "!coins <amount> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::Change {
                target,
                change: Change::Coins(number(words[0])?),
            })
        },
    },
    Verb {
        name: "azoth",
        usage: "!azoth <amount> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::Change {
                target,
                change: Change::Azoth(number(words[0])?),
            })
        },
    },
    Verb {
        name: "marks",
        usage: "!marks <amount> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::Change {
                target,
                change: Change::Marks(number(words[0])?),
            })
        },
    },
    Verb {
        name: "mastery",
        usage: "!mastery <progression id|0x wire id|all> <rank> [player]",
        read: |words| {
            let (words, target) = target(words, 2)?;
            let mastery =
                (!words[0].eq_ignore_ascii_case(EVERY_MASTERY)).then(|| words[0].to_owned());
            let rank = number::<u16>(words[1])?.checked_sub(1)?;
            Some(Command::Change {
                target,
                change: Change::MasteryRank { mastery, rank },
            })
        },
    },
    Verb {
        name: "masteryxp",
        usage: "!masteryxp <mastery id|0x wire id> <amount> [player]",
        read: |words| {
            let (words, target) = target(words, 2)?;
            Some(Command::Change {
                target,
                change: Change::MasteryExperience {
                    mastery: words[0].to_owned(),
                    amount: number(words[1])?,
                },
            })
        },
    },
    Verb {
        name: "heal",
        usage: "!heal [player]",
        read: |words| {
            target(words, 0).map(|(_, target)| Command::Change {
                target,
                change: Change::Heal,
            })
        },
    },
    Verb {
        name: "kill",
        usage: "!kill [player]",
        read: |words| {
            target(words, 0).map(|(_, target)| Command::Change {
                target,
                change: Change::Kill,
            })
        },
    },
    Verb {
        name: "god",
        usage: "!god <on|off> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            let on = match words[0].to_ascii_lowercase().as_str() {
                ON => true,
                OFF => false,
                _ => return None,
            };
            Some(Command::Change {
                target,
                change: Change::God(on),
            })
        },
    },
    Verb {
        name: "kick",
        usage: "!kick <player>",
        read: |words| match words {
            [name] => Some(Command::Kick {
                name: (*name).to_owned(),
            }),
            _ => None,
        },
    },
    Verb {
        name: "give",
        usage: "!give <item id> <quantity> [player]",
        read: |words| {
            let (words, target) = target(words, 2)?;
            Some(Command::Change {
                target,
                change: Change::Give {
                    item: words[0].to_owned(),
                    quantity: number(words[1])?,
                },
            })
        },
    },
    Verb {
        name: "gearup",
        usage: "!gearup [player]",
        read: |words| {
            target(words, 0).map(|(_, target)| Command::Change {
                target,
                change: Change::GearUp,
            })
        },
    },
    Verb {
        name: "wear",
        usage: "!wear <item id | #item index> <slot id> <gear score> [player]",
        read: |words| {
            let (words, target) = target(words, 3)?;
            Some(Command::Change {
                target,
                change: Change::Wear {
                    item: words[0].to_owned(),
                    slot: number(words[1])?,
                    gear_score: number(words[2])?,
                },
            })
        },
    },
    Verb {
        name: "takeoff",
        usage: "!takeoff <slot id> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::Change {
                target,
                change: Change::TakeOff {
                    slot: number(words[0])?,
                },
            })
        },
    },
    Verb {
        name: "take",
        usage: "!take <item id | #item index> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::Change {
                target,
                change: Change::Take {
                    item: words[0].to_owned(),
                },
            })
        },
    },
    Verb {
        name: "quest",
        usage: "!quest <objective id> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::Change {
                target,
                change: Change::Quest {
                    objective: words[0].to_owned(),
                },
            })
        },
    },
    Verb {
        name: "questreset",
        usage: "!questreset <objective id> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::Change {
                target,
                change: Change::ResetQuest {
                    objective: words[0].to_owned(),
                },
            })
        },
    },
    Verb {
        name: "queststate",
        usage: "!queststate <objective id> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::QuestState {
                target,
                objective: words[0].to_owned(),
            })
        },
    },
    Verb {
        name: "questplan",
        usage: "!questplan <objective id> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            Some(Command::QuestPlan {
                target,
                objective: words[0].to_owned(),
            })
        },
    },
    Verb {
        name: "state",
        usage: "!state [player]",
        read: |words| target(words, 0).map(|(_, target)| Command::State { target }),
    },
    Verb {
        name: "sheet",
        usage: "!sheet [player]",
        read: |words| target(words, 0).map(|(_, target)| Command::Sheet { target }),
    },
    Verb {
        name: "tp",
        usage: "!tp <x> <y> <z> [player] | !tp <player>",
        read: |words| match words {
            [name] => Some(Command::TeleportToPlayer {
                name: (*name).to_owned(),
            }),
            _ => {
                let (words, target) = target(words, 3)?;
                Some(Command::Teleport {
                    target,
                    to: Point {
                        x: number(words[0])?,
                        y: number(words[1])?,
                        z: number(words[2])?,
                    },
                })
            }
        },
    },
    Verb {
        name: "spawn",
        usage: "!spawn <vitals id> <level> <count>",
        read: |words| match words {
            [vitals, level, count] => Some(Command::Spawn {
                vitals: (*vitals).to_owned(),
                level: number(level)?,
                count: number(count)?,
            }),
            _ => None,
        },
    },
    Verb {
        name: "despawn",
        usage: "!despawn",
        read: |words| words.is_empty().then_some(Command::Despawn),
    },
    Verb {
        name: "event",
        usage: "!event <start|stop> <event id>",
        read: |words| match words {
            [action, event] if action.eq_ignore_ascii_case(START) => Some(Command::StartEvent {
                event: (*event).to_owned(),
            }),
            [action, event] if action.eq_ignore_ascii_case(STOP) => Some(Command::StopEvent {
                event: (*event).to_owned(),
            }),
            _ => None,
        },
    },
    Verb {
        name: "echo",
        usage: "!echo <text>",
        read: |words| {
            (!words.is_empty()).then(|| Command::Echo {
                text: words.join(" "),
            })
        },
    },
    Verb {
        name: "events",
        usage: "!events",
        read: |words| words.is_empty().then_some(Command::Events),
    },
    Verb {
        name: "faction",
        usage: "!faction <syndicate|marauder|covenant> [player]",
        read: |words| {
            let (words, target) = target(words, 1)?;
            let faction = nw_content::factions::faction_named(words[0])?;
            Some(Command::Faction { target, faction })
        },
    },
    Verb {
        name: "company",
        usage: "!company <company name>",
        read: |words| {
            (!words.is_empty()).then(|| Command::Company {
                name: words.join(" "),
            })
        },
    },
    Verb {
        name: "owner",
        usage: "!owner <territory id> <company name|clear>",
        read: |words| {
            let (territory, company) = words.split_first()?;
            let territory = number::<u16>(territory)?;
            let change = match company {
                [] => return None,
                [word] if word.eq_ignore_ascii_case(CLEAR) => OwnerChange::Clear,
                name => OwnerChange::Set(name.join(" ")),
            };
            Some(Command::Owner { territory, change })
        },
    },
    Verb {
        name: "war",
        usage: "!war <territory id> <minutes to start> <company name> | <territory id> win <attacker|defender> | <territory id> cancel",
        read: |words| {
            let (territory, rest) = words.split_first()?;
            let territory = number::<u16>(territory)?;
            let change = match rest {
                [word] if word.eq_ignore_ascii_case(CANCEL) => WarCommand::Cancel,
                [word, side] if word.eq_ignore_ascii_case(WIN) => WarCommand::Win {
                    attacker: if side.eq_ignore_ascii_case(ATTACKER) {
                        true
                    } else if side.eq_ignore_ascii_case(DEFENDER) {
                        false
                    } else {
                        return None;
                    },
                },
                [minutes, name @ ..] if !name.is_empty() => WarCommand::Declare {
                    minutes: number::<u64>(minutes)?,
                    attacker: name.join(" "),
                },
                _ => return None,
            };
            Some(Command::War { territory, change })
        },
    },
    Verb {
        name: "invasion",
        usage: super::invasions::INVASION_USAGE,
        read: |words| {
            let (territory, rest) = words.split_first()?;
            let territory = number::<u16>(territory)?;
            let change = super::invasions::InvasionCommand::read(rest)?;
            Some(Command::Invasion { territory, change })
        },
    },
    Verb {
        name: "time",
        usage: "!time [<hour>:<minute>]",
        read: |words| match words {
            [] => Some(Command::Time { set: None }),
            [clock] => {
                let (hour, minute) = clock.split_once(TIME_SEPARATOR)?;
                let (hour, minute) = (number::<u64>(hour)?, number::<u64>(minute)?);
                (hour < HOURS_PER_DAY && minute < MINUTES_PER_HOUR).then_some(Command::Time {
                    set: Some((hour, minute)),
                })
            }
            _ => None,
        },
    },
    Verb {
        name: "stats",
        usage: super::live_stats::USAGE,
        read: |words| super::live_stats::read(words).map(Command::Stats),
    },
    Verb {
        name: "schedule",
        usage: "!schedule <schedule id> <hours>",
        read: |words| match words {
            [schedule, hours] => Some(Command::Schedule {
                schedule: (*schedule).to_owned(),
                hours: number::<u64>(hours)?,
            }),
            _ => None,
        },
    },
];

/// What `!war` asks for ([`super::wars`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum WarCommand {
    /// The company named `attacker` declares a war on the territory's owner, starting in
    /// `minutes`.
    Declare { minutes: u64, attacker: String },
    /// The war gets its result: the attacker won, or the defender.
    Win { attacker: bool },
    /// The war is taken back.
    Cancel,
}

/// Who a command acts on.
#[derive(Debug, Clone, PartialEq)]
enum Target {
    Sender,
    Named(String),
}

/// One read GM chat command.
#[derive(Debug, Clone, PartialEq)]
enum Command {
    Help,
    Where {
        target: Target,
    },
    Change {
        target: Target,
        change: Change,
    },
    Teleport {
        target: Target,
        to: Point,
    },
    TeleportToPlayer {
        name: String,
    },
    Kick {
        name: String,
    },
    Spawn {
        vitals: String,
        level: u32,
        count: u32,
    },
    Despawn,
    /// Answers with `text` and changes nothing: a mark a bot that reads the chat panel finds.
    Echo {
        text: String,
    },
    StartEvent {
        event: String,
    },
    StopEvent {
        event: String,
    },
    Events,
    QuestState {
        target: Target,
        objective: String,
    },
    QuestPlan {
        target: Target,
        objective: String,
    },
    State {
        target: Target,
    },
    /// The saved holdings of a player besides the `!state` line ([`SimWorld::sheet_lines`]).
    Sheet {
        target: Target,
    },
    /// A player's faction ([`SimWorld::set_faction`]).
    Faction {
        target: Target,
        faction: u8,
    },
    /// A company governed by the game master ([`nw_bus::SocialInput::GmCreateCompany`]):
    /// answered once the social service took it ([`SimWorld::company_answered`]).
    Company {
        name: String,
    },
    /// The owner of the claim of a territory ([`super::land_claims`]): answered once the world
    /// database took the change.
    Owner {
        territory: u16,
        change: OwnerChange,
    },
    /// A war of a territory ([`super::wars`]): answered once the world database took it.
    War {
        territory: u16,
        change: WarCommand,
    },
    /// An invasion change ([`super::invasions`]).
    Invasion {
        territory: u16,
        change: super::invasions::InvasionCommand,
    },
    /// The world's time of day ([`super::day_night`]); a set `(hour, minute)` is answered once
    /// the world database took it, and every sim follows it.
    Time {
        set: Option<(u64, u64)>,
    },
    /// A game data schedule is open on this sim for so many hours from now; 0 takes the game
    /// master's opening back ([`super::schedule_gate`]).
    Schedule {
        schedule: String,
        hours: u64,
    },
    Stats(super::live_stats::StatsCommand),
}

/// A command that changes one player: an admin action of that player.
#[derive(Debug, Clone, PartialEq)]
enum Change {
    /// Zero-based.
    Level(u32),
    Experience(u32),
    Coins(u64),
    Azoth(u32),
    /// Marks of Fortune added to the account's wallet (a negative amount takes them).
    Marks(i64),
    /// `None` is every weapon mastery; the rank is zero-based.
    MasteryRank {
        mastery: Option<String>,
        rank: u16,
    },
    MasteryExperience {
        mastery: String,
        amount: u32,
    },
    Heal,
    Kill,
    God(bool),
    Give {
        item: String,
        quantity: u32,
    },
    Take {
        item: String,
    },
    GearUp,
    /// An item id, or `#` and a client item index, worn in a paperdoll slot.
    Wear {
        item: String,
        slot: u32,
        gear_score: u32,
    },
    TakeOff {
        slot: u32,
    },
    Quest {
        objective: String,
    },
    ResetQuest {
        objective: String,
    },
}

impl Change {
    fn action(self, entity: u64) -> AdminAction {
        match self {
            Self::Level(level) => AdminAction::SetLevel { entity, level },
            Self::Experience(amount) => AdminAction::GiveExperience { entity, amount },
            Self::Coins(coins) => AdminAction::SetCoins { entity, coins },
            Self::Azoth(azoth) => AdminAction::SetAzoth { entity, azoth },
            Self::Marks(amount) => AdminAction::GiveMarks { entity, amount },
            Self::MasteryRank { mastery, rank } => AdminAction::SetMasteryRank {
                entity,
                mastery,
                rank,
            },
            Self::MasteryExperience { mastery, amount } => AdminAction::GiveMasteryExperience {
                entity,
                mastery,
                amount,
            },
            Self::Heal => AdminAction::Heal { entity },
            Self::Kill => AdminAction::Kill { entity },
            Self::God(on) => AdminAction::GodMode { entity, on },
            Self::Give { item, quantity } => AdminAction::GiveItem {
                entity,
                item,
                quantity,
            },
            Self::Take { item } => AdminAction::TakeItem { entity, item },
            Self::GearUp => AdminAction::GearUp { entity },
            Self::Wear {
                item,
                slot,
                gear_score,
            } => AdminAction::WearItem {
                entity,
                item,
                slot,
                gear_score,
            },
            Self::TakeOff { slot } => AdminAction::TakeOff { entity, slot },
            Self::Quest { objective } => AdminAction::StartQuest { entity, objective },
            Self::ResetQuest { objective } => AdminAction::ResetQuest { entity, objective },
        }
    }
}

/// The words before the target and the target: `count` words for the sender, one more for a
/// named player; `None` for any other count.
fn target<'a>(words: &'a [&'a str], count: usize) -> Option<(&'a [&'a str], Target)> {
    match words.len() {
        len if len == count => Some((words, Target::Sender)),
        len if len == count + 1 => Some((&words[..count], Target::Named(words[count].to_owned()))),
        _ => None,
    }
}

fn number<T: std::str::FromStr>(word: &str) -> Option<T> {
    word.parse().ok()
}

/// The command of chat line `line`: `None` when the line is no GM command; the usage or
/// [`UNKNOWN`] when it does not read.
fn read(line: &str) -> Option<Result<Command, String>> {
    let rest = line.trim().strip_prefix(GM_COMMAND_PREFIX)?;
    let mut words = rest.split_whitespace();
    let name = words.next().unwrap_or_default();
    let words: Vec<&str> = words.collect();
    let Some(verb) = VERBS
        .iter()
        .find(|verb| verb.name.eq_ignore_ascii_case(name))
    else {
        return Some(Err(UNKNOWN.to_owned()));
    };
    Some((verb.read)(&words).ok_or_else(|| format!("Usage: {}", verb.usage)))
}

/// The command word of the GM chat command `line` and the words after it.
fn command_words(line: &str) -> (&str, &str) {
    let rest = line
        .trim()
        .strip_prefix(GM_COMMAND_PREFIX)
        .unwrap_or_default()
        .trim_start();
    rest.split_once(char::is_whitespace)
        .map_or((rest, ""), |(word, words)| (word, words.trim()))
}

/// What the server loop does after [`SimWorld::gm_chat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GmChat {
    /// The sim carried the command out and queued its answer.
    Answered,
    /// Kick the player with this entity number, then answer with
    /// [`SimWorld::answer_gm_chat`].
    Kick(u64),
}

/// What a command gives.
enum Outcome {
    Lines(Vec<String>),
    Kick(u64),
}

impl SimWorld {
    /// The `!state` line of player `number`: its level (as the client shows it), experience,
    /// coins, faction, PvP flag, bound inn, mount phase and quest counts.
    fn state_line(&mut self, number: u64) -> String {
        let running = self.quests_of_player(number).len();
        let Some(player) = self
            .player_by_number(number)
            .and_then(|entity| self.world.get::<Player>(entity))
        else {
            return NOT_HERE.to_owned();
        };
        let pvp = match (player.pvp_flagged, player.pvp_wait.is_pending()) {
            (true, _) => STATE_ON,
            (false, true) => STATE_PENDING,
            (false, false) => STATE_OFF,
        };
        format!(
            "{STATE_LINE} level {} xp {} coins {} faction {} pvp {pvp} inn {} mount {} quests {running} done {}",
            self.content
                .progression
                .level_of(player.experience)
                .saturating_add(1),
            player.experience,
            player.coins,
            player.faction.faction,
            player
                .travel
                .bound_inn()
                .map_or_else(|| STATE_NONE.to_owned(), |inn| format!("{inn:016x}")),
            player.mount.phase_word(),
            player.done_quests.len()
        )
    }

    /// The `!sheet` lines of player `number`: what a save keeps besides the `!state` line, each
    /// list sorted by its key, so two reads of the same holdings give the same lines: the spent
    /// attribute points (attribute id), the assigned weapon points (point id), the masteries and
    /// standings with experience (progression id), the worn items (paperdoll slot), the placed
    /// camp (place and tier) and the stored items (item id, total over every storage).
    fn sheet_lines(&mut self, number: u64) -> Vec<String> {
        let Some(player) = self
            .player_by_number(number)
            .and_then(|entity| self.world.get::<Player>(entity))
        else {
            return vec![NOT_HERE.to_owned()];
        };
        let mut attributes = player.attributes.carried();
        attributes.sort_unstable();
        let mut points = player.masteries.carried_points();
        points.sort();
        let masteries = player
            .masteries
            .carried()
            .into_iter()
            .filter(|(_, experience)| *experience > 0);
        let mut worn = player
            .gear
            .as_ref()
            .map(super::gear::Gear::worn_items)
            .unwrap_or_default();
        worn.sort();
        let storage = player
            .gear
            .as_ref()
            .map(super::gear::Gear::stored_totals)
            .unwrap_or_default();
        let camp = player.travel.carried().placed_camp.map_or_else(
            || STATE_NONE.to_owned(),
            |camp| {
                let nw_bus::Point { x, y, z } = camp.position.point();
                format!("{x:.1} {y:.1} {z:.1} tier {}", camp.tier)
            },
        );
        let line = |part: &str, list: Vec<String>| {
            let list = if list.is_empty() {
                STATE_NONE.to_owned()
            } else {
                list.join(SHEET_ENTRIES)
            };
            format!("{SHEET_LINE} {part} {list}")
        };
        let pairs = |list: Vec<(String, String)>| {
            list.into_iter()
                .map(|(key, value)| format!("{key}{SHEET_PAIR}{value}"))
                .collect::<Vec<_>>()
        };
        vec![
            line(
                SHEET_ATTRIBUTES,
                pairs(
                    attributes
                        .into_iter()
                        .map(|(id, spent)| (id.to_string(), spent.to_string()))
                        .collect(),
                ),
            ),
            line(
                SHEET_POINTS,
                pairs(
                    points
                        .into_iter()
                        .map(|(id, level)| (id, level.to_string()))
                        .collect(),
                ),
            ),
            line(
                SHEET_MASTERIES,
                pairs(
                    masteries
                        .map(|(id, experience)| (id, experience.to_string()))
                        .collect(),
                ),
            ),
            line(
                SHEET_WORN,
                pairs(
                    worn.into_iter()
                        .map(|(slot, item)| (slot.to_string(), item))
                        .collect(),
                ),
            ),
            format!("{SHEET_LINE} {SHEET_CAMP} {camp}"),
            line(
                SHEET_STORAGE,
                pairs(
                    storage
                        .into_iter()
                        .map(|(item, count)| (item, count.to_string()))
                        .collect(),
                ),
            ),
        ]
    }

    /// Why no NPC would offer quest `objective` to player `number`: its requirement or its
    /// faction; `None` when one would.
    fn offer_refusal(&mut self, number: u64, objective: &str) -> Option<String> {
        let def = self.content.quests.quest(objective)?;
        let entity = self.player_by_number(number)?;
        let player = self.world.get::<Player>(entity)?;
        let rules = &self.achievement_rules;
        if let Some(requirement) = def.requirement.as_deref()
            && !crate::player_content::requirement_met(requirement, |id| {
                player.flow.has_achievement(rules, id)
            })
        {
            let missing: Vec<String> = super::quest_walk::expression_names(requirement)
                .into_iter()
                .filter(|(name, negated)| !negated && !player.flow.has_achievement(rules, name))
                .map(|(name, _)| name)
                .collect();
            let sources: Vec<String> = missing
                .iter()
                .filter_map(|name| {
                    self.walk_achievement_source(&self.content.quest_guide, name)
                        .map(|source| format!("{name} from {source}"))
                })
                .collect();
            return Some(if sources.is_empty() {
                format!("its requirement {requirement} is not met")
            } else {
                format!(
                    "its requirement {requirement} is not met ({})",
                    sources.join(", ")
                )
            });
        }
        let faction = player.faction.faction;
        (!nw_content::factions::faction_requirement_met(def.required_faction.as_deref(), faction))
            .then(|| {
                format!(
                    "its faction requirement {} is not met",
                    def.required_faction.as_deref().unwrap_or_default()
                )
            })
    }

    /// The `!queststate` answer of player `number` for quest `objective`: whether it runs (and
    /// each step it waits on, with its progress and what it waits for), waits for its turn-in,
    /// is done, or was not taken.
    fn quest_state_lines(&mut self, number: u64, objective: &str) -> Vec<String> {
        if let Some(mode) = super::run_plan::run_mode(objective) {
            return self.run_state_lines(number, objective, mode);
        }
        if let Some(name) = super::boss_plan::boss_encounter(objective) {
            return self.boss_state_lines(number, objective, name);
        }
        if let Some(skill) = super::trade_plan::trade_skill(objective) {
            return self.trade_state_lines(number, objective, skill);
        }
        if let Some(quest) = self
            .quests_of_player(number)
            .iter()
            .find(|quest| quest.def.id.eq_ignore_ascii_case(objective))
        {
            let mut lines = vec![if quest.run.finished() {
                format!(
                    "{QUEST_FINISHED} {}: waits for its turn-in{}",
                    quest.def.id,
                    quest
                        .def
                        .turn_in
                        .as_deref()
                        .map(|npc| format!(" at {npc}"))
                        .unwrap_or_default()
                )
            } else {
                format!("{QUEST_RUNNING} {}", quest.def.id)
            }];
            lines.extend(
                quest
                    .run
                    .waiting_steps()
                    .into_iter()
                    .map(|(task, kind, progress)| {
                        format!("{QUEST_STEP} {task} {progress} {kind:?}")
                    }),
            );
            return lines;
        }
        let done = self
            .player_by_number(number)
            .and_then(|entity| self.world.get::<Player>(entity))
            .is_some_and(|player| {
                player
                    .done_quests
                    .iter()
                    .any(|done| done.eq_ignore_ascii_case(objective))
            });
        if done {
            return vec![format!("{QUEST_DONE} {objective}")];
        }
        vec![format!(
            "{QUEST_NOT_TAKEN} {objective}{}",
            self.offer_refusal(number, objective)
                .map(|why| format!(": {why}"))
                .unwrap_or_default()
        )]
    }
}

impl SimWorld {
    /// Takes the client call `type_index` with `body` of `connection` when it is a chat line of
    /// a game master that starts with [`GM_COMMAND_PREFIX`]: runs it at `now_ms` and queues the
    /// answer. A chat line of a muted player is answered with the time its mute runs and goes
    /// to nobody. `None` for every other call: it goes to the social service.
    pub fn gm_chat(
        &mut self,
        connection: &ConnectionRef,
        type_index: u64,
        body: &[u8],
        now_ms: u64,
    ) -> Option<GmChat> {
        let Some(Ok((_, SocialCall::Chat(ChatCall::Send { body: line, .. })))) =
            SocialCall::decode(type_index, body)
        else {
            return None;
        };
        let sender = *self.by_connection.get(connection)?;
        let player = self.world.get::<Player>(sender)?;
        // The live check of the GM commands: a line that looks like one, and who sent it.
        if line.trim_start().starts_with(GM_COMMAND_PREFIX) {
            tracing::debug!(
                entity = player.number,
                game_master = player.game_master,
                %line,
                "chat line with the GM command prefix"
            );
        }
        let (number, game_master) = (player.number, player.game_master);
        if !game_master {
            // The line stays chat; a command that reads is flagged.
            if let Some(Ok(_)) = read(&line) {
                self.note_suspect(
                    sender,
                    Suspect::GmChat,
                    || serde_json::json!({ "line": line }),
                    now_ms,
                );
            }
            // The line of a player whom staff muted goes to nobody ([`super::staff`]).
            if self.muted_chat(sender, connection) {
                return Some(GmChat::Answered);
            }
            return None;
        }
        let command = read(&line)?;
        tracing::info!(entity = number, %line, "GM chat command");
        let (word, words) = command_words(&line);
        let result = if command.is_ok() { ACCEPTED } else { NOT_READ };
        self.record_gm_command(
            sender,
            word,
            words,
            serde_json::json!({ "line": line }),
            result,
        );
        let started = std::time::Instant::now();
        let outcome = match command {
            Ok(command) => self.run_gm_chat(sender, number, command, now_ms),
            Err(usage) => Outcome::Lines(vec![usage]),
        };
        // A command runs in the tick: a slow one holds every player (game VM 2026-11-27 22:38Z:
        // one `!questplan` held the tick for 2 s).
        let took = started.elapsed();
        if took >= SLOW_COMMAND {
            tracing::warn!(entity = number, %line, ms = took.as_millis(), "slow GM chat command");
        }
        match outcome {
            Outcome::Lines(lines) => {
                // A command answered later (`!owner`) has no lines yet.
                if !lines.is_empty() {
                    self.answer_gm_chat(connection, lines);
                }
                Some(GmChat::Answered)
            }
            Outcome::Kick(entity) => Some(GmChat::Kick(entity)),
        }
    }

    /// The social service's answers to the game masters' companies (`!company`): one line to
    /// each asker that is here.
    pub(super) fn company_answered(&mut self, answers: &[nw_bus::CompanyAnswer]) {
        for answer in answers {
            let Some(connection) = self
                .player_of_character(answer.character)
                .and_then(|entity| self.world.get::<Player>(entity))
                .map(|player| player.connection.clone())
            else {
                continue;
            };
            let line = match answer.result {
                nw_bus::CompanyCreated::Made => company_made(&answer.name),
                nw_bus::CompanyCreated::InCompany => COMPANY_IN_COMPANY.to_owned(),
                nw_bus::CompanyCreated::NameTaken => COMPANY_NAME_TAKEN.to_owned(),
                nw_bus::CompanyCreated::NoFaction => COMPANY_NO_FACTION.to_owned(),
            };
            self.answer_gm_chat(&connection, vec![line]);
        }
    }

    /// Queues `lines` for the client of `connection` as system chat lines.
    pub fn answer_gm_chat(&mut self, connection: &ConnectionRef, lines: Vec<String>) {
        let Some(character) = self.character_of(connection) else {
            return;
        };
        tracing::info!(?lines, "GM chat answer");
        self.queue_system_lines(vec![character], lines);
    }

    /// Queues `lines` for every player of this sim as system chat lines.
    pub fn tell_every_player(&mut self, lines: Vec<String>) {
        let characters: Vec<Uuid> = self
            .by_connection
            .values()
            .filter_map(|entity| self.world.get::<Player>(*entity))
            .map(|player| player.character)
            .collect();
        if !characters.is_empty() {
            self.queue_system_lines(characters, lines);
        }
    }

    /// Queues `lines` for the players of `recipients` as system chat lines.
    fn queue_system_lines(&mut self, recipients: Vec<Uuid>, lines: Vec<String>) {
        let push = SocialPush::Chat(ChatPush::Batch(
            lines
                .into_iter()
                .map(|line| ChatMessage::system(ChatChannel::System, line))
                .collect(),
        ));
        let args = match push.encode_args() {
            Ok(args) => args,
            Err(error) => {
                tracing::warn!(%error, "system chat lines not sent");
                return;
            }
        };
        let delivery = SocialDelivery {
            recipients,
            header: SocialHeader::Facet(SocialFacetKind::Chat),
            type_index: push.type_index(),
            args,
        };
        let outgoing = self.social_outgoing(&[delivery]);
        self.combat_messages.extend(outgoing);
    }

    fn run_gm_chat(
        &mut self,
        sender: Entity,
        number: u64,
        command: Command,
        now_ms: u64,
    ) -> Outcome {
        let here = |world: &Self| world.point_of(sender);
        let lines = match command {
            Command::Help => VERBS.iter().map(|verb| verb.usage.to_owned()).collect(),
            Command::Where { target } => match self.gm_target(&target, number) {
                Some(entity) => match self
                    .player_by_number(entity)
                    .and_then(|entity| self.point_of(entity))
                {
                    Some(at) => vec![format!("{:.1} {:.1} {:.1}", at.x, at.y, at.z)],
                    None => vec![NOT_HERE.to_owned()],
                },
                None => vec![NOT_HERE.to_owned()],
            },
            Command::Change { target, change } => match self.gm_target(&target, number) {
                Some(entity) => self.answer_of(&change.action(entity), now_ms),
                None => vec![NOT_HERE.to_owned()],
            },
            Command::Teleport { target, to } => match self.gm_target(&target, number) {
                Some(entity) => self.answer_of(&AdminAction::TeleportPlayer { entity, to }, now_ms),
                None => vec![NOT_HERE.to_owned()],
            },
            Command::TeleportToPlayer { name } => match self
                .player_named(&name)
                .and_then(|other| self.point_of(other))
            {
                Some(to) => {
                    self.answer_of(&AdminAction::TeleportPlayer { entity: number, to }, now_ms)
                }
                None => vec![NOT_HERE.to_owned()],
            },
            Command::Kick { name } => {
                return match self.gm_target(&Target::Named(name), number) {
                    Some(entity) => Outcome::Kick(entity),
                    None => Outcome::Lines(vec![NOT_HERE.to_owned()]),
                };
            }
            Command::Spawn {
                vitals,
                level,
                count,
            } => match here(self) {
                Some(at) => self.answer_of(
                    &AdminAction::SpawnMobs {
                        vitals,
                        level,
                        at,
                        count,
                    },
                    now_ms,
                ),
                None => vec![NOT_HERE.to_owned()],
            },
            Command::Despawn => self.answer_of(
                &AdminAction::DespawnMobs {
                    entities: Vec::new(),
                },
                now_ms,
            ),
            Command::StartEvent { event } => match here(self) {
                Some(at) => self.answer_of(&AdminAction::StartEvent { event, at }, now_ms),
                None => vec![NOT_HERE.to_owned()],
            },
            Command::StopEvent { event } => {
                self.answer_of(&AdminAction::StopEvent { event }, now_ms)
            }
            Command::Echo { text } => vec![text],
            Command::Events => self.answer_of(&AdminAction::ListEvents, now_ms),
            Command::QuestState { target, objective } => match self.gm_target(&target, number) {
                Some(entity) => self.quest_state_lines(entity, &objective),
                None => vec![NOT_HERE.to_owned()],
            },
            Command::State { target } => match self.gm_target(&target, number) {
                Some(entity) => vec![self.state_line(entity)],
                None => vec![NOT_HERE.to_owned()],
            },
            Command::Sheet { target } => match self.gm_target(&target, number) {
                Some(entity) => self.sheet_lines(entity),
                None => vec![NOT_HERE.to_owned()],
            },
            Command::QuestPlan { target, objective } => match self.gm_target(&target, number) {
                Some(entity) => self.quest_plan_lines(entity, &objective),
                None => vec![NOT_HERE.to_owned()],
            },
            Command::Faction { target, faction } => {
                match self
                    .gm_target(&target, number)
                    .and_then(|number| Some((number, self.player_by_number(number)?)))
                {
                    Some((number, entity)) => {
                        let faction_of = |world: &Self| {
                            world
                                .world
                                .get::<Player>(entity)
                                .map(|player| player.faction.faction)
                        };
                        let before = faction_of(self);
                        self.set_faction(entity, number, faction, now_ms);
                        if before != Some(faction) && faction_of(self) == Some(faction) {
                            vec![DONE.to_owned()]
                        } else {
                            vec![FACTION_UNCHANGED.to_owned()]
                        }
                    }
                    None => vec![NOT_HERE.to_owned()],
                }
            }
            Command::Company { name } => {
                let Some(character) = self
                    .world
                    .get::<Player>(sender)
                    .map(|player| player.character)
                else {
                    return Outcome::Lines(vec![NOT_HERE.to_owned()]);
                };
                self.social_inputs
                    .push(nw_bus::SocialInput::GmCreateCompany { character, name });
                Vec::new()
            }
            Command::Owner { territory, change } => {
                let Some(connection) = self
                    .world
                    .get::<Player>(sender)
                    .map(|player| player.connection.clone())
                else {
                    return Outcome::Lines(vec![NOT_HERE.to_owned()]);
                };
                match self.territories.ask(territory, change, connection) {
                    Ok(()) => Vec::new(),
                    Err(refusal) => vec![refusal.to_owned()],
                }
            }
            Command::Time { set: None } => vec![self.time_line()],
            Command::Schedule { schedule, hours } => {
                vec![self.open_schedule(&schedule, hours, self.unix_now_ms())]
            }
            Command::Stats(command) => self.stats_command(sender, command, now_ms),
            Command::Time {
                set: Some((hour, minute)),
            } => {
                let Some(connection) = self
                    .world
                    .get::<Player>(sender)
                    .map(|player| player.connection.clone())
                else {
                    return Outcome::Lines(vec![NOT_HERE.to_owned()]);
                };
                self.ask_time(hour, minute, connection);
                Vec::new()
            }
            Command::War { territory, change } => {
                let Some(connection) = self
                    .world
                    .get::<Player>(sender)
                    .map(|player| player.connection.clone())
                else {
                    return Outcome::Lines(vec![NOT_HERE.to_owned()]);
                };
                if !CLAIM_KEYS.contains(&territory) {
                    return Outcome::Lines(vec![NO_SUCH_CLAIM.to_owned()]);
                }
                let unix_ms = self.unix_ms();
                match change {
                    WarCommand::Declare { minutes, attacker } => {
                        let starts_ms =
                            unix_ms.saturating_add(minutes.saturating_mul(MS_PER_MINUTE));
                        self.wars
                            .declare(territory, attacker, starts_ms, connection);
                        Vec::new()
                    }
                    WarCommand::Win { attacker } => {
                        match self.wars.resolve(territory, attacker, unix_ms, connection) {
                            Ok(()) => Vec::new(),
                            Err(refusal) => vec![refusal.to_owned()],
                        }
                    }
                    WarCommand::Cancel => {
                        self.wars.cancel(territory, connection);
                        Vec::new()
                    }
                }
            }
            Command::Invasion { territory, change } => {
                let Some(connection) = self
                    .world
                    .get::<Player>(sender)
                    .map(|player| player.connection.clone())
                else {
                    return Outcome::Lines(vec![NOT_HERE.to_owned()]);
                };
                if !CLAIM_KEYS.contains(&territory) {
                    return Outcome::Lines(vec![NO_SUCH_CLAIM.to_owned()]);
                }
                self.invasion_command(territory, change, connection)
            }
        };
        Outcome::Lines(lines)
    }

    /// Carries out `action` and gives its answer lines.
    fn answer_of(&mut self, action: &AdminAction, now_ms: u64) -> Vec<String> {
        answer_lines(self.admin_action(action, now_ms))
    }

    /// The entity number of `target`; `sender` is the sender's.
    fn gm_target(&mut self, target: &Target, sender: u64) -> Option<u64> {
        match target {
            Target::Sender => Some(sender),
            Target::Named(name) => {
                let entity = self.player_named(name)?;
                self.world.get::<Player>(entity).map(|player| player.number)
            }
        }
    }

    /// The player of this sim named `name` (any letter case).
    fn player_named(&mut self, name: &str) -> Option<Entity> {
        let mut query = self.world.query::<(Entity, &Player)>();
        query
            .iter(&self.world)
            .find(|(_, player)| player.name.eq_ignore_ascii_case(name))
            .map(|(entity, _)| entity)
    }

    /// Where the body of `entity` is.
    fn point_of(&self, entity: Entity) -> Option<Point> {
        let at = self.world.get::<Body>(entity)?.motion.position();
        Some(Point {
            x: at.x,
            y: at.y,
            z: at.z,
        })
    }
}

/// The answer lines of an admin reply.
pub fn answer_lines(reply: AdminReply) -> Vec<String> {
    match reply {
        AdminReply::Done => vec![DONE.to_owned()],
        AdminReply::Spawned { entities } => vec![format!("Spawned {} mobs.", entities.len())],
        AdminReply::NotMine => vec![NOT_HERE.to_owned()],
        AdminReply::Failed { reason } => vec![reason],
        AdminReply::Events { running } if running.is_empty() => vec![NO_EVENTS.to_owned()],
        AdminReply::Events { running } => running.iter().map(event_line).collect(),
    }
}

fn event_line(event: &RunningEvent) -> String {
    format!(
        "{}: {} mobs alive, {} waves left",
        event.event, event.mobs_alive, event.waves_left
    )
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use nw_content::progression::Progression;
    use nw_messages::FacetHeader;
    use nw_messages::social::chat::SEND_CHAT_MESSAGE_TYPE_INDEX;
    use nw_reflect::Envelope;

    use super::*;
    use crate::player_content::PlayerContent;
    use crate::world::tests::{NOW, SERVER_TIME, admit_at, connection, world_with_spawns};

    const GM: u64 = 41;
    const PLAYER: u64 = 42;
    const SWORD: &str = "GreatSwordAbilityTable";
    /// The bytes of a facet header.
    const HEADER_LEN: usize = 16;

    fn world() -> SimWorld {
        let mut world = world_with_spawns(Vec::new());
        world.content = Arc::new(PlayerContent {
            progression: Progression::build([(0, 0), (1, 150)], [(0, 10), (1, 50)], [(SWORD, 2)]),
            ..PlayerContent::default()
        });
        let gm = nw_bus::Admit {
            game_master: true,
            ..admit_at(GM, 0.0, true)
        };
        world.admit(&gm, NOW, SERVER_TIME).expect("gm");
        world
            .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
            .expect("player");
        world
    }

    /// The body of a 1291 that says `line` in area chat.
    fn say(line: &str) -> Vec<u8> {
        ChatCall::Send {
            channel: ChatChannel::Area.wire(),
            body: line.to_owned(),
            recipient_name: String::new(),
            links: Vec::new(),
        }
        .encode(FacetHeader {
            target: 0,
            entity: 0,
        })
        .expect("line")
    }

    pub(in crate::world) fn chat(world: &mut SimWorld, number: u64, line: &str) -> Option<GmChat> {
        world.gm_chat(
            &connection(number),
            SEND_CHAT_MESSAGE_TYPE_INDEX,
            &say(line),
            NOW,
        )
    }

    /// The system chat lines queued for the player `number`; its other messages are left out.
    pub(in crate::world) fn answers(world: &mut SimWorld, number: u64) -> Vec<ChatMessage> {
        world
            .take_messages()
            .into_iter()
            .filter(|outgoing| outgoing.connection == connection(number))
            .flat_map(|outgoing| outgoing.envelopes)
            .flat_map(|bytes| {
                let envelope = Envelope::decode(&bytes).expect("envelope");
                let index = envelope.type_index().expect("type");
                let args = envelope.body.get(HEADER_LEN..).unwrap_or_default();
                match SocialPush::decode_args(index, args) {
                    Some(Ok(SocialPush::Chat(ChatPush::Batch(lines)))) => lines,
                    None => Vec::new(),
                    other => panic!("not a chat batch: {other:?}"),
                }
            })
            .collect()
    }

    /// The changed progress of the players `numbers`, from one periodic save.
    fn progress<const N: usize>(
        world: &mut SimWorld,
        numbers: [u64; N],
    ) -> [Option<nw_bus::PlayerProgression>; N] {
        let saves = world.positions();
        numbers.map(|number| {
            saves
                .iter()
                .find(|departure| departure.connection == connection(number))
                .and_then(|departure| departure.progression.clone())
        })
    }

    #[test]
    fn a_line_to_every_player_reaches_each_player_of_the_sim_as_a_system_line() {
        const LINE: &str = "A line for every player.";
        let mut world = world();
        for number in [GM, PLAYER] {
            world.tell_every_player(vec![LINE.to_owned()]);
            assert_eq!(
                answers(&mut world, number),
                vec![ChatMessage::system(ChatChannel::System, LINE.to_owned())]
            );
        }
    }

    #[test]
    fn commands_read_with_and_without_a_named_player() {
        assert_eq!(read("hello"), None);
        assert_eq!(
            read(" !LEVEL 2 "),
            Some(Ok(Command::Change {
                target: Target::Sender,
                change: Change::Level(1),
            }))
        );
        assert_eq!(
            read("!marks -500 Bob"),
            Some(Ok(Command::Change {
                target: Target::Named("Bob".to_owned()),
                change: Change::Marks(-500),
            }))
        );
        assert_eq!(
            read("!give IronIngotT2 5 Bob"),
            Some(Ok(Command::Change {
                target: Target::Named("Bob".to_owned()),
                change: Change::Give {
                    item: "IronIngotT2".to_owned(),
                    quantity: 5,
                },
            }))
        );
        assert_eq!(
            read("!wear #1207 24 125"),
            Some(Ok(Command::Change {
                target: Target::Sender,
                change: Change::Wear {
                    item: "#1207".to_owned(),
                    slot: 24,
                    gear_score: 125,
                },
            }))
        );
        assert_eq!(
            read("!wear 1hSwordT1 24"),
            Some(Err(
                "Usage: !wear <item id | #item index> <slot id> <gear score> [player]".to_owned()
            ))
        );
        assert_eq!(
            read("!takeoff 27 Bob"),
            Some(Ok(Command::Change {
                target: Target::Named("Bob".to_owned()),
                change: Change::TakeOff { slot: 27 },
            }))
        );
        assert_eq!(
            read("!azoth 1000 Bob"),
            Some(Ok(Command::Change {
                target: Target::Named("Bob".to_owned()),
                change: Change::Azoth(1_000),
            }))
        );
        assert_eq!(
            read("!questreset 12A_MSQ_20_CollectCrown Bob"),
            Some(Ok(Command::Change {
                target: Target::Named("Bob".to_owned()),
                change: Change::ResetQuest {
                    objective: "12A_MSQ_20_CollectCrown".to_owned(),
                },
            }))
        );
        assert_eq!(
            read("!questreset"),
            Some(Err("Usage: !questreset <objective id> [player]".to_owned()))
        );
        assert_eq!(
            read("!mastery all 20"),
            Some(Ok(Command::Change {
                target: Target::Sender,
                change: Change::MasteryRank {
                    mastery: None,
                    rank: 19,
                },
            }))
        );
        assert_eq!(
            read("!tp Bob"),
            Some(Ok(Command::TeleportToPlayer {
                name: "Bob".to_owned()
            }))
        );
        assert_eq!(
            read("!tp 1 2.5 3"),
            Some(Ok(Command::Teleport {
                target: Target::Sender,
                to: Point {
                    x: 1.0,
                    y: 2.5,
                    z: 3.0,
                },
            }))
        );
        assert_eq!(
            read("!event stop Siege"),
            Some(Ok(Command::StopEvent {
                event: "Siege".to_owned()
            }))
        );
    }

    #[test]
    fn a_bad_command_gives_its_usage_and_an_unknown_one_the_hint() {
        assert_eq!(
            read("!level 0"),
            Some(Err("Usage: !level <level> [player]".to_owned()))
        );
        assert_eq!(
            read("!god maybe"),
            Some(Err("Usage: !god <on|off> [player]".to_owned()))
        );
        assert_eq!(read("!fly"), Some(Err(UNKNOWN.to_owned())));
        assert_eq!(read("!"), Some(Err(UNKNOWN.to_owned())));
    }

    #[test]
    fn help_lists_every_command() {
        let mut world = world();
        assert_eq!(chat(&mut world, GM, "!help"), Some(GmChat::Answered));
        let lines = answers(&mut world, GM);
        assert_eq!(lines.len(), VERBS.len());
        assert!(lines.iter().all(|line| {
            line.channel == ChatChannel::System.wire() && line.sender_name.is_empty()
        }));
    }

    #[test]
    fn echo_answers_its_text_and_needs_some() {
        let mut world = world();
        assert_eq!(
            chat(&mut world, GM, "!echo  mark-0042   two"),
            Some(GmChat::Answered)
        );
        let lines = answers(&mut world, GM);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].body, "mark-0042 two");
        assert_eq!(read("!echo"), Some(Err("Usage: !echo <text>".to_owned())));
    }

    #[test]
    fn a_game_master_changes_itself_and_a_named_player() {
        let mut world = world();
        assert_eq!(chat(&mut world, GM, "!level 2"), Some(GmChat::Answered));
        assert_eq!(
            chat(&mut world, GM, &format!("!coins 9 player{PLAYER}")),
            Some(GmChat::Answered)
        );
        let lines = answers(&mut world, GM);
        let bodies: Vec<&str> = lines.iter().map(|line| line.body.as_str()).collect();
        assert_eq!(bodies, [DONE, DONE]);
        let [gm, player] = progress(&mut world, [GM, PLAYER]);
        assert_eq!(gm.expect("gm").experience, 150);
        assert_eq!(player.expect("player").coins, 9);
    }

    #[test]
    fn a_line_of_a_player_without_the_rank_is_chat() {
        let mut world = world();
        assert_eq!(chat(&mut world, PLAYER, "!level 2"), None);
        assert_eq!(progress(&mut world, [PLAYER]), [None]);
        assert!(answers(&mut world, PLAYER).is_empty());
    }

    #[test]
    fn a_line_of_a_muted_player_is_answered_and_goes_to_nobody() {
        let mut world = world();
        let entity = world.player_by_number(PLAYER).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").holds = nw_bus::StaffHolds {
            chat_muted_until_ms: Some(u64::MAX),
            jailed_until_ms: None,
        };
        assert_eq!(chat(&mut world, PLAYER, "hello"), Some(GmChat::Answered));
        assert_eq!(answers(&mut world, PLAYER).len(), 1);
        assert_eq!(chat(&mut world, GM, "hello"), None, "the others still chat");
    }

    #[test]
    fn a_game_masters_commands_get_audit_rows_and_a_players_command_a_flag() {
        use nw_db::WorldAuditKind;
        let mut world = world();
        chat(&mut world, GM, &format!("!coins 9 player{PLAYER}"));
        chat(&mut world, GM, "!level many");
        chat(&mut world, GM, "hello all");
        chat(&mut world, PLAYER, "!level 65");
        let rows = world.take_audit_rows(NOW);
        let read: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.kind,
                    row.command.as_str(),
                    row.target.as_str(),
                    row.result.as_str(),
                )
            })
            .collect();
        let named = format!("9 player{PLAYER}");
        assert_eq!(
            read,
            [
                (WorldAuditKind::GmCommand, "coins", named.as_str(), ACCEPTED),
                (WorldAuditKind::GmCommand, "level", "many", NOT_READ),
                (
                    WorldAuditKind::Suspect,
                    "gm_chat",
                    "no_game_master_rank",
                    "flagged"
                ),
            ],
            "a plain line is no row"
        );
        assert_eq!(rows[2].detail["seen"]["line"], "!level 65");
        assert_ne!(rows[0].character, rows[2].character);
        assert!(world.take_audit_rows(NOW).is_empty(), "taken once");
    }

    #[test]
    fn command_words_split_the_word_from_its_target() {
        assert_eq!(
            command_words("  !Level 2  player42 "),
            ("Level", "2  player42")
        );
        assert_eq!(command_words("!help"), ("help", ""));
    }

    #[test]
    fn a_game_masters_plain_line_is_chat() {
        let mut world = world();
        assert_eq!(chat(&mut world, GM, "hello all"), None);
    }

    #[test]
    fn a_kick_goes_to_the_server_loop_and_a_missing_player_is_not_here() {
        let mut world = world();
        assert_eq!(
            chat(&mut world, GM, &format!("!kick Player{PLAYER}")),
            Some(GmChat::Kick(PLAYER))
        );
        assert_eq!(chat(&mut world, GM, "!heal Nobody"), Some(GmChat::Answered));
        let lines = answers(&mut world, GM);
        assert_eq!(lines[0].body, NOT_HERE);
    }

    #[test]
    fn queststate_names_a_quest_not_taken_then_its_waiting_step() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        const QUEST: &str = "q_state";
        let mut world = world();
        world.content = Arc::new(PlayerContent {
            quests: QuestBook::build(
                [
                    ObjectiveRow {
                        id: QUEST.to_owned(),
                        root: "s_root".to_owned(),
                        ..ObjectiveRow::default()
                    },
                    ObjectiveRow {
                        id: "q_later".to_owned(),
                        root: "s_root".to_owned(),
                        requirement: Some("S_state_done".to_owned()),
                        ..ObjectiveRow::default()
                    },
                ],
                TaskBook::new(vec![
                    TaskRow {
                        task_id: "s_root".to_owned(),
                        kind: "ConsecutiveTaskContainer".to_owned(),
                        sub_tasks: vec!["s_emote".to_owned()],
                        ..TaskRow::default()
                    },
                    TaskRow {
                        task_id: "s_emote".to_owned(),
                        kind: "TaskPerformEmote".to_owned(),
                        ..TaskRow::default()
                    },
                ]),
            ),
            quest_guide: crate::world::QuestGuide {
                achievement_sources: std::collections::HashMap::from([(
                    "s_state_done".to_owned(),
                    "the end of quest q_state".to_owned(),
                )]),
                ..crate::world::QuestGuide::default()
            },
            ..PlayerContent::default()
        });
        chat(&mut world, GM, "!queststate q_state");
        assert_eq!(answers(&mut world, GM)[0].body, "not taken q_state");
        chat(&mut world, GM, "!queststate q_later");
        assert_eq!(
            answers(&mut world, GM)[0].body,
            "not taken q_later: its requirement S_state_done is not met (S_state_done from the end of quest q_state)"
        );
        world.start_quest(GM, QUEST, NOW).expect("start");
        chat(&mut world, GM, "!queststate Q_STATE");
        let lines: Vec<String> = answers(&mut world, GM)
            .into_iter()
            .map(|line| line.body)
            .collect();
        assert_eq!(
            lines,
            [
                "running q_state".to_owned(),
                "step s_emote 0 NotRun(\"TaskPerformEmote\")".to_owned()
            ]
        );
        chat(&mut world, GM, "!questplan q_state");
        assert_eq!(
            answers(&mut world, GM)[0].body,
            "plan s_emote stop Broken: the server does not run step kind TaskPerformEmote"
        );
        chat(&mut world, GM, "!questplan q_other");
        assert_eq!(answers(&mut world, GM)[0].body, "not running q_other");
    }

    #[test]
    fn state_names_the_level_coins_flag_inn_and_mount() {
        let mut world = world();
        chat(&mut world, GM, "!state");
        assert_eq!(
            answers(&mut world, GM)[0].body,
            "state level 1 xp 0 coins 0 faction 0 pvp off inn none mount foot quests 0 done 0"
        );
    }

    #[test]
    fn sheet_names_what_a_save_keeps_besides_the_state_line() {
        let mut world = world();
        chat(&mut world, GM, &format!("!masteryxp {SWORD} 20"));
        answers(&mut world, GM);
        chat(&mut world, GM, "!sheet");
        let lines: Vec<String> = answers(&mut world, GM)
            .into_iter()
            .map(|line| line.body)
            .collect();
        assert_eq!(
            lines,
            [
                "sheet attributes none".to_owned(),
                "sheet points none".to_owned(),
                format!("sheet masteries {SWORD}:20"),
                "sheet worn none".to_owned(),
                "sheet camp none".to_owned(),
                "sheet storage none".to_owned(),
            ]
        );
        chat(&mut world, GM, "!sheet Nobody");
        assert_eq!(answers(&mut world, GM)[0].body, NOT_HERE);
    }

    #[test]
    fn where_gives_the_senders_place() {
        let mut world = world();
        chat(&mut world, GM, "!where");
        let lines = answers(&mut world, GM);
        assert_eq!(lines[0].body, "0.0 10.0 50.0");
    }

    #[test]
    fn owner_reads_a_company_name_of_many_words_or_clear() {
        assert_eq!(
            read("!owner 6 Made Up Company"),
            Some(Ok(Command::Owner {
                territory: 6,
                change: OwnerChange::Set("Made Up Company".to_owned()),
            }))
        );
        assert_eq!(
            read("!owner 12 CLEAR"),
            Some(Ok(Command::Owner {
                territory: 12,
                change: OwnerChange::Clear,
            }))
        );
        let usage = Some(Err(
            "Usage: !owner <territory id> <company name|clear>".to_owned()
        ));
        assert_eq!(read("!owner 6"), usage);
        assert_eq!(read("!owner six Made Up Company"), usage);
    }

    #[test]
    fn time_reads_the_time_or_a_clock_time_and_waits_for_the_database_to_set_it() {
        assert_eq!(read("!time"), Some(Ok(Command::Time { set: None })));
        assert_eq!(
            read("!time 21:30"),
            Some(Ok(Command::Time {
                set: Some((21, 30))
            }))
        );
        let usage = Some(Err("Usage: !time [<hour>:<minute>]".to_owned()));
        assert_eq!(read("!time 24:00"), usage);
        assert_eq!(read("!time 9"), usage);
        let mut world = world();
        chat(&mut world, GM, "!time");
        assert_eq!(answers(&mut world, GM).len(), 1, "the time and the phase");
        chat(&mut world, GM, "!time 21:30");
        assert!(
            answers(&mut world, GM).is_empty(),
            "the answer waits for the database"
        );
        assert!(matches!(
            world.take_clock_jobs(NOW),
            Some(crate::world::day_night::ClockJob::Set { .. })
        ));
    }

    #[test]
    fn schedule_opens_a_schedule_for_hours_and_answers_its_state() {
        assert_eq!(
            read("!schedule Admiral2 3"),
            Some(Ok(Command::Schedule {
                schedule: "Admiral2".to_owned(),
                hours: 3
            }))
        );
        let usage = Some(Err("Usage: !schedule <schedule id> <hours>".to_owned()));
        assert_eq!(read("!schedule Admiral2"), usage);
        assert_eq!(read("!schedule Admiral2 many"), usage);
        let mut world = world();
        chat(&mut world, GM, "!schedule Admiral2 3");
        assert_eq!(answers(&mut world, GM).len(), 1, "its state");
        assert!(world.schedule_open("admiral2", world.unix_now_ms()));
    }

    #[test]
    fn owner_asks_the_database_for_a_claim_and_refuses_another_id() {
        let mut world = world();
        chat(&mut world, GM, "!owner 1 Made Up Company");
        let lines = answers(&mut world, GM);
        assert_eq!(lines[0].body, crate::world::land_claims::NO_SUCH_CLAIM);
        assert_eq!(
            world.take_territory_jobs(NOW).len(),
            1,
            "only the first read"
        );
        chat(&mut world, GM, "!owner 6 Made Up Company");
        assert!(
            answers(&mut world, GM).is_empty(),
            "the answer waits for the database"
        );
        assert_eq!(world.take_territory_jobs(NOW).len(), 1, "the change");
    }

    #[test]
    fn faction_sets_the_player_s_faction_once() {
        let mut world = world();
        chat(&mut world, GM, "!faction covenant");
        assert_eq!(answers(&mut world, GM)[0].body, DONE);
        let entity = world.player_by_number(GM).expect("player");
        assert_eq!(
            world
                .world
                .get::<Player>(entity)
                .map(|player| player.faction.faction),
            Some(nw_content::factions::COVENANT)
        );
        assert!(
            world.take_social_inputs().iter().any(|input| matches!(
                input,
                nw_bus::SocialInput::Updated(view) if view.faction == nw_content::factions::COVENANT
            )),
            "the social service hears the new faction at once"
        );
        chat(&mut world, GM, "!faction Covenant");
        assert_eq!(answers(&mut world, GM)[0].body, FACTION_UNCHANGED);
        chat(&mut world, GM, "!faction pirates");
        assert_eq!(
            answers(&mut world, GM)[0].body,
            "Usage: !faction <syndicate|marauder|covenant> [player]"
        );
    }

    #[test]
    fn company_asks_the_social_service_and_says_its_answer() {
        let mut world = world();
        chat(&mut world, GM, "!company Test Company");
        assert!(
            answers(&mut world, GM).is_empty(),
            "the answer waits for the social service"
        );
        let entity = world.player_by_number(GM).expect("player");
        let character = world
            .world
            .get::<Player>(entity)
            .map(|player| player.character)
            .expect("character");
        let inputs = world.take_social_inputs();
        assert!(
            matches!(
                inputs.as_slice(),
                [nw_bus::SocialInput::GmCreateCompany { character: asker, name }]
                    if *asker == character && name == "Test Company"
            ),
            "{inputs:?}"
        );
        world.company_answered(&[
            nw_bus::CompanyAnswer {
                character,
                name: "Test Company".to_owned(),
                result: nw_bus::CompanyCreated::Made,
            },
            nw_bus::CompanyAnswer {
                character,
                name: "Test Company".to_owned(),
                result: nw_bus::CompanyCreated::NoFaction,
            },
        ]);
        let lines = answers(&mut world, GM);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].body.starts_with("Company Test Company made"),
            "{}",
            lines[0].body
        );
        assert_eq!(lines[1].body, COMPANY_NO_FACTION);
    }

    #[test]
    fn no_events_is_said() {
        assert_eq!(
            answer_lines(AdminReply::Events {
                running: Vec::new()
            }),
            [NO_EVENTS]
        );
    }
}

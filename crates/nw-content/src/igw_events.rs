// SPDX-License-Identifier: AGPL-3.0-or-later
//! Allowlisted per-world calendar overrides shared by the admin, edge and sims.
//! Files are local to the service host; never overwrite the tracked remote config.

use std::{collections::BTreeMap, fs, io, path::PathBuf};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::layout::write_atomic;
use crate::schedules::Window;

/// Schedule IDs already used by the game data or the configured remote calendar.
pub const EVENTS: &[&str] = &[
    "EventWinter", "EventSummer", "TurkeyTerror", "EggcitingDefense",
    "LegacyOfCrassus", "FuryOfTheSpriggan", "Mammoth", "LotusScarab",
    "FireNaga", "Admiral", "Empress", "Mammoth2", "LotusScarab2", "FireNaga2", "Admiral2",
];
/// Remote configuration key that carries the schedule array.
pub const KEY: &str = "javelin.schedule-overrides";
const ROOT: &str = "local-data/igw-event-schedules";
const MIN_MS: u64 = 946_684_800_000; // 2000-01-01 UTC
const MAX_MS: u64 = 4_102_444_800_000; // 2100-01-01 UTC
const SECOND: u64 = 1000;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn json_error(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn root(world: &str) -> io::Result<PathBuf> {
    if world.len() != 36 || !world.bytes().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) { byte == b'-' }
        else { byte.is_ascii_hexdigit() }
    }) {
        return Err(invalid("invalid world id"));
    }
    Ok(PathBuf::from(ROOT).join(world.to_ascii_lowercase()))
}

/// A live event window or an explicit stop. An absent override uses the base game schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum EventOverride {
    /// Force this schedule closed, including if its base window is currently open.
    Disabled,
    /// Override its start/end times with an inclusive start and exclusive end in UTC.
    Window {
        /// Unix milliseconds, aligned to a whole second.
        start_ms: u64,
        /// Unix milliseconds, aligned to a whole second.
        end_ms: u64,
    },
}

impl EventOverride {
    /// The actual window; disabled has no open window.
    pub const fn window(self) -> Option<Window> {
        match self {
            Self::Disabled => None,
            Self::Window { start_ms, end_ms } => Some(Window { start_ms, end_ms }),
        }
    }

    /// Whether this override is open now.
    pub fn active(self, now_ms: u64) -> bool {
        self.window().is_some_and(|window| window.holds(now_ms))
    }

    /// Validate UTC bounds and second granularity before saving or serving the dates.
    pub fn validate(self) -> io::Result<()> {
        if let Some(window) = self.window() &&
            (!(MIN_MS..MAX_MS).contains(&window.start_ms)
            || !(MIN_MS..=MAX_MS).contains(&window.end_ms)
            || window.start_ms >= window.end_ms
            || window.start_ms % SECOND != 0 || window.end_ms % SECOND != 0)
        {
            return Err(invalid("event window must be increasing, whole-second UTC dates from 2000 to 2100"));
        }
        Ok(())
    }

    fn line(self, id: &str) -> io::Result<String> {
        self.validate()?;
        let (start, end) = match self {
            // A well-formed calendar window in the past, instead of an invalid or empty date.
            Self::Disabled => (MIN_MS, MIN_MS + 86_400_000),
            Self::Window { start_ms, end_ms } => (start_ms, end_ms),
        };
        Ok(format!("{id};{};{}", utc(start)?, utc(end)?))
    }
}

fn utc(value: u64) -> io::Result<String> {
    let timestamp = Timestamp::from_millisecond(i64::try_from(value).map_err(|_| invalid("date out of range"))?)
        .map_err(|error| invalid(error.to_string()))?;
    let text = timestamp.to_string();
    // The existing schedule parser expects a civil date/time without the UTC suffix.
    let text = text.strip_suffix('Z').ok_or_else(|| invalid("date is not UTC"))?;
    Ok(text.to_owned())
}

/// The saved, explicitly overridden event windows for a world.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Only IDs in [`EVENTS`], in their canonical case.
    pub events: BTreeMap<String, EventOverride>,
}

impl Settings {
    /// Reject unknown schedules and invalid dates, never silently change unrelated game rules.
    pub fn validate(&self) -> io::Result<()> {
        for (id, value) in &self.events {
            if !EVENTS.contains(&id.as_str()) {
                return Err(invalid(format!("unsupported event {id}")));
            }
            value.validate()?;
        }
        Ok(())
    }

    /// The override of a schedule id, case insensitive.
    pub fn get(&self, id: &str) -> Option<EventOverride> {
        self.events.iter().find(|(key, _)| key.eq_ignore_ascii_case(id))
            .map(|(_, value)| *value)
    }

    /// Return the complete schedule array including untouched base entries.
    pub fn merged_lines(&self, base: &[String]) -> io::Result<Vec<String>> {
        self.validate()?;
        let mut lines: Vec<_> = base.iter().filter(|line| {
            let id = line.split(';').next().unwrap_or("").trim();
            self.get(id).is_none()
        }).cloned().collect();
        for (id, value) in &self.events {
            lines.push(value.line(id)?);
        }
        Ok(lines)
    }

    /// A world layer with the complete effective array, preserving every unrelated setting.
    /// No override means the exact original bytes, so resetting also restores the original ETag.
    pub fn world_body(&self, base_body: &[u8], base: &[String]) -> io::Result<Vec<u8>> {
        self.validate()?;
        if self.events.is_empty() {
            return Ok(base_body.to_vec());
        }
        let mut object: Map<String, Value> = serde_json::from_slice(base_body).map_err(json_error)?;
        object.remove(KEY); // also support a base written using a flat dotted key
        let javelin = object.entry("javelin".to_owned()).or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut().ok_or_else(|| invalid("world layer javelin must be an object"))?;
        javelin.insert("schedule-overrides".into(), serde_json::to_value(self.merged_lines(base)?)
            .map_err(json_error)?);
        serde_json::to_vec_pretty(&object).map_err(json_error)
    }
}

/// Read the saved overrides. A missing file means no override, not closed events.
pub fn read(world: &str) -> io::Result<Settings> {
    let bytes = match fs::read(root(world)?.join("events.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Settings::default()),
        Err(error) => return Err(error),
    };
    let settings: Settings = serde_json::from_slice(&bytes).map_err(json_error)?;
    settings.validate()?;
    Ok(settings)
}

/// Atomically persist validated overrides.
pub fn save(world: &str, settings: &Settings) -> io::Result<()> {
    settings.validate()?;
    let bytes = serde_json::to_vec_pretty(settings).map_err(json_error)?;
    write_atomic(&root(world)?.join("events.json"), &bytes)
}

/// A heartbeat from one running consumer of the settings file, not a game client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Edge or the sim's identifier.
    pub component: String,
    /// Last check in Unix milliseconds.
    pub checked_at_ms: u64,
    /// Last valid override actually installed by the consumer.
    pub settings: Settings,
    /// The latest read/apply attempt failed; last valid settings were kept.
    pub read_error: bool,
}

/// Atomically publish one consumer's acknowledgement. Component IDs are encoded in file names.
pub fn acknowledge(world: &str, status: &Status) -> io::Result<()> {
    let filename = format!("{}.json", hex::encode(status.component.as_bytes()));
    let bytes = serde_json::to_vec(status).map_err(json_error)?;
    write_atomic(&root(world)?.join("status").join(filename), &bytes)
}

/// Read all available consumer acknowledgements, including stale consumers.
pub fn statuses(world: &str) -> io::Result<Vec<Status>> {
    let entries = match fs::read_dir(root(world)?.join("status")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut statuses = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "json")
            && let Ok(bytes) = fs::read(&path)
            && let Ok(status) = serde_json::from_slice::<Status>(&bytes)
        {
            statuses.push(status);
        }
    }
    statuses.sort_by(|a,b| a.component.cmp(&b.component));
    Ok(statuses)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overlay_preserves_other_entries_and_replaces_base_duplicates() {
        let settings = Settings { events: BTreeMap::from([
            ("EventWinter".into(), EventOverride::Window {
                start_ms: MIN_MS + 1000, end_ms: MIN_MS + 2000,
            }),
        ]) };
        let base = vec!["eventwinter;old;old".into(), "TurkeyTerror;start;end".into(),
            "EventWinter;other;other".into()];
        assert_eq!(settings.merged_lines(&base).unwrap(), vec![
            "TurkeyTerror;start;end".to_owned(),
            "EventWinter;2000-01-01T00:00:01;2000-01-01T00:00:02".to_owned(),
        ]);
        assert_eq!(settings.get("EVENTWINTER").unwrap().active(MIN_MS + 1000), true);
        assert_eq!(settings.get("EventWinter").unwrap().active(MIN_MS + 2000), false);
    }

    #[test]
    fn disabled_has_closed_dates_and_reset_restores_the_original_layer() {
        let settings = Settings { events: BTreeMap::from([("EventWinter".into(), EventOverride::Disabled)]) };
        let body = br#"{"services":{"matchmaking":{"enabled":true}},"javelin":{"other":true}}"#;
        let result: Value = serde_json::from_slice(&settings.world_body(body, &[]).unwrap()).unwrap();
        assert_eq!(result["javelin"]["schedule-overrides"], json!(["EventWinter;2000-01-01T00:00:00;2000-01-02T00:00:00"]));
        assert_eq!(result["javelin"]["other"], true);
        assert_eq!(result["services"]["matchmaking"]["enabled"], true);
        assert_eq!(Settings::default().world_body(body, &[]).unwrap(), body.to_vec());
    }

    #[test]
    fn invalid_ids_windows_and_paths_are_rejected() {
        assert!(root("../secret").is_err());
        assert!(Settings { events: BTreeMap::from([("Daily".into(), EventOverride::Disabled)]) }.validate().is_err());
        assert!(EventOverride::Window { start_ms: MIN_MS + 1, end_ms: MIN_MS + 2000 }.validate().is_err());
        assert!(EventOverride::Window { start_ms: MIN_MS + 2000, end_ms: MIN_MS + 1000 }.validate().is_err());
    }
}

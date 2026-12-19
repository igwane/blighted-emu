// SPDX-License-Identifier: AGPL-3.0-or-later
//! IGW allowlisted runtime settings. One sim process serves one world. The admin and sims
//! on that host share a world-specific file under local-data; no DB or game data is edited.

use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};
use nw_common::time::unix_ms;
use nw_content::layout::write_atomic;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use uuid::Uuid;

const POLL: Duration = Duration::from_secs(2);
const HEARTBEAT_MS: u64 = 10_000;
static LOGGING: AtomicU32 = AtomicU32::new(0);
static MINING: AtomicU32 = AtomicU32::new(0);

/// Persisted optional overrides; null means that sim's original TOML value.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LiveSettings {
    /// Logging duration override (100% is uncalibrated); `None` uses the sim's TOML value.
    pub logging_duration_percent: Option<u32>,
    /// Mining duration override (100% is uncalibrated); `None` uses the sim's TOML value.
    pub mining_duration_percent: Option<u32>,
}

/// Actual values (100 = original uncalibrated timing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Effective {
    /// Effective logging duration as a percentage of the original duration.
    pub logging_duration_percent: u32,
    /// Effective mining duration as a percentage of the original duration.
    pub mining_duration_percent: u32,
}

impl LiveSettings {
    /// Rejects overrides outside the inclusive 100 to 200 percent range.
    pub fn validate(self) -> io::Result<()> {
        for (name, value) in [
            ("logging_duration_percent", self.logging_duration_percent),
            ("mining_duration_percent", self.mining_duration_percent),
        ] {
            if value.is_some_and(|percent| !(100..=200).contains(&percent)) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput,
                    format!("{name} must be between 100 and 200")));
            }
        }
        Ok(())
    }

    /// Resolves each optional override against the original shared TOML percentage.
    pub const fn effective(self, base: u32) -> Effective {
        Effective {
            logging_duration_percent: match self.logging_duration_percent { Some(value) => value, None => base },
            mining_duration_percent: match self.mining_duration_percent { Some(value) => value, None => base },
        }
    }

    fn install(self) {
        LOGGING.store(self.logging_duration_percent.unwrap_or(0), Ordering::Relaxed);
        MINING.store(self.mining_duration_percent.unwrap_or(0), Ordering::Relaxed);
    }
}

/// Read on the tick thread; no disk I/O. Only normal logging/mining call this.
pub fn duration_percent(skill: Option<&str>, base: u32) -> u32 {
    let value = match skill {
        Some("Logging") => LOGGING.load(Ordering::Relaxed),
        Some("Mining") => MINING.load(Ordering::Relaxed),
        _ => return base,
    };
    if value == 0 { base } else { value }
}

fn root(world: Uuid) -> PathBuf {
    Path::new("local-data/igw-live-settings").join(world.to_string())
}

fn invalid_json(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// Reads and validates the world's saved overrides. A missing file means no overrides;
/// other I/O errors, invalid JSON and out-of-range values are returned to the caller.
pub fn read(world: Uuid) -> io::Result<LiveSettings> {
    let bytes = match std::fs::read(root(world).join("settings.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LiveSettings::default()),
        Err(error) => return Err(error),
    };
    let settings: LiveSettings = serde_json::from_slice(&bytes).map_err(invalid_json)?;
    settings.validate()?;
    Ok(settings)
}

/// Validates and atomically saves the world's allowlisted overrides as JSON.
pub fn save(world: Uuid, settings: LiveSettings) -> io::Result<()> {
    settings.validate()?;
    let bytes = serde_json::to_vec_pretty(&settings).map_err(invalid_json)?;
    write_atomic(&root(world).join("settings.json"), &bytes)
}

/// Acknowledgement from a live sim, with a heartbeat to distinguish stopped processes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimStatus {
    /// Identifier of the sim process that wrote this acknowledgement.
    pub sim_id: String,
    /// Unix time in milliseconds of the last acknowledgement or heartbeat.
    pub checked_at_ms: u64,
    /// Actual duration percentages applied by this sim, including TOML fallbacks.
    pub effective: Effective,
    /// The last valid override values loaded by this sim.
    pub overrides: LiveSettings,
    /// Whether the most recent settings read failed; the last valid values remain applied.
    pub read_error: bool,
}

/// Lists readable sim acknowledgements for this world, ordered by sim ID.
/// Missing directories return an empty list; unreadable or malformed status files are skipped.
/// The caller uses the heartbeat timestamp to distinguish fresh from stale acknowledgements.
pub fn statuses(world: Uuid) -> io::Result<Vec<SimStatus>> {
    let entries = match std::fs::read_dir(root(world).join("sims")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut statuses = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && let Ok(bytes) = std::fs::read(path)
            && let Ok(status) = serde_json::from_slice::<SimStatus>(&bytes)
        {
            statuses.push(status);
        }
    }
    statuses.sort_by(|a, b| a.sim_id.cmp(&b.sim_id));
    Ok(statuses)
}

/// Cancels polling if the sim loop exits.
pub struct Watcher(JoinHandle<()>);
impl Drop for Watcher {
    fn drop(&mut self) { self.0.abort(); }
}

/// Install once before admitting players, then poll outside the tick thread.
/// Missing file uses TOML; malformed/unreadable file keeps the last valid value.
pub fn watch(world: Uuid, sim_id: String, base: u32) -> Watcher {
    let (mut current, mut error) = match read(world) {
        Ok(settings) => (settings, None),
        Err(error) => (LiveSettings::default(), Some(error.to_string())),
    };
    current.install();
    if let Some(error) = &error {
        tracing::warn!(%error, "IGW live settings: using TOML at startup");
    }
    // Encode the id rather than trusting it as a file name.
    let encoded = sim_id.bytes().map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().join("");
    let status_path = root(world).join("sims").join(format!("{encoded}.json"));
    Watcher(tokio::spawn(async move {
        let mut interval = tokio::time::interval(POLL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_status_ms = 0_u64;
        let mut status_write_failed = false;
        loop {
            interval.tick().await;
            let result = tokio::task::spawn_blocking(move || read(world)).await;
            let changed;
            match result {
                Ok(Ok(new)) => {
                    changed = new != current || error.is_some();
                    if changed {
                        current = new;
                        current.install();
                        let effective = current.effective(base);
                        tracing::info!(logging = effective.logging_duration_percent, mining = effective.mining_duration_percent, "IGW live settings applied");
                    }
                    error = None;
                }
                failed => {
                    let message = match failed {
                        Ok(Err(error)) => error.to_string(),
                        Err(error) => error.to_string(),
                        Ok(Ok(_)) => unreachable!(),
                    };
                    changed = error.as_ref() != Some(&message);
                    if changed { tracing::warn!(%message, "IGW live settings: retaining last valid value"); }
                    error = Some(message);
                }
            }
            let now = unix_ms();
            if changed || now.saturating_sub(last_status_ms) >= HEARTBEAT_MS {
                let status = SimStatus {
                    sim_id: sim_id.clone(), checked_at_ms: now,
                    effective: current.effective(base),
                    overrides: current, read_error: error.is_some(),
                };
                let path = status_path.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let bytes = serde_json::to_vec(&status).map_err(invalid_json)?;
                    write_atomic(&path, &bytes)
                }).await;
                if matches!(result, Ok(Ok(()))) {
                    last_status_ms = now;
                    status_write_failed = false;
                } else if !status_write_failed {
                    tracing::warn!("IGW live settings: cannot write sim acknowledgement");
                    status_write_failed = true;
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_are_independent_and_null_uses_toml() {
        let settings = LiveSettings { logging_duration_percent: Some(147), mining_duration_percent: None };
        assert_eq!(settings.effective(140), Effective { logging_duration_percent: 147, mining_duration_percent: 140 });
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn invalid_or_unknown_settings_are_rejected() {
        assert!(LiveSettings { logging_duration_percent: Some(99), mining_duration_percent: None }.validate().is_err());
        assert!(LiveSettings { logging_duration_percent: None, mining_duration_percent: Some(201) }.validate().is_err());
        assert!(serde_json::from_str::<LiveSettings>(r#"{"world_database":"secret"}"#).is_err());
    }
}

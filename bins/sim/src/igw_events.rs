// SPDX-License-Identifier: AGPL-3.0-or-later
//! One sim process serves one world. Poll the file outside the tick, retaining the last
//! valid calendar on read errors. Schedule gates never perform I/O.

use std::{sync::{LazyLock, PoisonError, RwLock}, time::Duration};

use nw_common::time::unix_ms;
use nw_content::igw_events::{self, EventOverride, Settings, Status};
use tokio::task::JoinHandle;

static CURRENT: LazyLock<RwLock<Settings>> = LazyLock::new(|| RwLock::new(Settings::default()));
const POLL: Duration = Duration::from_secs(2);
const HEARTBEAT_MS: u64 = 10_000;

/// The live setting for this schedule, if present.
pub(crate) fn override_of(id: &str) -> Option<EventOverride> {
    CURRENT.read().unwrap_or_else(PoisonError::into_inner).get(id)
}

fn install(settings: &Settings) {
    *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = settings.clone();
}

/// Stops the poller when the sim exits.
pub(crate) struct Watcher(JoinHandle<()>);

impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Apply persisted overrides before accepting players, then poll and acknowledge.
pub(crate) fn watch(world: String, sim_id: String) -> Watcher {
    let (mut current, mut error) = match igw_events::read(&world) {
        Ok(settings) => (settings, None),
        Err(error) => {
            tracing::warn!(%error, "IGW event calendar: using base schedule at startup");
            (Settings::default(), Some(error.to_string()))
        }
    };
    install(&current);
    Watcher(tokio::spawn(async move {
        let component = format!("Sim: {sim_id}");
        let mut tick = tokio::time::interval(POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_ack = 0_u64;
        let mut ack_failed = false;
        loop {
            tick.tick().await;
            let world_id = world.clone();
            let result = tokio::task::spawn_blocking(move || igw_events::read(&world_id)).await;
            let before_error = error.clone();
            let mut changed = false;
            match result {
                Ok(Ok(new)) => {
                    if new != current {
                        install(&new);
                        current = new;
                        changed = true;
                        tracing::info!("IGW event calendar applied to sim schedule gates");
                    }
                    error = None;
                }
                Ok(Err(failed)) => error = Some(failed.to_string()),
                Err(failed) => error = Some(failed.to_string()),
            }
            if error != before_error {
                changed = true;
                if let Some(error) = &error {
                    tracing::warn!(%error, "IGW event calendar: retaining last valid sim settings");
                }
            }
            let now = unix_ms();
            if changed || now.saturating_sub(last_ack) >= HEARTBEAT_MS {
                let status = Status {
                    component: component.clone(), checked_at_ms: now,
                    settings: current.clone(), read_error: error.is_some(),
                };
                let world_id = world.clone();
                let result = tokio::task::spawn_blocking(move || igw_events::acknowledge(&world_id, &status)).await;
                if matches!(result, Ok(Ok(()))) {
                    last_ack = now;
                    ack_failed = false;
                } else if !ack_failed {
                    tracing::warn!("IGW event calendar: sim acknowledgement failed");
                    ack_failed = true;
                }
            }
        }
    }))
}

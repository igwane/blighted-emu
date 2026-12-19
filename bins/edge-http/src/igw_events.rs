// SPDX-License-Identifier: AGPL-3.0-or-later
//! Apply per-world live calendar overrides to the WorldId remote-config object.

use std::{io, time::Duration};

use axum::Router;
use nw_common::time::unix_ms;
use nw_content::{gameplay_config::KeyStack, igw_events::{self, Settings, Status}};
use nw_login::{
    config::EdgeConfig,
    remote_config::{APPLICATIONS, Dimension, RemoteConfigSets, VERSIONLESS, object_key, requested_layers},
    s3::{LiveS3Objects, live_s3_router},
};
use serde_json::{Map, Value};

const POLL: Duration = Duration::from_secs(2);
const HEARTBEAT_MS: u64 = 10_000;

struct WorldLayer {
    world: String,
    key: String,
    base_body: Vec<u8>,
    base_lines: Vec<String>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

impl WorldLayer {
    fn load(config: &EdgeConfig, sets: &RemoteConfigSets, world: String) -> io::Result<Self> {
        let mut objects = Vec::<Map<String, Value>>::new();
        let layers = requested_layers(config);
        for application in APPLICATIONS {
            for (dimension, id) in &layers {
                if *dimension == Dimension::WorldId && id != &world { continue; }
                let key = object_key(application, *dimension, id, VERSIONLESS);
                let body = sets.body(&key).ok_or_else(|| invalid(format!("missing remote config {key}")))?;
                objects.push(serde_json::from_slice(body).map_err(|error| invalid(error.to_string()))?);
            }
        }
        let stack = KeyStack::merge(&objects);
        let base_lines = match stack.get(igw_events::KEY) {
            None => Vec::new(),
            Some(value) => value.as_array().ok_or_else(|| invalid("calendar must be an array"))?
                .iter().map(|line| line.as_str().map(str::to_owned)
                    .ok_or_else(|| invalid("calendar entries must be strings")))
                .collect::<io::Result<Vec<_>>>()?,
        };
        let key = object_key("publicGameplay", Dimension::WorldId, &world, VERSIONLESS);
        let base_body = sets.body(&key).ok_or_else(|| invalid("missing world gameplay layer"))?.to_vec();
        // Validate that an override could be inserted before starting the watcher.
        let base: Map<String, Value> = serde_json::from_slice(&base_body)
            .map_err(|error| invalid(error.to_string()))?;
        if base.get("javelin").is_some_and(|value| !value.is_object()) {
            return Err(invalid("world gameplay javelin is not an object"));
        }
        Ok(Self { world, key, base_body, base_lines })
    }
}

struct Watch {
    layer: WorldLayer,
    live: LiveS3Objects,
    current: Settings,
    error: Option<String>,
    last_ack: u64,
    ack_failed: bool,
}

impl Watch {
    fn refresh(&mut self) {
        let before_error = self.error.clone();
        let mut changed = false;
        match igw_events::read(&self.layer.world) {
            Ok(settings) if settings == self.current => self.error = None,
            Ok(settings) => match settings.world_body(&self.layer.base_body, &self.layer.base_lines) {
                Ok(body) => {
                    self.live.replace(&self.layer.key, body);
                    self.current = settings;
                    self.error = None;
                    changed = true;
                    tracing::info!(world = %self.layer.world, "IGW event calendar applied to client remote config");
                }
                Err(error) => self.error = Some(error.to_string()),
            },
            Err(error) => self.error = Some(error.to_string()),
        }
        if self.error != before_error {
            changed = true;
            if let Some(error) = &self.error {
                tracing::warn!(world = %self.layer.world, %error, "IGW event calendar: retaining last valid Edge settings");
            }
        }
        let now = unix_ms();
        if changed || now.saturating_sub(self.last_ack) >= HEARTBEAT_MS {
            let status = Status {
                component: "Edge".into(), checked_at_ms: now,
                settings: self.current.clone(), read_error: self.error.is_some(),
            };
            match igw_events::acknowledge(&self.layer.world, &status) {
                Ok(()) => { self.last_ack = now; self.ack_failed = false; }
                Err(error) if !self.ack_failed => {
                    tracing::warn!(%error, "IGW event calendar: Edge acknowledgement failed");
                    self.ack_failed = true;
                }
                Err(_) => {}
            }
        }
    }
}

/// Serve the usual remote config with live per-world schedule overlays.
pub(crate) fn router(config: &EdgeConfig, sets: RemoteConfigSets) -> Router {
    let live = sets.live_objects();
    for world in &config.worlds {
        let layer = match WorldLayer::load(config, &sets, world.id.to_string()) {
            Ok(layer) => layer,
            Err(error) => {
                tracing::warn!(world = %world.id, %error, "IGW event calendar unavailable for world");
                continue;
            }
        };
        let mut watcher = Watch {
            layer, live: live.clone(), current: Settings::default(),
            error: None, last_ack: 0, ack_failed: false,
        };
        watcher.refresh(); // Install any persisted overrides before accepting requests.
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(POLL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tick.tick().await;
                // The worker is separate from the request handler and only reads small local files.
                watcher.refresh();
            }
        });
    }
    live_s3_router(live)
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! A world of one level in this process for one client, with no database and no bus, on a clock
//! the caller steps (`retail-bot-offline`). The client's messages go through the live loop's
//! dispatch ([`client_message`]); the world's messages come back from [`OfflineSim::tick`], each
//! tick [`TICK_MS`] after the one before. What the live loop sends to its database, the bus or
//! the social service gets no answer here: [`OfflineSim::unanswered`] counts it by kind.

use std::collections::BTreeMap;
use std::path::Path;

use nw_bus::{
    AccountBalances, AdminAction, AdminCommand, AdminReply, Admit, BusId, ConnectionRef,
    PlayerInventory, PlayerProgression, PlayerQuests, Point, StaffHolds,
};
use nw_sim_core::Position;
use uuid::Uuid;

use crate::combat::AttackOutcome;
use crate::config::{TICK_MS, load_sim_config};
use crate::quest_walk::{START_MS, offline_world};
use crate::run::{RunError, load_level};
use crate::server::{LoopCall, SERVER_EPOCH_UNIX_MS, client_message};
use crate::world::{Outgoing, SimWorld};

/// The gateway the offline client's connection names.
const OFFLINE_GATEWAY: &str = "offline";
/// The offline client's connection inside its gateway.
const OFFLINE_CONNECTION: u64 = 1;
/// The entity number of the offline client's player.
const OFFLINE_ENTITY: u64 = 1;
/// The name of the offline client's character (made up).
const OFFLINE_NAME: &str = "OfflineBot";
/// [`OfflineSim::unanswered`]: attacks on a target of another sim.
const REMOTE_HIT: &str = "remote hit";
/// [`OfflineSim::unanswered`]: a game master's kick.
const KICK: &str = "kick";
/// [`OfflineSim::unanswered`]: a title request (database).
const TITLE: &str = "title request";
/// [`OfflineSim::unanswered`]: a player data request (database).
const PLAYER_DATA: &str = "player data request";
/// [`OfflineSim::unanswered`]: a company look-up (database).
const GUILDS: &str = "company look-up";
/// [`OfflineSim::unanswered`]: an input for the social service.
const SOCIAL: &str = "social input";

/// Why the offline client's player cannot join.
#[derive(Debug, thiserror::Error)]
pub enum OfflineError {
    /// The world refused the admit.
    #[error("the player was not admitted: {0}")]
    Admit(String),
    /// The world refused the level.
    #[error("level {level}: {reply:?}")]
    Level {
        /// The level asked for.
        level: u32,
        /// The world's answer.
        reply: AdminReply,
    },
}

/// One level's world for one offline client.
pub struct OfflineSim {
    world: SimWorld,
    connection: ConnectionRef,
    now_ms: u64,
    unix_at_start: u64,
    unanswered: BTreeMap<&'static str, u64>,
}

impl OfflineSim {
    /// The world of the level of the sim configuration at `config_path`, whose clock starts at
    /// `unix_ms` (Unix milliseconds).
    ///
    /// # Errors
    ///
    /// Returns [`RunError`] when the configuration or the level data cannot be read.
    pub fn open(config_path: &Path, unix_ms: u64) -> Result<Self, RunError> {
        let config = load_sim_config(config_path)?;
        let level = load_level(&config, &nw_content::layout::content_dir())?;
        Self::of(offline_world(&config, &level)?, unix_ms)
    }

    /// `world` (an offline world, [`offline_world`]) for an offline client, whose clock starts
    /// at `unix_ms`.
    fn of(world: SimWorld, unix_ms: u64) -> Result<Self, RunError> {
        let gateway = BusId::try_from(OFFLINE_GATEWAY.to_owned()).map_err(RunError::WalkId)?;
        Ok(Self {
            world,
            connection: ConnectionRef {
                gateway,
                connection: OFFLINE_CONNECTION,
            },
            now_ms: START_MS,
            unix_at_start: unix_ms,
            unanswered: BTreeMap::new(),
        })
    }

    /// Admits a new game master character at `at`, at `level` when given; returns its login
    /// messages.
    ///
    /// # Errors
    ///
    /// Returns [`OfflineError`] when the world refuses the player or the level.
    pub fn admit(
        &mut self,
        at: Position,
        level: Option<u32>,
    ) -> Result<Vec<Outgoing>, OfflineError> {
        let admit = Admit {
            connection: self.connection.clone(),
            account: Uuid::new_v4(),
            character: Uuid::new_v4(),
            name: OFFLINE_NAME.to_owned(),
            entity: OFFLINE_ENTITY,
            position: Point {
                x: at.x,
                y: at.y,
                z: at.z,
            },
            login: true,
            handoffs: 0,
            bundles_sent: 0,
            look: None,
            backstory: None,
            // An empty saved bag: the GM lines dress the player (`None` gives no bag without a
            // starter kit, and `!wear` needs a bag).
            items: Some(Vec::new()),
            inventory: PlayerInventory::default(),
            quests: PlayerQuests::default(),
            progression: PlayerProgression::default(),
            game_master: true,
            account_in_probation: false,
            entitlements: Vec::new(),
            balances: AccountBalances::default(),
            holds: StaffHolds::default(),
        };
        let login = self
            .world
            .admit(&admit, self.now_ms, self.server_time())
            .map_err(|error| OfflineError::Admit(error.to_string()))?;
        if let Some(level) = level {
            let command = AdminCommand {
                request: Uuid::new_v4(),
                actor: None,
                action: AdminAction::SetLevel {
                    entity: OFFLINE_ENTITY,
                    level,
                },
            };
            let reply = self.world.admin(&command, self.now_ms);
            if reply != AdminReply::Done {
                return Err(OfflineError::Level { level, reply });
            }
        }
        Ok(login.into_iter().map(|login| self.sent(login)).collect())
    }

    /// Reads one client message `envelope` at the current time, as the live loop does.
    pub fn client_message(&mut self, envelope: &[u8]) {
        self.world.note_received(&self.connection, envelope.len());
        self.world.input_here(&self.connection);
        let now_ms = self.now_ms;
        let Some(dispatched) =
            client_message(&mut self.world, &self.connection, envelope, || now_ms)
        else {
            return;
        };
        for call in dispatched.calls {
            let kind = match call {
                LoopCall::InputAttacks(results) | LoopCall::Attacks(results) => {
                    let remote = results
                        .iter()
                        .filter(|result| matches!(result, Ok(AttackOutcome::Remote(_))))
                        .count();
                    self.count(REMOTE_HIT, remote);
                    continue;
                }
                LoopCall::Kick(_) => KICK,
                LoopCall::Title(_) => TITLE,
                LoopCall::PlayerData(_) => PLAYER_DATA,
                LoopCall::Guilds(_) => GUILDS,
                LoopCall::Social(_) => SOCIAL,
            };
            self.count(kind, 1);
        }
    }

    /// Steps the clock one tick and runs the world's tick; returns its messages for the client.
    pub fn tick(&mut self) -> Vec<Outgoing> {
        self.now_ms += TICK_MS;
        let Ok(output) = self.world.tick(self.now_ms, self.server_time()) else {
            return Vec::new();
        };
        let remote = output
            .mob_hits
            .iter()
            .filter(|hit| matches!(hit, AttackOutcome::Remote(_)))
            .count()
            + output
                .player_attacks
                .iter()
                .filter(|result| matches!(result, Ok(AttackOutcome::Remote(_))))
                .count();
        self.count(REMOTE_HIT, remote);
        let social = self.world.social_vitals().len()
            + self.world.social_places(self.now_ms).len()
            + self.world.take_social_inputs().len();
        self.count(SOCIAL, social);
        output
            .messages
            .into_iter()
            .map(|outgoing| self.sent(outgoing))
            .collect()
    }

    /// The time of the clock (Unix milliseconds).
    pub const fn unix_ms(&self) -> u64 {
        self.unix_at_start + (self.now_ms - START_MS)
    }

    /// The time of the next tick (Unix milliseconds).
    pub const fn next_tick_unix_ms(&self) -> u64 {
        self.unix_ms() + TICK_MS
    }

    /// What got no answer, by kind.
    pub const fn unanswered(&self) -> &BTreeMap<&'static str, u64> {
        &self.unanswered
    }

    /// `outgoing`, noted as sent, as the live loop does.
    fn sent(&mut self, outgoing: Outgoing) -> Outgoing {
        self.world
            .note_sent(&outgoing.connection, &outgoing.envelopes);
        outgoing
    }

    fn count(&mut self, kind: &'static str, count: usize) {
        if count > 0 {
            *self.unanswered.entry(kind).or_default() += u64::try_from(count).unwrap_or(u64::MAX);
        }
    }

    fn server_time(&self) -> u64 {
        self.unix_ms().saturating_sub(SERVER_EPOCH_UNIX_MS)
    }
}

#[cfg(all(test, feature = "local-data"))]
mod tests {
    use nw_messages::guild_lookup::REQUEST_GET_GUILDS_TYPE_INDEX;
    use nw_messages::{FacetHeader, GuildsRequest, RAW_ID_LEN};
    use nw_reflect::{Envelope, TypeId};

    use super::*;
    use crate::quest_walk::tests::retail_config_and_world;
    use crate::world::OWN_CARD_DELAY_MS;

    /// A place of the level where a retail player stood (the retail run's bow window start).
    const RETAIL_PLACE: Position = Position {
        x: 9492.368,
        y: 6254.278,
        z: 244.981,
    };
    /// A Unix time the clock starts at (the same window's start).
    const START_UNIX_MS: u64 = 1_797_426_602_000;
    /// A level the world gives the player.
    const LEVEL: u32 = 23;

    #[test]
    fn an_offline_player_joins_and_each_tick_steps_the_clock_one_sim_tick() {
        let (_, _, world) = retail_config_and_world("offline-join");
        let mut sim = OfflineSim::of(world, START_UNIX_MS).expect("sim");
        let login = sim.admit(RETAIL_PLACE, Some(LEVEL)).expect("admit");
        assert!(
            login
                .iter()
                .all(|outgoing| outgoing.connection == sim.connection)
        );
        assert!(!login.is_empty());
        assert_eq!(sim.unix_ms(), START_UNIX_MS);
        assert_eq!(sim.next_tick_unix_ms(), START_UNIX_MS + TICK_MS);
        let mut messages = 0;
        while sim.unix_ms() < START_UNIX_MS + OWN_CARD_DELAY_MS + TICK_MS {
            messages += sim
                .tick()
                .iter()
                .filter(|outgoing| outgoing.connection == sim.connection)
                .count();
        }
        assert!(messages > 0, "the player's own card came");
        assert_eq!((sim.unix_ms() - START_UNIX_MS) % TICK_MS, 0);
    }

    #[test]
    fn a_database_call_gets_no_answer_offline_and_is_counted() {
        let (_, _, world) = retail_config_and_world("offline-unanswered");
        let mut sim = OfflineSim::of(world, START_UNIX_MS).expect("sim");
        sim.admit(RETAIL_PLACE, None).expect("admit");
        let request = GuildsRequest {
            header: FacetHeader {
                target: 1,
                entity: OFFLINE_ENTITY,
            },
            request: [1; RAW_ID_LEN],
            guilds: vec![[2; RAW_ID_LEN]],
        };
        let envelope = Envelope::message(
            TypeId::FileSlot(REQUEST_GET_GUILDS_TYPE_INDEX),
            request.encode(),
        )
        .encode()
        .expect("envelope");
        sim.client_message(&envelope);
        assert_eq!(sim.unanswered().get(GUILDS), Some(&1));
    }
}
